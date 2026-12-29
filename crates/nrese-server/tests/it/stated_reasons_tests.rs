//! A `complete` and a "doesn't hold" are told only where nothing is known against them. An
//! ontology the data import that isn't loaded is (OWL 2 Structural Specification §3.4: an
//! ontology means its import closure), since its axioms may add an answer. Beside it, the
//! stores where the word is right and stays. `entails` and `entails_dl`, which no route
//! reaches: `nrese-store/tests/it/dl/entailment/imports.rs`.

use std::collections::BTreeSet;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;
use serde_json::{Value, json};
use tower::util::ServiceExt;

use crate::draft_check_tests::{capabilities, check, request};
use crate::support::{body_text, test_app_with_store_config};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const EX: &str = "http://example.com/";
const TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const PREFIXES: &str = "@prefix : <http://example.com/> .\n\
     @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
     @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";

/// What the reason of an import that isn't loaded says, beside its IRI, [`ABSENT`].
const NOT_LOADED: &str = "no ontology with that IRI is loaded";
const ABSENT: &str = "http://example.com/absent";
/// An ontology whose import isn't loaded, the same with it loaded, one that imports the
/// `owl:` vocabulary, whose meaning is built in, and one that imports nothing.
const MISSING: &str = ":o a owl:Ontology ; owl:imports <http://example.com/absent> .";
const LOADED: &str = ":o a owl:Ontology ; owl:imports <http://example.com/absent> . \
     <http://example.com/absent> a owl:Ontology .";
const BUILT_IN: &str = ":o a owl:Ontology ; owl:imports <http://www.w3.org/2002/07/owl> .";
const NONE: &str = ":o a owl:Ontology .";
/// The ontologies with nothing left unread.
const READ: [(&str, &str); 3] = [
    ("the import loaded", LOADED),
    ("the owl: vocabulary imported", BUILT_IN),
    ("nothing imported", NONE),
];

/// `:s` is a `:Student`, so a `:Person`; nothing says that it is an `:Other`.
const DATA: &str = ":Student a owl:Class ; rdfs:subClassOf :Person . :Person a owl:Class . \
     :Other a owl:Class . :s a :Student .";
/// No model: everything has an `:r` to something that can't be.
const CLASH: &str = "owl:Thing rdfs:subClassOf \
     [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom owl:Nothing ] .";

const PLAIN_AND_ONE: [&str; 2] = ["", "&justifications=one"];
/// The lists are OWL 2 DL's in every mode: with it, with the rules only, without reasoning.
const LISTS_IN: [ReasoningMode; 3] = [
    ReasoningMode::Owl2Dl,
    ReasoningMode::Owl2Rl,
    ReasoningMode::Disabled,
];
/// The modes that reason with an OWL 2 profile, so with an ontology's import closure.
const OWL_2: [ReasoningMode; 3] = [
    ReasoningMode::Owl2Dl,
    ReasoningMode::Owl2Rl,
    ReasoningMode::Owl2Ql,
];

/// A server over `ontology` (Turtle, with [`PREFIXES`]) under `mode`, as it starts with it.
fn serving(mode: ReasoningMode, ontology: &str) -> TestResult<Router> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ontology.ttl");
    std::fs::write(&path, format!("{PREFIXES}{ontology}"))?;
    test_app_with_store_config(
        StoreConfig::in_memory().with_ontology(path),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(mode),
    )
}

/// The status, NRESE-Completeness (empty without one) and the JSON body of `GET uri`.
async fn get(app: &Router, uri: &str) -> TestResult<(StatusCode, String, Value)> {
    let request = Request::get(uri)
        .header("accept", "application/json")
        .body(Body::empty())?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let header = response.headers().get("nrese-completeness");
    let header = header.map_or(Ok(""), |value| value.to_str())?.to_owned();
    let body = serde_json::from_str(&body_text(response).await?)?;
    Ok((status, header, body))
}

/// Why `subject` is a `class`, asked with `how` (`&justifications=…`, or empty).
async fn explain(
    app: &Router,
    (subject, class): (&str, &str),
    how: &str,
) -> TestResult<(StatusCode, String, Value)> {
    let terms = serde_urlencoded::to_string([
        ("subj", format!("<{EX}{subject}>")),
        ("pred", format!("<{TYPE}>")),
        ("obj", format!("<{EX}{class}>")),
    ])?;
    get(
        app,
        &format!("/api/v1/repositories/nrese/explain?{terms}{how}"),
    )
    .await
}

