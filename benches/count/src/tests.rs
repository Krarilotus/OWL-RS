//! A count is only as good as the work it counted: a case whose calls did something else, or
//! nothing, fails instead of giving an answer. How to run them: README.md.

use super::*;

/// Spec: the ring of nine has a triangle at nodes 0, 3 and 6, each read from its three corners: nine
/// rows, worked by hand.
#[test]
fn the_ring_s_triangles_are_the_ones_worked_by_hand() {
    let hand = [
        "012", "120", "201", "345", "453", "534", "678", "786", "867",
    ];
    let row = |r: &str| [0, 1, 2].map(|i| inputs::iri(format!("n{}", &r[i..=i])));
    assert_eq!(inputs::triangles(9), hand.map(row));
}

/// Spec: a request is counted only if its whole answer is right, not its first row or its number of
/// rows.
#[test]
fn a_request_s_answer_short_of_a_row_or_with_one_twice_is_refused() {
    let opened = Opened::new(ReasoningMode::Disabled, &inputs::ring(9)).expect("loads");
    let knows = inputs::iri("knows");
    let text = format!("SELECT * WHERE {{ ?a {knows} ?b . ?b {knows} ?c . ?c {knows} ?a }}");
    let answer = opened.query(&text).expect("answers");
    let check = |change: fn(&mut Vec<Value>)| {
        let mut changed = answer.clone();
        change(changed["results"]["bindings"].as_array_mut().expect("rows"));
        check_rows(changed.to_string().as_bytes(), 9)
    };
    assert!(
        check(|rows| drop(rows.pop())).is_err(),
        "a row short passed"
    );
    assert!(
        check(|rows| rows[1] = rows[0].clone()).is_err(),
        "a row twice passed"
    );
    assert_eq!(check(|_| {}), Ok(()));
}

/// Spec: a commit is counted only if it published a revision and moved the inferred types: updates
/// that change nothing, and a way there without the way back, are refused.
#[test]
fn commits_that_change_nothing_are_refused() {
    let none = "INSERT DATA { }";
    assert!(commit_with(none, none, 1).is_err(), "empty commits passed");
    let typed = |x: &str| format!("{} a {}", inputs::iri(x), inputs::class(0));
    let there = format!(
        "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
        typed("x0"),
        typed("z")
    );
    assert!(
        commit_with(&there, none, 1).is_err(),
        "a move without its way back passed"
    );
    assert_eq!(commit(2).as_deref(), Ok("commits=4"));
}

/// Spec: a classification is counted only with its input's answer: the right number by another
/// engine, another number, an undecided verdict and an incomplete answer are refused.
#[test]
fn a_classification_with_another_answer_is_refused() {
    let check = |found, verdict, complete| check_classes(found, verdict, complete, ("tableau", 2));
    assert!(
        check(("context-core", 2), "consistent", true).is_err(),
        "another engine passed"
    );
    assert!(
        check(("tableau", 1), "consistent", true).is_err(),
        "another number passed"
    );
    assert!(
        check(("tableau", 2), "unknown", true).is_err(),
        "no verdict passed"
    );
    assert!(
        check(("tableau", 2), "consistent", false).is_err(),
        "an incomplete answer passed"
    );
    assert!(check(("tableau", 2), "consistent", true).is_ok());
}
