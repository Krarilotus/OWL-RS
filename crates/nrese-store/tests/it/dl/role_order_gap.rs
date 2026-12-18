//! OWL 2 Structural Specification §11.2 as printed orders only property chains of two or
//! more, so plain sub-property axioms can close a cycle that SROIQ forbids. The smallest known
//! case has five properties: P ⊑ A, Q ⊑ B, C∘B ⊑ P and A∘C ⊑ Q. They pass the literal order
//! check (B, C < P and A, C < Q, with the inverse companions), yet A ⊒ C∘B ⊒ C∘Q ⊒ C∘A∘C, so
//! A's language meets C*AC* in CⁱACⁱ, which is not regular. The order check
//! (`diagnostics/role_order.rs`) reads §11.2 as printed first, chains only, which admits this,
//! and then SROIQ's order (every inclusion, on role classes, with named uppers), which doesn't.

use std::sync::mpsc;
use std::time::Duration;

use nrese_store::dl::{Verdict, entailment::Entailed};

use super::entailment::turtle;
use super::{insert, pipeline};

const PROPERTIES: &str = ":A a owl:ObjectProperty . :B a owl:ObjectProperty .
    :C a owl:ObjectProperty . :P a owl:ObjectProperty . :Q a owl:ObjectProperty .
    :P rdfs:subPropertyOf :A . :Q rdfs:subPropertyOf :B .
    :P owl:propertyChainAxiom ( :C :B ) . :Q owl:propertyChainAxiom ( :A :C ) .";

/// A chain `u0 C … C u(n) A v(n) C … C v0` of depth `n`, its individuals named: under the
/// Direct Semantics it entails `u0 A v0` (by the n-fold A ⊒ C∘A∘C).
fn chain(n: usize) -> String {
    let mut out = String::new();
    for i in 0..=n {
        out += &format!(":u{i} a owl:NamedIndividual . :v{i} a owl:NamedIndividual . ");
    }
    for i in 0..n {
        out += &format!(":u{i} :C :u{} . :v{} :C :v{i} . ", i + 1, i + 1);
    }
    out + &format!(":u{n} :A :v{n} .")
}

/// `∃p1.∃p2.…∃pk.filler` along `path`, as Turtle.
fn path_to(path: &[&str], filler: &str) -> String {
    path.iter().rev().fold(filler.to_owned(), |inner, p| {
        format!("[ a owl:Restriction ; owl:onProperty :{p} ; owl:someValuesFrom {inner} ]")
    })
}

/// What one probe found wrong (empty: nothing), "hang" after `limit`, or that it panicked.
/// A probe past its limit is left running in its thread: the test process ends it.
fn bounded(limit: Duration, probe: impl FnOnce() -> String + Send + 'static) -> String {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(probe());
    });
    match rx.recv_timeout(limit) {
        Ok(found) => found,
        Err(mpsc::RecvTimeoutError::Timeout) => format!("hang: no answer within {limit:?}"),
        Err(mpsc::RecvTimeoutError::Disconnected) => "the probe panicked (above)".to_owned(),
    }
}

