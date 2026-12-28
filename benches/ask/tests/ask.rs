//! What a questions file gets back (README.md), through the program itself.

use std::process::Command;

use serde_json::{Value, json};

const DATA: &str = r#"@prefix : <urn:e:> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
:C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
:D rdfs:subClassOf [ owl:intersectionOf ( :A :B ) ] .
:x a :C . :y a :C ; :p :z . :d a :D . :x :n "1" . :y :n "2" . :z :n "3" ."#;

/// One statement in each graph. `:b a :P` follows from `:g1` with the default graph's schema, `:c a :P` from `:h1` with it.
const GRAPHS: &str = r#"@prefix : <urn:e:> . @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
:q rdfs:domain :P . :a :n "0" . GRAPH :g1 { :b :q "1" } GRAPH :h1 { :c :q "2" } GRAPH :h2 { :d :n "3" }"#;

/// The answers to `questions`, one a line without its id, which has to come back at its place. `NAMED` stands for a query of three rows.
fn ask(test: &str, questions: &str, more: &[&str]) -> Vec<Value> {
    let folder = std::env::temp_dir().join(format!("ask-{}-{test}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("data.ttl"), DATA).unwrap();
    std::fs::write(folder.join("graphs.trig"), GRAPHS).unwrap();
    std::fs::write(
        folder.join("names.ttl"),
        "<urn:e:x> <urn:e:name> 'ex' . <urn:e:7> <urn:e:name> 'seven' .",
    )
    .unwrap();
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
            "question: unknown variant `shelf`",
            r#"{NAMED", "level": "shelf"}"#,
        ),
        (
            "question: this mode and a reader need the level `store`",
            r#"{NAMED", "mode": "owl2-rl"}"#,
        ),
        (
            "question: unknown field `strict`",
            r#"{NAMED", "settings": {"strict": true}}"#,
        ),
        ("count: only through", r#"{NAMED", "want": ["count"]}"#),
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

#[test]
fn the_store_closes_its_data_under_each_mode_and_answers_as_the_engine_does_where_there_is_none() {
    let some_p = r#""data": "data.ttl", "query": "PREFIX : <urn:e:> SELECT ?x { ?x :p _:m }""#;
    let some_a = r#""data": "data.ttl", "query": "PREFIX : <urn:e:> SELECT ?x { ?x a :A }""#;
    let mut questions = String::new();
    let mut wanted = Vec::new();
    // A partner that only an axiom implies is OWL 2 QL's and DL's, a class by an intersection is RL's and DL's too.
    for (mode, p, a, regime) in [
        ("none", 1, 0, None),
        ("owl2-ql", 2, 1, Some("owl2-ql")),
        ("owl2-rl", 1, 1, Some("owl2-rl")),
        ("owl2-ql+lists", 2, 1, Some("owl2-rl")),
        ("owl2-dl", 2, 1, Some("owl2-dl")),
    ] {
        for (query, rows) in [(some_p, p), (some_a, a)] {
            questions += &format!("{{{query}, \"level\": \"store\", \"mode\": \"{mode}\"}}\n");
            wanted.push((mode, rows, regime));
        }
    }
    let got = ask("modes", &questions, &[]);
    for ((mode, rows, regime), answer) in wanted.iter().zip(&got) {
        assert_eq!(answer["rows"], *rows, "{mode}: {answer}");
        assert_eq!(answer["regime"].as_str(), *regime, "{mode}: {answer}");
        // From v1.5.1 on a store that doesn't assess its consistency caps the status and says so (docs/design/ql-rewriting.md).
        let capped = answer["reasons"] == json!(["consistency: consistency-not-assessed"]);
        let said = answer["status"].as_str();
        let right = said == Some("complete") || said == Some("sound-only") && capped;
        assert!(
            right || !["owl2-ql", "owl2-dl"].contains(mode),
            "{mode}: {answer}"
        );
    }
    let forms = [
        r#"{NAMED", "want": ["rows"]LEVEL}"#,
        r#"{"data": "data.ttl", "query": "PREFIX : <urn:e:> ASK { :y :p :z }"LEVEL}"#,
        r#"{"data": "data.ttl", "query": "PREFIX : <urn:e:> CONSTRUCT { :a :b ?z } { :y :p ?z }"LEVEL}"#,
        r#"{"data": "data.ttl", "query": "SELECT {"LEVEL}"#,
        r#"{NAMED", "then": ["PREFIX : <urn:e:> DELETE WHERE { :x :n ?n }"]LEVEL}"#,
    ];
    let at = |level: &str| {
        ask(
            level,
            &forms
                .join("\n")
                .replace("LEVEL", &format!(", \"level\": \"{level}\"")),
            &[],
        )
    };
    let (engine, store) = (at("engine"), at("store"));
    for (engine, store) in engine.iter().zip(&store) {
        for field in ["rows", "hash", "error"] {
            assert_eq!(
                engine.get(field),
                store.get(field),
                "{field}: {engine} {store}"
            );
        }
    }
}

#[test]
fn a_store_searches_its_text_and_keeps_its_closure_through_an_update() {
    let questions = r#"{"data": "data.ttl", "level": "store", "query": "PREFIX : <urn:e:> PREFIX bds: <http://www.bigdata.com/rdf/search#> SELECT ?x { ?n bds:search '2' . ?x :n ?n }", "want": ["rows"]}
        {"data": "data.ttl", "level": "store", "mode": "owl2-rl", "query": "PREFIX : <urn:e:> SELECT ?x { ?x a :A }", "want": ["rows"], "then": ["PREFIX : <urn:e:> INSERT DATA { :e a :D }", "PREFIX : <urn:e:> DELETE DATA { :d a :D }"]}"#;
    let got = ask("search", questions, &[]);
    assert_eq!(
        (&got[0]["answer"], &got[1]["answer"]),
        (&json!([["<urn:e:y>"]]), &json!([["<urn:e:e>"]]))
    );
}

#[test]
fn a_reader_sees_the_graphs_of_its_role_and_the_inferences_the_policy_lets_it_see() {
    // Spec: docs/ops/config-reference.md, auth.access_policy: what each word of a role grants.
    let cases = [
        (r#"{"read": ["urn:e:g1"]}"#, 1, 0),
        (r#"{"read": ["urn:e:h*"]}"#, 2, 0),
        (r#"{"read": ["urn:e:h*"], "deny": ["urn:e:h2"]}"#, 1, 0),
        (r#"{"default_graph": "read"}"#, 0, 0),
        (r#"{"read": ["urn:e:g1"], "default_graph": "read"}"#, 1, 0),
        (
            r#"{"read": ["urn:e:g1"], "default_graph": "read", "inferred": "supported"}"#,
            1,
            1,
        ),
        (
            r#"{"read": ["urn:e:g1"], "default_graph": "read", "inferred": "visible"}"#,
            1,
            2,
        ),
    ];
    let graphs = "SELECT ?s { GRAPH ?g { ?s ?p ?o } }";
    let inferred = "SELECT ?s { ?s a <urn:e:P> }";
    let line = |reader: &str, query: &str| {
        format!(
            r#"{{"data": "graphs.trig", "level": "store", "mode": "owl2-rl", "query": "{query}"{reader}}}"#
        )
    };
    let mut questions = vec![line("", graphs), line("", inferred)];
    for (reader, ..) in cases {
        questions.extend(
            [graphs, inferred].map(|query| line(&format!(r#", "reader": {reader}"#), query)),
        );
    }
    questions.push(line(r#", "reader": {"reads": []}"#, graphs));
    questions.push(line(r#", "reader": {}"#, graphs).replace("store", "engine"));
    let got = ask("reader", &questions.join("\n"), &[]);
    let rows: Vec<_> = got.iter().map(|answer| answer["rows"].as_u64()).collect();
    assert_eq!(
        rows[..2],
        [Some(3), Some(2)],
        "without a reader everything is read: {got:?}"
    );
    for ((reader, seen, told), rows) in cases.iter().zip(rows[2..].chunks(2)) {
        assert_eq!(rows, [Some(*seen), Some(*told)], "{reader}");
    }
    let refused: Vec<_> = got[got.len() - 2..]
        .iter()
        .map(|a| a["error"].as_str().unwrap())
        .collect();
    assert!(
        refused[0].starts_with("question: unknown field `reads`"),
        "{refused:?}"
    );
    assert_eq!(
        refused[1],
        "question: this mode and a reader need the level `store`"
    );
}

/// A question with endpoints: one that answers, one that is down and one whose file isn't there.
fn with_endpoints(level: &str, query: &str, more: &str) -> String {
    let endpoints = r#"{"http://a/": "names.ttl", "http://b/": "down", "http://d/": "nmes.ttl"}"#;
    format!(
        r#"{{"data": "data.ttl", "level": "{level}", "endpoints": {endpoints}, "query": "PREFIX : <urn:e:> {query}"{more}}}"#
    )
}

fn served(form: &str) -> String {
    format!("SELECT * {{ ?x :n ?n . {form} {{ ?x :name ?name }} }}")
}

#[test]
fn an_endpoint_answers_the_request_it_gets_from_its_own_file_or_is_down() {
    // More bound values than one request takes: each part is asked for its own.
    let many: String = (0..450).map(|i| format!("<urn:e:{i}> ")).collect();
    for level in ["engine", "store"] {
        let line = |query: &str, more: &str| with_endpoints(level, query, more);
        let questions = [
            line(&served("SERVICE <http://a/>"), r#", "want": ["rows"]"#),
            line(&served("SERVICE <http://b/>"), ""),
            line(&served("SERVICE SILENT <http://b/>"), ""),
            line(
                &format!(
                    "SELECT * {{ VALUES ?x {{ {many}}} SERVICE <http://a/> {{ ?x :name ?name }} }}"
                ),
                "",
            ),
        ];
        let got = ask(&format!("endpoints-{level}"), &questions.join("\n"), &[]);
        let requests = |at: usize| got[at]["requests"].as_array().map(Vec::len);
        let row = got[0]["answer"][0].as_array().unwrap();
        for cell in ["\"1\"", "\"ex\"", "<urn:e:x>"] {
            assert!(row.contains(&json!(cell)), "{level}: {cell} in {row:?}");
        }
        assert_eq!(
            (&got[0]["rows"], requests(0), &got[0]["requests"][0][0]),
            (&json!(1), Some(1), &json!("http://a/")),
            "{level}"
        );
        let down = got[1]["error"].as_str().unwrap();
        assert!(
            down.starts_with("failed: ") && down.ends_with("<http://b/>: down"),
            "{level}: {down}"
        );
        assert_eq!(
            (&got[2]["rows"], requests(2)),
            (&json!(3), Some(1)),
            "{level}: SILENT"
        );
        assert_eq!(
            (&got[3]["rows"], requests(3)),
            (&json!(1), Some(3)),
            "{level}: in parts of 200"
        );
    }
    let asked = |role: &str| {
        with_endpoints(
            "store",
            &served("SERVICE <http://a/>"),
            &format!(r#", "reader": {role}"#),
        )
    };
    let readers = [
        asked(r#"{"default_graph": "read"}"#),
        asked(r#"{"default_graph": "read", "service": true}"#),
    ];
    let got = ask("endpoints-readers", &readers.join("\n"), &[]);
    assert!(
        got[0]["error"].as_str().unwrap().contains("may not call"),
        "{}",
        got[0]
    );
    assert_eq!(got[1]["rows"], 1, "a role with the right to call");
}

#[test]
fn a_slip_of_the_asker_s_is_no_endpoint_that_is_down() {
    // SILENT doesn't hide it, nor does an update, a request within a request or a question that names no endpoint at all.
    let update = r#", "then": ["INSERT { ?x a ?name } WHERE { SERVICE SILENT <http://a/> { ?x ?p ?name } }"]"#;
    let within = "SELECT * { SERVICE <http://a/> { ?x :name ?name . SERVICE SILENT <http://c/> { ?x :n ?n } } }";
    let cases = [
        (
            served("SERVICE SILENT <http://d/>"),
            "",
            "endpoint: <http://d/>: ",
        ),
        (
            served("SERVICE SILENT <http://c/>"),
            "",
            "endpoint: <http://c/>: not an endpoint",
        ),
        (served("SERVICE <http://d/>"), "", "endpoint: <http://d/>: "),
        (
            within.to_owned(),
            "",
            "endpoint: <http://c/>: not an endpoint",
        ),
        (
            "SELECT * { ?x :n ?n }".to_owned(),
            update,
            "data: endpoint: <http://a/>: not an endpoint",
        ),
    ];
    for level in ["engine", "store"] {
        let mut lines: Vec<String> = cases
            .iter()
            .map(|(query, more, _)| with_endpoints(level, query, more))
            .collect();
        lines.push(format!(r#"{{"data": "data.ttl", "level": "{level}", "query": "ASK {{ SERVICE SILENT <http://a/> {{ ?s ?p ?o }} }}"}}"#));
        let got = ask(&format!("slips-{level}"), &lines.join("\n"), &[]);
        let wanted = cases
            .iter()
            .map(|(.., wanted)| *wanted)
            .chain(["endpoint: <http://a/>: not an endpoint"]);
        for (answer, wanted) in got.iter().zip(wanted) {
            assert!(
                answer["error"]
                    .as_str()
                    .is_some_and(|e| e.starts_with(wanted)),
                "{level}: {wanted}: {answer}"
            );
        }
    }
}
