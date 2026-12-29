//! Readiness (`/readyz`) and the repository's report (`/dataset/info`) agree on a store whose
//! data holds a clash, whichever profile finds it. Under `owl2-dl` both read the verdict a
//! check of the current version left, and run none (docs/spec/reasoning-semantics.md,
//! "Consistency" and the `owl2-dl` row, under the default policy).

use axum::body::Body;
use axum::http::{Method, Request};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::AppState;
use nrese_server::policy::PolicyConfig;
use nrese_store::{BulkLoadRequest, GraphTarget, QlConsistency, StoreConfig};
use serde_json::Value;
use tower::util::ServiceExt;

use crate::support::{body_text, build_app, test_state_with_store_config};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const PREFIXES: &str = "@prefix : <http://example.com/> .\n\
     @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
     @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
     @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n";

/// `:x` is an `:A`, which has an `:r` to a `:B` and only `:r`s to `:C`s, disjoint from `:B`:
/// no model, and no OWL 2 RL rule sees it (no `:r` edge to fire `cls-avf`).
const DL_ONLY: &str = ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; \
     owl:someValuesFrom :B ] , [ a owl:Restriction ; owl:onProperty :r ; owl:allValuesFrom :C ] . \
     :B owl:disjointWith :C . :x a :A .";

/// A read that needs the version's consistency under `owl2-dl`: checked where it isn't known.
const READ: &str = "SELECT ?x WHERE { ?x a <http://example.com/B> }";

/// Why a read isn't complete there, as the report says it too.
const DL_CLASH: &str = "the data is inconsistent under OWL 2 DL, so it entails every answer";

/// The store as a server starts it in `mode`, then `data` loaded past the pipeline and the
/// inferences rebuilt, as `nrese-server load` leaves it.
fn loaded(config: StoreConfig, mode: ReasoningMode, data: &str) -> TestResult<AppState> {
    let reasoner = ReasonerConfig::for_mode(mode);
    let program = reasoner.materialised_program().expect("a rules program");
    let state = test_state_with_store_config(config, PolicyConfig::default(), reasoner)?;
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("data.ttl");
    std::fs::write(&file, format!("{PREFIXES}{data}"))?;
    state.store().bulk_load(&BulkLoadRequest {
        files: vec![file],
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid: None,
    })?;
    state.store().rematerialise(program)?;
    Ok(state)
}

/// The response's HTTP status and body.
async fn send(
    app: &axum::Router,
    (method, uri): (Method, &str),
    sparql: Option<(&str, &str)>,
) -> TestResult<(u16, String)> {
    let mut request = Request::builder().uri(uri).method(method);
    let body = match sparql {
        Some((kind, text)) => {
            request = request.header("content-type", format!("application/sparql-{kind}"));
            Body::from(text.to_owned())
        }
        None => Body::empty(),
    };
    let response = app.clone().oneshot(request.body(body)?).await?;
    let status = response.status().as_u16();
    Ok((status, body_text(response).await?))
}

/// `/readyz`'s HTTP status and word (`200 ready`), after checking that the report says the same
/// word; and the report.
async fn readiness(app: &axum::Router) -> TestResult<(String, Value)> {
    let (code, readyz) = send(app, (Method::GET, "/readyz"), None).await?;
    let readyz: Value = serde_json::from_str(&readyz)?;
    let info = send(app, (Method::GET, "/dataset/info"), None).await?.1;
    let info: Value = serde_json::from_str(&info)?;
    assert_eq!(
        readyz["status"], info["status"],
        "/readyz and the report disagree: {info}"
    );
    let word = readyz["status"].as_str().unwrap_or_default();
    Ok((format!("{code} {word}"), info))
}