/// Whether one of `reasons` names the import that isn't loaded.
fn names_the_import(reasons: &Value) -> bool {
    let reasons = reasons.as_array().into_iter().flatten();
    (reasons.map(Value::to_string))
        .any(|reason| reason.contains(ABSENT) && reason.contains(NOT_LOADED))
}

/// Whether the answer is "undecided": the 422 of an incomplete answer, not a "doesn't hold".
fn is_undecided(status: StatusCode, body: &Value) -> bool {
    status == StatusCode::UNPROCESSABLE_ENTITY
        && body["type"] == "https://nrese.dev/problems/incomplete-answer"
}

/// The pairs of classes listed, and the types of `:s`, by their local names.
fn pairs_and_types(body: &Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let name = |value: &Value| {
        let iri = value.as_str().unwrap_or("?");
        iri.strip_prefix(EX).unwrap_or(iri).to_owned()
    };
    let each = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let pairs = (each(&body["subsumptions"]).iter())
        .map(|pair| format!("{} < {}", name(&pair[0]), name(&pair[1])))
        .collect();
    let types = body["types"][format!("{EX}s")].clone();
    (pairs, each(&types).iter().map(name).collect())
}

/// The list at `route` beside an import that isn't loaded, in every mode: consistent, with its
/// entries, and `complete` in neither the header nor the body, which names the import.
async fn assert_a_list_names_the_import(
    route: &str,
    (pairs, types): (&[&str], &[&str]),
) -> TestResult {
    let entries = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    };
    let mut wrong = Vec::new();
    for mode in LISTS_IN {
        let app = serving(mode, &format!("{MISSING} {DATA}"))?;
        let (status, header, body) = get(&app, route).await?;
        assert_eq!(status, StatusCode::OK, "{mode:?}: {body}");
        assert_eq!(body["consistency"], "consistent", "{mode:?}: {body}");
        assert_eq!(
            pairs_and_types(&body),
            (entries(pairs), entries(types)),
            "{mode:?}: {body}"
        );
        if body["complete"] != false
            || !header.starts_with("sound-only;")
            || !names_the_import(&body["incomplete"])
        {
            wrong.push(format!("{mode:?}: {header}; {body}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (OWL 2 Structural Specification §3.4): the import may put a class below another, so
/// the list of classes isn't told to have every pair.
#[tokio::test]
async fn the_classes_beside_an_import_not_loaded_are_not_told_complete() -> TestResult {
    let pairs = ["Student < Person"];
    assert_a_list_names_the_import("/dataset/classification", (&pairs, &[])).await
}

/// Spec: as above: the import may give an individual another type.
#[tokio::test]
async fn the_types_beside_an_import_not_loaded_are_not_told_complete() -> TestResult {
    let types = ["Person", "Student"];
    assert_a_list_names_the_import("/dataset/realisation", (&[], &types)).await
}

/// Spec: as above, the other way: with nothing left unread both lists are `complete`; and so
/// they are beside a missing import where the data have no model, which no axiom more changes.
#[tokio::test]
async fn the_lists_stay_complete_where_an_import_can_add_nothing() -> TestResult {
    let cases = READ.map(|(what, header)| (what, format!("{header} {DATA}"), "consistent"));
    let clash = format!("{MISSING} {DATA} {CLASH}");
    let mut wrong = Vec::new();
    let clash = ("a contradiction, the import missing", clash, "inconsistent");
    for (what, ontology, consistency) in cases.into_iter().chain([clash]) {
        for mode in LISTS_IN {
            let app = serving(mode, &ontology)?;
            for route in ["/dataset/classification", "/dataset/realisation"] {
                let (_, header, body) = get(&app, route).await?;
                let told = (&body["consistency"], &body["complete"], &body["incomplete"]);
                if told != (&json!(consistency), &json!(true), &json!([]))
                    || !header.starts_with("complete;")
                {
                    wrong.push(format!("{what}, {mode:?}, {route}: {header}; {body}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// A draft's check of its reasoning: the header `imports` (N-Triples) and `data` beside the
/// class `:Student` below `:Person`.
async fn draft(imports: &str, data: &str) -> TestResult<Value> {
    let app = crate::support::test_app()?;
    let mut asked = request(&capabilities(&app).await?);
    let sub_class = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
    let schema = format!(
        "<{EX}Student> <{TYPE}> <{OWL}Class> .\n<{EX}Person> <{TYPE}> <{OWL}Class> .\n\
         <{EX}Student> <{sub_class}> <{EX}Person> .\n{imports}"
    );
    asked["operation"] = json!("reasoning");
    asked["inputs"] = json!({"data": data, "schema": schema});
    let reply = check(&app, asked).await?;
    assert_eq!(reply["terminal_status"], "completed", "{reply}");
    Ok(reply)
}

fn draft_import() -> String {
    format!("<{EX}o> <{TYPE}> <{OWL}Ontology> .\n<{EX}o> <{OWL}imports> <{ABSENT}> .\n")
}

/// Spec (`DraftOutcome::complete`: "the answer covers everything asked"): a draft whose
/// import isn't among its inputs isn't checked whole. That the rest has a model stays told.
#[tokio::test]
async fn a_draft_beside_an_import_not_loaded_is_not_checked_whole() -> TestResult {
    let member = format!("<{EX}s> <{TYPE}> <{EX}Student> .\n");
    let reply = draft(&draft_import(), &member).await?;
    assert_eq!(reply["logical_consistent"], true, "{reply}");
    assert!(
        reply["complete"] == false && names_the_import(&reply["unsupported"]),
        "{reply}"
    );
    Ok(())
}

/// Spec: as above, the other way: a draft with its import among its inputs, or without one,
/// is checked whole; so is one without a model, whatever it imports.
#[tokio::test]
async fn a_draft_with_nothing_unread_or_without_a_model_is_checked_whole() -> TestResult {
    let member = format!("<{EX}s> <{TYPE}> <{EX}Student> .\n");
    let clash = format!("<{EX}s> <{TYPE}> <{OWL}Nothing> .\n");
    let missing = draft_import();
    let loaded = format!("{missing}<{ABSENT}> <{TYPE}> <{OWL}Ontology> .\n");
    let mut wrong = Vec::new();
    for (what, imports, data, consistent) in [
        ("the import loaded", loaded.as_str(), &member, true),
        ("nothing imported", "", &member, true),
        ("a contradiction", missing.as_str(), &clash, false),
    ] {
        let reply = draft(imports, data).await?;
        let told = (&reply["logical_consistent"], &reply["complete"]);
        if told != (&json!(consistent), &json!(true)) {
            wrong.push(format!("{what}: {reply}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (docs/ops/http-api.md, `GET …/repositories/{id}/explain`: 404 only where the statement
/// doesn't hold): the import may make `:s` an `:Other`, so that is undecided, and the answer
/// names the import; under each OWL 2 mode, plain and asked for a justification.
#[tokio::test]
async fn a_statement_an_import_not_loaded_may_give_is_undecided() -> TestResult {
    let mut wrong = Vec::new();
    for mode in OWL_2 {
        let app = serving(mode, &format!("{MISSING} {DATA}"))?;
        for how in PLAIN_AND_ONE {
            let (status, _, body) = explain(&app, ("s", "Other"), how).await?;
            if !is_undecided(status, &body) || !names_the_import(&body["reasons"]) {
                wrong.push(format!("{mode:?}, {how:?}: {status}, {body}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec: as above, the other way: "doesn't hold" is known and told with nothing left unread,
/// and under `rdfs`, where `owl:imports` means nothing. Beside a missing import, which takes
/// nothing away, a statement that holds is explained, and so is any where the data have no
/// model.
#[tokio::test]
async fn what_no_import_changes_is_told_as_it_is() -> TestResult {
    let mut cases = Vec::new();
    for mode in OWL_2 {
        for (what, header) in READ {
            let ontology = format!("{header} {DATA}");
            cases.push((what, mode, ontology, "Other", StatusCode::NOT_FOUND));
        }
        let ontology = format!("{MISSING} {DATA}");
        cases.push(("it holds", mode, ontology, "Person", StatusCode::OK));
    }
    let missing = format!("{MISSING} {DATA}");
    let clash = format!("{missing} {CLASH}");
    let (rdfs, dl) = (ReasoningMode::Rdfs, ReasoningMode::Owl2Dl);
    cases.push(("rdfs", rdfs, missing, "Other", StatusCode::NOT_FOUND));
    cases.push(("a contradiction", dl, clash, "Other", StatusCode::OK));
    let mut wrong = Vec::new();
    for (what, mode, ontology, class, wanted) in cases {
        let app = serving(mode, &ontology)?;
        for how in PLAIN_AND_ONE {
            let (status, _, body) = explain(&app, ("s", class), how).await?;
            if status != wanted {
                wrong.push(format!("{what}, {mode:?}, {how:?}: {status}, {body}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// The answers that speak of every justification: all of them, the statements in each, those
/// in any, the smallest.
const OF_ALL: [&str; 4] = ["all", "core", "union", "top-k"];

/// Spec (OWL 2 Structural Specification §3.4; docs/design/owl2-dl.md §10): under `owl2-rl` too
/// the import may bring `:s a :Person` another justification, so no answer that speaks of
/// every one is told to be exact. What the rules found stays: one, of two statements.
#[tokio::test]
async fn all_justifications_beside_an_import_not_loaded_are_not_told_complete() -> TestResult {
    let app = serving(ReasoningMode::Owl2Rl, &format!("{MISSING} {DATA}"))?;
    let mut wrong = Vec::new();
    for mode in OF_ALL {
        let how = format!("&justifications={mode}");
        let (status, header, body) = explain(&app, ("s", "Person"), &how).await?;
        assert_eq!(status, StatusCode::OK, "{mode}: {body}");
        let found = match mode {
            "core" | "union" => &body["statements"],
            _ => &body["justifications"][0],
        };
        assert_eq!(found.as_array().map(Vec::len), Some(2), "{mode}: {body}");
        assert!(body["justifications"][1].is_null(), "{mode}: {body}");
        if body["complete"] != false
            || header.starts_with("complete")
            || !header.contains(NOT_LOADED)
        {
            wrong.push(format!("{mode}: {header}; {body}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec: as above, the other way: with nothing left unread they are exact, and told so; and
/// `one` is beside a missing import too, since the one asked for was found.
#[tokio::test]
async fn justifications_no_import_changes_stay_complete() -> TestResult {
    let mut cases = vec![("the import missing", MISSING, "one")];
    for (what, header) in READ {
        cases.extend(OF_ALL.map(|mode| (what, header, mode)));
    }
    let mut wrong = Vec::new();
    for (what, header, mode) in cases {
        let app = serving(ReasoningMode::Owl2Rl, &format!("{header} {DATA}"))?;
        let how = format!("&justifications={mode}");
        let (_, claim, body) = explain(&app, ("s", "Person"), &how).await?;
        if body["complete"] != true || !claim.starts_with("complete;") {
            wrong.push(format!("{what}, {mode}: {claim}; {body}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (docs/spec/reasoning-semantics.md, "User rules with `owl2-dl`": they never see what only
/// OWL 2 DL entails): `:w` is a `:B` or a `:C`, so by OWL 2 DL a `:D`, and by the user rule then an
/// `:E`, which neither side finds. So beside user rules no statement is told not to hold, whichever
/// it is; without them, and under `owl2-rl`, which sees all its rules see, it is. What holds is
/// explained as before.
#[tokio::test]
async fn beside_user_rules_owl2_dl_tells_no_statement_not_to_hold() -> TestResult {
    const DATA: &str = ":w a [ a owl:Class ; owl:unionOf ( :B :C ) ] . \
         :B a owl:Class ; rdfs:subClassOf :D . :C a owl:Class ; rdfs:subClassOf :D . \
         :D a owl:Class . :E a owl:Class . :Other a owl:Class .";
    const RULE: &str = "@prefix : <http://example.com/> .\n{ ?x a :D } => { ?x a :E } .\n";
    let (dl, rl) = (ReasoningMode::Owl2Dl, ReasoningMode::Owl2Rl);
    let (held, not_held) = (StatusCode::OK, StatusCode::NOT_FOUND);
    let undecided = StatusCode::UNPROCESSABLE_ENTITY;
    let mut wrong = Vec::new();
    for (mode, rule, wanted) in [
        (dl, true, [undecided, undecided, held]),
        (dl, false, [not_held, not_held, held]),
        (rl, true, [not_held; 3]),
    ] {
        let app = serving(mode, DATA)?;
        if rule {
            let request = Request::put("/api/v1/repositories/nrese/rules?name=classes.n3")
                .header("content-type", "text/n3")
                .body(Body::from(RULE))?;
            let response = app.clone().oneshot(request).await?;
            let status = response.status();
            assert_eq!(status, StatusCode::OK, "{}", body_text(response).await?);
        }
        for (class, wanted) in ["E", "Other", "D"].into_iter().zip(wanted) {
            for how in PLAIN_AND_ONE {
                let (status, _, body) = explain(&app, ("w", class), how).await?;
                let named = (body["reasons"].to_string()).contains("user rules run with OWL 2 DL");
                let told = (status, named, is_undecided(status, &body));
                if told != (wanted, wanted == undecided, wanted == undecided) {
                    wrong.push(format!(
                        "{mode:?}, {rule}, {class}, {how:?}: {status}, {body}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