/// Spec (the Direct Semantics, and the design of 18 Dec: §11.2 read the SROIQ way, so that an
/// ontology failing only the stricter reading is reported as outside OWL 2 DL's guarantee,
/// not answered). At depths 1 to 3:
/// - the entailment `u0 A v0` holds, so a definite "no" is wrong;
/// - the premise has a model, so "inconsistent" is wrong;
/// - adding the negative assertion `¬ u0 A v0` makes it inconsistent, so a commit accepted
///   with a "consistent" verdict is wrong;
/// - the irregular hierarchy is reported: the consistency verdict's reason names an irregular
///   property hierarchy and its pair (`x < y`);
/// - a refused commit is a stated outcome, not a wrong one.
///
/// Each probe runs under a time limit; one past it is a hang.
#[test]
fn the_five_property_cycle_through_single_inclusions_is_reported_and_never_answered_wrong() {
    let limit = Duration::from_secs(120);
    let mut wrong = Vec::new();
    for n in 1..=3 {
        let premise = format!("{PROPERTIES} {}", chain(n));
        let answer = bounded(limit, {
            let premise = premise.clone();
            move || {
                let dl = pipeline();
                if let Err(error) = insert(&dl, &premise) {
                    // A refusal is a stated outcome, not a wrong answer.
                    eprintln!("depth {n}: premise refused: {error}");
                    return String::new();
                }
                let store = dl.store();
                let entailed = store
                    .entails_dl(&turtle(":u0 :A :v0 ."))
                    .expect("entailment")
                    .answer;
                let verdict = store.dl().status().expect("status").consistency.verdict;
                let reported = verdict
                    .reason()
                    .is_some_and(|r| r.contains("irregular") && r.contains(" < "));
                let mut out = Vec::new();
                if entailed == Entailed::No {
                    out.push("entailment denied".to_owned());
                }
                if verdict == Verdict::Inconsistent {
                    out.push("consistent premise judged inconsistent".to_owned());
                }
                if !reported {
                    out.push(format!("not reported: {verdict:?}"));
                }
                eprintln!("depth {n}: entailment {entailed:?}; consistency {verdict:?}");
                out.join("; ")
            }
        });
        if !answer.is_empty() {
            wrong.push(format!("depth {n}: {answer}"));
        }
        let negated = bounded(limit, move || {
            let dl = pipeline();
            let not = "[] a owl:NegativePropertyAssertion ; owl:sourceIndividual :u0 ;
                 owl:assertionProperty :A ; owl:targetIndividual :v0 .";
            match insert(&dl, &format!("{premise} {not}")) {
                Err(error) => {
                    eprintln!("depth {n}, negated: commit refused: {error}");
                    String::new()
                }
                Ok(_) => {
                    let verdict = dl
                        .store()
                        .dl()
                        .status()
                        .expect("status")
                        .consistency
                        .verdict;
                    eprintln!("depth {n}, negated: committed; consistency {verdict:?}");
                    if verdict == Verdict::Consistent {
                        "inconsistent premise committed as consistent".to_owned()
                    } else {
                        String::new()
                    }
                }
            }
        });
        if !negated.is_empty() {
            wrong.push(format!("depth {n}, negated: {negated}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (the Direct Semantics): `x : ∃Cⁿ.∃A.∃Cⁿ.D` and `x : ∀A.¬D` have no model. Every
/// model has a C-path of n elements from x, an A-edge, and a C-path of n more to an element z
/// in D. A ⊒ CⁱACⁱ gives `x A z`, and `∀A.¬D` puts z outside D. The elements on the path are
/// anonymous, so no rule over named individuals sees the chain: only reasoning with A's
/// language does, which is not regular. A commit refused or judged inconsistent is right;
/// "unknown" is not wrong; "consistent" is wrong (the tableau leaves axioms out, and leaving
/// axioms out makes only "inconsistent" safe). Depths 1 to 3, each under a time limit.
#[test]
fn the_cycle_through_anonymous_individuals_is_never_judged_consistent() {
    let limit = Duration::from_secs(120);
    let mut wrong = Vec::new();
    for n in 1..=3 {
        let path: Vec<&str> = std::iter::repeat_n("C", n)
            .chain(["A"])
            .chain(std::iter::repeat_n("C", n))
            .collect();
        let premise = format!(
            "{PROPERTIES} :D a owl:Class . :x a owl:NamedIndividual , {} ,
                 [ a owl:Restriction ; owl:onProperty :A ;
                   owl:allValuesFrom [ a owl:Class ; owl:complementOf :D ] ] .",
            path_to(&path, ":D")
        );
        let found = bounded(limit, move || {
            let dl = pipeline();
            match insert(&dl, &premise) {
                Err(error) => {
                    eprintln!("anonymous depth {n}: commit refused: {error}");
                    String::new()
                }
                Ok(_) => {
                    let verdict = dl
                        .store()
                        .dl()
                        .status()
                        .expect("status")
                        .consistency
                        .verdict;
                    eprintln!("anonymous depth {n}: committed; consistency {verdict:?}");
                    if verdict == Verdict::Consistent {
                        "a premise without a model judged consistent".to_owned()
                    } else {
                        String::new()
                    }
                }
            }
        });
        if !found.is_empty() {
            wrong.push(format!("anonymous depth {n}: {found}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