/// Spec: a clash of the rules, one of the OWL 2 QL assessment, and one only OWL 2 DL finds,
/// from the read that checked the version, quarantine the store ("Data inconsistent before a
/// commit is quarantined, not locked"). One only OWL 2 DL finds that nothing has checked yet
/// doesn't, nor one only the closure finds under OWL 2 QL. The report then says `inconsistent`,
/// why, and the number the rules found: none. The write that repairs the data makes the store
/// ready and `consistent` again.
#[tokio::test(flavor = "multi_thread")]
async fn readiness_and_the_report_agree_on_every_clash() -> TestResult {
    let mut rows = Vec::new();
    let clash = ":A owl:disjointWith :B . :x a :A , :B .";
    let rules = loaded(StoreConfig::in_memory(), ReasoningMode::Owl2Rl, clash)?;
    let held = readiness(&build_app(rules)).await?.0;
    rows.push(("rules clash", held, "503 quarantined".to_owned()));

    let ql = StoreConfig::in_memory().with_ql_consistency(QlConsistency::On);
    let clash = "[] a owl:AllDisjointClasses ; owl:members ( :A :B :C ) . :x a :A , :B .";
    let app = build_app(loaded(ql.clone(), ReasoningMode::Owl2Ql, clash)?);
    let held = readiness(&app).await?.0;
    rows.push(("OWL 2 QL clash", held, "503 quarantined".to_owned()));
    let closure =
        ":d a owl:DatatypeProperty ; rdfs:range xsd:integer . :x :d \"abc\"^^xsd:integer .";
    let app = build_app(loaded(ql, ReasoningMode::Owl2Ql, closure)?);
    let ready = readiness(&app).await?.0;
    rows.push((
        "clash only the closure finds",
        ready,
        "200 ready".to_owned(),
    ));

    let dl = loaded(StoreConfig::in_memory(), ReasoningMode::Owl2Dl, DL_ONLY)?;
    let app = build_app(dl);
    let told = |(status, info): (String, Value)| {
        format!(
            "{status}, {}, violations {}, {}; dl {}",
            info["consistency"],
            info["violations"],
            info["consistency_reason"],
            info["dl"]["consistency"]
        )
    };
    rows.push((
        "DL-only clash, not checked",
        told(readiness(&app).await?),
        "200 ready, \"consistent\", violations null, null; dl \"unknown\"".to_owned(),
    ));
    send(
        &app,
        (Method::POST, "/dataset/query"),
        Some(("query", READ)),
    )
    .await?;
    rows.push((
        "DL-only clash, read",
        told(readiness(&app).await?),
        format!(
            "503 quarantined, \"inconsistent\", violations 0, \"{DL_CLASH}\"; dl \"inconsistent\""
        ),
    ));
    let repair = "PREFIX : <http://example.com/> DELETE DATA { :x a :A . }";
    send(
        &app,
        (Method::POST, "/dataset/update"),
        Some(("update", repair)),
    )
    .await?;
    rows.push((
        "DL-only clash, repaired",
        told(readiness(&app).await?),
        "200 ready, \"consistent\", violations null, null; dl \"consistent\"".to_owned(),
    ));

    let wrong: Vec<_> = rows
        .iter()
        .filter(|(_, got, want)| got != want)
        .map(|(row, got, want)| format!("{row}: {got}, not {want}"))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (docs/spec/reasoning-semantics.md, "Consistency": the log says when a check finds the
/// data inconsistent under OWL 2 DL): the read whose check takes the store out of service is
/// one line of the log, with the report's reason and the revision. Another read of the version
/// adds none, nor does a commit accepted on such data, which leaves it inconsistent.
#[tokio::test]
async fn the_check_that_finds_an_owl2_dl_clash_is_one_line_of_the_log() -> TestResult {
    let state = loaded(StoreConfig::in_memory(), ReasoningMode::Owl2Dl, DL_ONLY)?;
    let store = state.store();
    let log = crate::fault_log_tests::Log::default();
    let read =
        || tracing::dispatcher::with_default(&log.dispatch(), || store.execute_query_str(READ));
    read()?;
    let lines = log.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let revision = format!("revision={}", store.current_revision());
    for told in [DL_CLASH, &revision] {
        assert!(lines[0].contains(told), "{told}: {lines:?}");
    }
    read()?;
    assert_eq!(log.lines(), Vec::<String>::new(), "a second read");
    let write = "PREFIX : <http://example.com/> INSERT DATA { :z a :C }";
    let commit = || state.pipeline().execute_update_str(write);
    tracing::dispatcher::with_default(&log.dispatch(), commit)?;
    assert!(store.is_quarantined(), "setup: still inconsistent");
    assert_eq!(log.lines(), Vec::<String>::new(), "a commit");
    Ok(())
}

/// Spec (docs/spec/reasoning-semantics.md, "Consistency"): beside `consistent`, and only there, the
/// report says what the word rests on: `rules`, the rules in use found no contradiction, or
/// `proven`, a check found that the data can all be true together. Where the data import an
/// ontology that isn't loaded (OWL 2 Structural Specification §3.4), it names it, since the word
/// then speaks of the loaded data alone.
#[tokio::test(flavor = "multi_thread")]
async fn consistent_says_what_it_rests_on_and_which_import_is_missing() -> TestResult {
    const IMPORT: &str = ":o a owl:Ontology ; owl:imports <http://example.com/absent> .";
    let plain = ":Dog rdfs:subClassOf :Animal . :rex a :Dog .";
    let union = ":Dog rdfs:subClassOf [ owl:unionOf ( :Big :Small ) ] . :rex a :Dog .";
    let ql = StoreConfig::in_memory().with_ql_consistency(QlConsistency::On);
    let memory = StoreConfig::in_memory;
    let mut wrong = Vec::new();
    for (case, config, mode, data, read, due) in [
        (
            "rules",
            memory(),
            ReasoningMode::Owl2Rl,
            plain,
            false,
            "consistent rules -",
        ),
        (
            "a clash",
            memory(),
            ReasoningMode::Owl2Rl,
            ":A owl:disjointWith :B . :x a :A , :B .",
            false,
            "inconsistent - -",
        ),
        (
            "no check asked yet",
            memory(),
            ReasoningMode::Owl2Dl,
            union,
            false,
            "consistent rules -",
        ),
        (
            "checked by the engines",
            memory(),
            ReasoningMode::Owl2Dl,
            union,
            true,
            "consistent proven -",
        ),
        (
            "decided by the rules alone",
            memory(),
            ReasoningMode::Owl2Dl,
            plain,
            true,
            "consistent rules -",
        ),
        (
            "OWL 2 QL's own check",
            ql,
            ReasoningMode::Owl2Ql,
            plain,
            false,
            "consistent proven -",
        ),
        (
            "without that check",
            memory(),
            ReasoningMode::Owl2Ql,
            plain,
            false,
            "not-assessed - -",
        ),
    ] {
        for (import, missing) in [("", "-"), (IMPORT, "http://example.com/absent")] {
            // An import that isn't loaded leaves OWL 2 QL's check undecided.
            let due = match (import, due) {
                ("", due) => due.to_owned(),
                (_, due) if case.starts_with("OWL 2 QL") => {
                    due.replace("consistent proven", "undecided -")
                }
                (_, due) if due.starts_with("consistent") => {
                    due.replace(" -", &format!(" {missing}"))
                }
                (_, due) => due.to_owned(),
            };
            let app = build_app(loaded(config.clone(), mode, &format!("{data} {import}"))?);
            if read {
                let ask = Some((
                    "query",
                    "SELECT ?x WHERE { ?x a <http://example.com/Animal> }",
                ));
                send(&app, (Method::POST, "/dataset/query"), ask).await?;
            }
            let info = readiness(&app).await?.1;
            let field = |name: &str| info[name].as_str().unwrap_or("-").to_owned();
            let told = ["consistency", "consistency_ground", "unread_import"]
                .map(field)
                .join(" ");
            if told != due {
                wrong.push(format!("{case}, import {missing}: {told}, due {due}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// A rebuild's report says what its word rests on too, the rules (as above).
#[test]
fn a_rebuilds_report_says_what_consistent_rests_on() -> TestResult {
    let program = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl).materialised_program();
    let data = ":o a owl:Ontology ; owl:imports <http://example.com/absent> . :rex a :Dog .";
    let state = loaded(StoreConfig::in_memory(), ReasoningMode::Owl2Rl, data)?;
    let report = state
        .store()
        .rematerialise(program.expect("a rules program"))?;
    let told = serde_json::to_value(&report.consistency)?;
    let due = serde_json::json!({
        "verdict": "consistent",
        "causes": [],
        "ground": "rules",
    });
    assert_eq!(told, due);
    Ok(())
}

/// Spec (OWL 2 Direct Semantics §2.1, §2.5): `:C` asks each of its instances for a value of `:T`.
/// Where nothing defines `:T`, a literal of it is all that shows it has one, so a delete of that
/// literal's statement, which takes away no other axiom, can take the data's last model. `proven`
/// is therefore never told by the version before; with `xsd:string` for `:T` it is right on both
/// sides of the delete.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_of_the_only_value_of_an_undefined_datatype_proves_nothing() -> TestResult {
    let mut wrong = Vec::new();
    for (datatype, declared, due) in [
        (":T", ":T a rdfs:Datatype .", "consistent rules unknown"),
        ("xsd:string", "", "consistent proven consistent"),
    ] {
        let data = format!(
            "{declared} :p a owl:DatatypeProperty . :C a owl:Class ; rdfs:subClassOf \
             [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom {datatype} ] . \
             :x a :C ; :p \"a\"^^{datatype} ."
        );
        let app = build_app(loaded(
            StoreConfig::in_memory(),
            ReasoningMode::Owl2Dl,
            &data,
        )?);
        let query = (Method::POST, "/dataset/query");
        send(&app, query.clone(), Some(("query", READ))).await?;
        let mut told = vec![readiness(&app).await?.1];
        let delete = "PREFIX : <http://example.com/> DELETE WHERE { :x :p ?value }";
        let update = (Method::POST, "/dataset/update");
        let (code, body) = send(&app, update, Some(("update", delete))).await?;
        assert!((200..300).contains(&code), "{code}: {body}");
        told.push(readiness(&app).await?.1);
        send(&app, query, Some(("query", READ))).await?;
        told.push(readiness(&app).await?.1);
        for (when, info) in ["before the delete", "after it", "read after it"]
            .iter()
            .zip(told)
        {
            let fields = [
                &info["consistency"],
                &info["consistency_ground"],
                &info["dl"]["consistency"],
            ];
            let told = fields.map(|field| field.as_str().unwrap_or("-")).join(" ");
            if told != due {
                wrong.push(format!("{datatype}, {when}: {told}, due {due}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (docs/spec/reasoning-semantics.md, "Consistency": `proven` says that the data can all be
/// true together): on an ontology in OWL 2 RL the rules decide, and they don't judge a value the
/// store can't represent, nor one of a datatype the ontology names itself. The first three stores
/// have no model, the fourth has one only if two values nobody knows are one. So the word rests on
/// `rules` there, also where every value is judged; and a read after a restart, which checks
/// nothing, leaves OWL 2 DL's own word unknown. Off that profile a check proves it: `proven`, but
/// for a restart until a read.
#[tokio::test(flavor = "multi_thread")]
async fn proven_is_not_told_where_the_rules_alone_decide() -> TestResult {
    const ONE: &str = ":p a owl:DatatypeProperty , owl:FunctionalProperty .";
    let digits = "9".repeat(60);
    let ranged = |range: &str| format!(":p a owl:DatatypeProperty ; rdfs:range xsd:{range} .");
    let by_rules = "rules consistent, rules consistent, rules consistent, rules unknown, \
                    rules unknown, rules consistent, rules unknown, rules unknown";
    let checked = "proven consistent, proven consistent, proven consistent, rules unknown, \
                   proven consistent, proven consistent, rules unknown, proven consistent";
    let mut wrong = Vec::new();
    for (case, schema, values, due) in [
        (
            "60 digits under xsd:byte",
            ranged("byte"),
            format!(":a :p \"{digits}\"^^xsd:integer ."),
            by_rules,
        ),
        (
            "19 digits of a second under xsd:integer",
            ranged("integer"),
            ":a :p \"2000-01-01T00:00:00.1234567890123456789Z\"^^xsd:dateTime .".to_owned(),
            by_rules,
        ),
        (
            "two values of 60 digits where one may be",
            ONE.to_owned(),
            format!(":a :p \"{digits}\"^^xsd:integer , \"{digits}8\"^^xsd:integer ."),
            by_rules,
        ),
        (
            "two values of the ontology's own datatype where one may be",
            ONE.to_owned(),
            ":a :p \"x\"^^:T , \"y\"^^:T .".to_owned(),
            by_rules,
        ),
        (
            "a small number under xsd:byte",
            ranged("byte"),
            ":a :p 7 .".to_owned(),
            by_rules,
        ),
        (
            "a union, outside OWL 2 RL",
            ":A rdfs:subClassOf [ owl:unionOf ( :C :D ) ] .".to_owned(),
            ":a a :A ; :p 7 .".to_owned(),
            checked,
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let start = || -> TestResult<axum::Router> {
            let reasoner = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl);
            let config = StoreConfig::on_disk(dir.path());
            let state = test_state_with_store_config(config, PolicyConfig::default(), reasoner)?;
            Ok(build_app(state))
        };
        let write = |text: String| {
            let prefixes = PREFIXES.replace("@prefix", "PREFIX").replace("> .", ">");
            format!("{prefixes}{text}")
        };
        let insert = write(format!("INSERT DATA {{ {schema} {values} }}"));
        let another = write("INSERT DATA { :b a :B }".to_owned());
        let delete = write("DELETE WHERE { :a :p ?value }".to_owned());
        let mut told = Vec::new();
        let mut app = start()?;
        for step in [
            Some(("update", insert.as_str())),
            Some(("query", READ)),
            Some(("update", another.as_str())),
            None,
            Some(("query", READ)),
            Some(("update", delete.as_str())),
            None,
            Some(("query", READ)),
        ] {
            if let Some((kind, _)) = step {
                let uri = format!("/dataset/{kind}");
                let (code, body) = send(&app, (Method::POST, &uri), step).await?;
                assert!((200..300).contains(&code), "{case}: {code}: {body}");
            } else {
                drop(app);
                app = start()?;
            }
            let info = readiness(&app).await?.1;
            assert_eq!(info["consistency"], "consistent", "{case}: {info}");
            let words = [&info["consistency_ground"], &info["dl"]["consistency"]];
            told.push(words.map(|word| word.as_str().unwrap_or("-")).join(" "));
        }
        let told = told.join(", ");
        if told != due {
            wrong.push(format!("{case}: {told}; due {due}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
