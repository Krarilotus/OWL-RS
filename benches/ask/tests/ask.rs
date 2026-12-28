//! What a questions file gets back (README.md), through the program itself.

use std::process::Command;

use serde_json::{Value, json};

const DATA: &str = r#"@prefix : <urn:e:> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
:C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
:D rdfs:subClassOf [ owl:intersectionOf ( :A :B ) ] .
:x a :C . :y a :C ; :p :z . :d a :D . :x :n "1" . :y :n "2" . :z :n "3" ."#;

/// The answers to `questions`, one a line without its id, which has to come back at its place. `NAMED` stands for a query of three rows.
fn ask(test: &str, questions: &str, more: &[&str]) -> Vec<Value> {
    let folder = std::env::temp_dir().join(format!("ask-{}-{test}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("data.ttl"), DATA).unwrap();
    let named = r#""data": "data.ttl", "query": "PREFIX : <urn:e:> SELECT ?x ?n { ?x :n ?n }"#;
    let lines: Vec<String> = (questions.replace("NAMED", named).lines().enumerate())
        .map(|(at, line)| {
            line.trim()
                .replacen('{', &format!(r#"{{"id": "q{at}", "#), 1)
        })
        .collect();
    let file = folder.join("questions.jsonl");
    std::fs::write(&file, lines.join("\n")).unwrap();
    let done = Command::new(env!("CARGO_BIN_EXE_ask"))
        .arg(file)
        .args(more)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let said = String::from_utf8(done.stdout).unwrap();
    let mut answers: Vec<Value> = said
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(answers.len(), lines.len(), "a line for each question");
    for (at, answer) in answers.iter_mut().enumerate() {
        let id = answer.as_object_mut().unwrap().remove("id");
        assert_eq!(id, Some(format!("q{at}").into()), "in the questions' order");
    }
    answers
}

#[test]
fn an_answer_has_its_number_of_rows_a_hash_that_no_order_changes_and_the_rows_where_they_are_wanted()
 {
    let questions = r#"{NAMED ORDER BY ?n", "want": ["rows"]}
        {NAMED ORDER BY DESC(?n)"}
        {NAMED ORDER BY ?n LIMIT 2"}
        {"data": "data.ttl", "want": ["rows"], "query": "PREFIX : <urn:e:> SELECT ?x ?u { VALUES ?x { :x } OPTIONAL { ?x :none ?u } }"}
        {"data": "data.ttl", "want": ["rows"], "query": "PREFIX : <urn:e:> ASK { :y :p :z }"}
        {"data": "data.ttl", "want": ["rows"], "query": "PREFIX : <urn:e:> CONSTRUCT { :a :b ?z } { :y :p ?z }"}"#;
    let got = ask("rows", questions, &[]);
    assert_eq!(
        got[0]["answer"],
        json!([
            ["<urn:e:x>", "\"1\""],
            ["<urn:e:y>", "\"2\""],
            ["<urn:e:z>", "\"3\""]
        ])
    );
    assert_eq!(
        (&got[0]["rows"], &got[0]["variables"]),
        (&json!(3), &json!(["x", "n"]))
    );
    assert_eq!(
        (&got[1]["rows"], &got[1]["hash"], got[1].get("answer")),
        (&json!(3), &got[0]["hash"], None)
    );
    assert_ne!(got[2]["hash"], got[0]["hash"], "other rows");
    assert_eq!(
        got[3]["answer"],
        json!([["<urn:e:x>", null]]),
        "an unbound variable"
    );
    assert_eq!(
        got[4]["answer"],
        json!([["\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean>"]])
    );
    assert_eq!(
        got[5]["answer"],
        json!([["<urn:e:a>", "<urn:e:b>", "<urn:e:z>"]])
    );
}

#[test]
fn a_question_that_fails_says_why_and_the_others_are_answered() {
    let wrong = [
        ("refused: ", r#"{"data": "data.ttl", "query": "SELECT {"}"#),
        (
            "memory: ",
            r#"{"data": "data.ttl", "settings": {"memory": 20000}, "query": "SELECT * { ?a ?b ?c . ?d ?e ?f . ?g ?h ?i } ORDER BY ?a ?d ?g"}"#,
        ),
        ("data: ", r#"{"data": "none.ttl", "query": "ASK {}"}"#),
        ("data: then: ", r#"{NAMED", "then": ["DELETE"]}"#),
        // What this program can't ask is never left out without a word.
        (
            "question: unknown field `reeder`",
            r#"{NAMED", "reeder": 1}"#,
        ),
        (
            "question: unknown variant `store`",
            r#"{NAMED", "level": "store"}"#,
        ),
        (
            "question: unknown variant `owl2-rl`",
            r#"{NAMED", "mode": "owl2-rl"}"#,
        ),
        (
            "question: unknown field `strict`",
            r#"{NAMED", "settings": {"strict": true}}"#,
        ),
        (
            "question: unknown variant `count`",
            r#"{NAMED", "want": ["count"]}"#,
        ),
    ];
    let questions = wrong
        .map(|(_, question)| format!("{question}\n{{NAMED\"}}"))
        .join("\n");
    let got = ask("wrong-3", &questions, &["--threads", "3"]);
    for ((why, question), answer) in wrong.iter().zip(got.chunks(2)) {
        assert!(
            answer[0]["error"]
                .as_str()
                .is_some_and(|e| e.starts_with(why)),
            "{question}: {}",
            answer[0]
        );
        assert_eq!(
            (&answer[1]["rows"], answer[1].get("error")),
            (&json!(3), None),
            "after {question}"
        );
    }
    assert_eq!(
        ask("wrong-1", &questions, &["--threads", "1"]),
        got,
        "whatever the number of threads"
    );
}

#[test]
fn updates_run_after_the_data_and_only_for_the_questions_that_name_them() {
    let questions = r#"{NAMED ORDER BY ?x", "want": ["rows"], "then": ["PREFIX : <urn:e:> DELETE WHERE { :x :n ?n }", "PREFIX : <urn:e:> INSERT { ?x :n 9 } WHERE { ?x a :D }", "PREFIX : <urn:e:> DELETE DATA { :y :n '2' }"]}
        {NAMED"}"#;
    let got = ask("then", questions, &[]);
    let rows: Vec<&str> = got[0]["answer"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row[0].as_str().unwrap())
        .collect();
    assert_eq!(
        (rows, &got[1]["rows"]),
        (vec!["<urn:e:d>", "<urn:e:z>"], &json!(3))
    );
}

#[test]
fn under_owl2_ql_an_answer_comes_through_an_implied_individual_with_its_status() {
    // `+lists`: the data is closed under the list rules, so that the rewriting leaves the intersection to the closure.
    let questions = r#"{"data": "data.ttl", "query": "PREFIX : <urn:e:> SELECT ?x { ?x :p _:m }"}
        {"data": "data.ttl", "query": "PREFIX : <urn:e:> SELECT ?x { ?x :p _:m }", "mode": "owl2-ql"}
        {"data": "data.ttl", "query": "PREFIX : <urn:e:> SELECT ?x { ?x a :A }", "mode": "owl2-ql"}
        {"data": "data.ttl", "query": "PREFIX : <urn:e:> SELECT ?x { ?x a :A }", "mode": "owl2-ql+lists"}"#;
    let got = ask("ql", questions, &[]);
    let said: Vec<_> = got
        .iter()
        .map(|a| (a["rows"].as_u64().unwrap(), a["status"].as_str()))
        .collect();
    assert_eq!(
        said,
        [
            (1, None),
            (2, Some("complete")),
            (1, Some("complete")),
            (0, Some("complete"))
        ]
    );
}
