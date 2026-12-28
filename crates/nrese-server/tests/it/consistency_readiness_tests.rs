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
