//! Read replicas over HTTP (`replication.mode`): a replica started from its primary's
//! image follows the primary's log and answers as the primary does, inferences
//! included; it takes no writes; its status tells how far behind it is; only a primary
//! serves its log.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_server::ai::AiSuggestionService;
use nrese_server::policy::PolicyConfig;
use nrese_server::replication::{self, ReplicationConfig, ReplicationMode};
use nrese_server::{AppState, DeploymentPosture, build_app};
use nrese_store::{StoreConfig, StoreService};
use tower::util::ServiceExt;

use crate::support::{body_text, query_text};

const PREFIXES: &str = "PREFIX ex: <http://example.com/> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";

fn state(store: StoreService, replication: ReplicationConfig) -> AppState {
    let state = AppState::new(
        store,
        ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Rdfs)),
        PolicyConfig::default(),
        AiSuggestionService::disabled(),
        DeploymentPosture::OpenWorkbench,
    )
    .with_replication(replication);
    state.mark_ready();
    state
}

async fn update(base: &str, text: &str) {
    let response = reqwest::Client::new()
        .post(format!("{base}/dataset/update"))
        .header("content-type", "application/sparql-update")
        .body(format!("{PREFIXES}{text}"))
        .send()
        .await
        .expect("update");
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
}

/// Pulls until the replica has caught up.
async fn catch_up(primary: &str, replica: &AppState) {
    let client = reqwest::Client::new();
    while replication::pull_once(&client, primary, replica)
        .await
        .expect("pull")
        > 0
    {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_follows_its_primary() -> Result<(), Box<dyn std::error::Error>> {
    // The primary, on a real port, with RDFS reasoning.
    let primary_dir = tempfile::tempdir()?;
    let store = StoreService::new(StoreConfig::on_disk(primary_dir.path()))?;
    let program = ReasonerConfig::for_mode(ReasoningMode::Rdfs)
        .materialised_program()
        .expect("RDFS reasons");
    store.rematerialise(&program)?;
    let primary_state = state(
        store,
        ReplicationConfig {
            mode: ReplicationMode::Primary,
            ..ReplicationConfig::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let primary_app = build_app(primary_state.clone());
    tokio::spawn(async move {
        axum::serve(listener, primary_app).await.expect("primary");
    });
    update(
        &base,
        "INSERT DATA { ex:a a ex:C . ex:C rdfs:subClassOf ex:D }",
    )
    .await;

    // The replica starts from the primary's image.
    let replica_dir = tempfile::tempdir()?;
    let config = ReplicationConfig {
        mode: ReplicationMode::Replica,
        primary: Some(base.clone()),
        poll: std::time::Duration::from_millis(20),
        ..ReplicationConfig::default()
    };
    let revision = replication::bootstrap(&config, replica_dir.path())
        .await?
        .expect("an empty data directory takes the image");
    assert_eq!(revision, primary_state.store().current_revision());
    // A data directory holding a store keeps it.
    assert_eq!(
        replication::bootstrap(&config, replica_dir.path()).await?,
        None
    );
    let replica_state = state(
        StoreService::new(StoreConfig {
            replica: true,
            ..StoreConfig::on_disk(replica_dir.path())
        })?,
        config,
    );
    let replica_app = build_app(replica_state.clone());

    // Commits on the primary reach the replica, inferences with them.
    update(
        &base,
        "INSERT DATA { ex:b a ex:D . ex:D rdfs:subClassOf ex:E }",
    )
    .await;
    update(&base, "DELETE DATA { ex:a a ex:C }").await;
    update(&base, "INSERT DATA { GRAPH ex:g { ex:c a ex:C } }").await;
    catch_up(&base, &replica_state).await;
    assert_eq!(
        replica_state.store().current_revision(),
        primary_state.store().current_revision()
    );
    let primary_app = build_app(primary_state.clone());
    for query in [
        "SELECT ?x ?t WHERE { ?x a ?t } ORDER BY ?x ?t",
        "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
        "SELECT ?g ?x WHERE { GRAPH ?g { ?x a ex:C } } ORDER BY ?g ?x",
    ] {
        let query = format!("{PREFIXES}{query}");
        let (want, got) = (
            query_text(primary_app.clone(), &query).await?,
            query_text(replica_app.clone(), &query).await?,
        );
        assert_eq!(got, want, "{query}");
    }
    let inferred = query_text(
        replica_app.clone(),
        &format!("{PREFIXES}ASK {{ ex:b a ex:E }}"),
    )
    .await?;
    assert!(
        inferred.contains("true"),
        "the primary's inference: {inferred}"
    );

    // So does a backup of an earlier version the primary restores: what is written is the
    // plain string, and what is inferred is made of it.
    let old = "<http://example.com/a> <http://example.com/p> \"x\"^^<http://www.w3.org/1999/02/22-rdf-syntax-ns#langString> .\n\
         <http://example.com/p> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> <http://example.com/q> .\n";
    let restore = "/api/v1/repositories/nrese/restore";
    let restored = reqwest::Client::new()
        .post(format!("{base}{restore}"))
        .header("content-type", "application/n-quads")
        .body(old)
        .send()
        .await?;
    assert!(restored.status().is_success(), "{}", restored.text().await?);
    let written = "SELECT ?p ?o WHERE { ?s ?p ?o FILTER(ISLITERAL(?o) && DATATYPE(?o) = \
         <http://www.w3.org/2001/XMLSchema#string>) } ORDER BY ?p";
    catch_up(&base, &replica_state).await;
    let want = query_text(primary_app.clone(), written).await?;
    assert_eq!(want.matches("\"x\"").count(), 2, "{want}");
    assert_eq!(query_text(replica_app.clone(), written).await?, want);

    // The replica takes no writes, such a backup neither.
    let response = replica_app
        .clone()
        .oneshot(
            Request::builder()
                .uri(restore)
                .method(Method::POST)
                .header("content-type", "application/n-quads")
                .body(Body::from(old))?,
        )
        .await?;
    assert!(!response.status().is_success(), "{}", response.status());
    assert_eq!(query_text(replica_app.clone(), written).await?, want);
    let response = replica_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dataset/update")
                .method(Method::POST)
                .header("content-type", "application/sparql-update")
                .body(Body::from(format!(
                    "{PREFIXES}INSERT DATA {{ ex:z a ex:Z }}"
                )))?,
        )
        .await?;
    assert!(!response.status().is_success(), "{}", response.status());

    // Its status: caught up; only a primary serves the log.
    let response = replica_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/replication/status")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let status: replication::ReplicationStatus = serde_json::from_str(&body_text(response).await?)?;
    assert_eq!(status.mode, "replica");
    assert_eq!(status.lag_revisions, Some(0));
    assert!(status.records_applied >= 3, "{status:?}");
    let response = replica_app
        .oneshot(
            Request::builder()
                .uri("/api/v1/replication/log?after=0")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // The replica's store survives a restart at the revision it reached.
    let reached = replica_state.store().current_revision();
    drop(replica_state);

    let reopened = StoreService::new(StoreConfig::on_disk(replica_dir.path()))?;
    assert_eq!(reopened.current_revision(), reached);
    Ok(())
}

/// A query's body and its completeness header.
async fn answered(
    app: axum::Router,
    query: &str,
) -> Result<(String, Option<String>), Box<dyn std::error::Error>> {
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query")
                .method(Method::POST)
                .header("content-type", "application/sparql-query")
                .header("accept", "application/sparql-results+json")
                .body(Body::from(query.to_owned()))?,
        )
        .await?;
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let status = header("nrese-completeness");
    Ok((body_text(response).await?, status))
}

/// Under `owl2-dl` a replica gives its primary's answers, `not-certified`: no certificate
/// comes with the records it applies. It builds the bounds from the records, interning no
/// term (its dictionary continues the primary's, which interns the bounds' terms in its
/// commits).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_gives_its_primarys_dl_answers() -> Result<(), Box<dyn std::error::Error>> {
    let dl = || ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
    let primary_dir = tempfile::tempdir()?;
    let primary_state = AppState::new(
        StoreService::new(StoreConfig::on_disk(primary_dir.path()))?,
        dl(),
        PolicyConfig::default(),
        AiSuggestionService::disabled(),
        DeploymentPosture::OpenWorkbench,
    )
    .with_replication(ReplicationConfig {
        mode: ReplicationMode::Primary,
        ..ReplicationConfig::default()
    });
    primary_state.mark_ready();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let primary_app = build_app(primary_state.clone());
    tokio::spawn(async move {
        axum::serve(listener, primary_app).await.expect("primary");
    });
    let owl = "PREFIX owl: <http://www.w3.org/2002/07/owl#> ";
    update(
        &base,
        &format!(
            "{owl}INSERT DATA {{ ex:A rdfs:subClassOf [ owl:unionOf ( ex:B ex:C ) ] . \
             ex:B rdfs:subClassOf ex:D . ex:C rdfs:subClassOf ex:D . ex:x a ex:A }}"
        ),
    )
    .await;

    let replica_dir = tempfile::tempdir()?;
    let config = ReplicationConfig {
        mode: ReplicationMode::Replica,
        primary: Some(base.clone()),
        poll: std::time::Duration::from_millis(20),
        ..ReplicationConfig::default()
    };
    replication::bootstrap(&config, replica_dir.path()).await?;
    let replica_state = AppState::new(
        StoreService::new(StoreConfig {
            replica: true,
            ..StoreConfig::on_disk(replica_dir.path())
        })?,
        dl(),
        PolicyConfig::default(),
        AiSuggestionService::disabled(),
        DeploymentPosture::OpenWorkbench,
    )
    .with_replication(config);
    replica_state.mark_ready();
    assert!(replica_state.store().dl().replica());
    // Commits after the image: an assertion of a union, and new schema (a new U1).
    update(
        &base,
        &format!("{owl}INSERT DATA {{ ex:w a [ owl:unionOf ( ex:B ex:C ) ] }}"),
    )
    .await;
    update(
        &base,
        "INSERT DATA { ex:D rdfs:subClassOf ex:E . ex:y a ex:B }",
    )
    .await;
    catch_up(&base, &replica_state).await;
    let replica_app = build_app(replica_state.clone());
    let primary_app = build_app(primary_state.clone());
    for query in [
        "SELECT ?x WHERE { ?x a ex:E } ORDER BY ?x",
        "SELECT ?x WHERE { ?x a ex:C } ORDER BY ?x",
        "SELECT ?x WHERE { { ?x a ex:D } UNION { ?x a ex:C } } ORDER BY ?x",
    ] {
        let query = format!("{PREFIXES}{query}");
        let want = answered(primary_app.clone(), &query).await?;
        let got = answered(replica_app.clone(), &query).await?;
        assert_eq!(got.0, want.0, "{query}");
        assert!(want.1.is_some(), "a status: {query}");
    }
    let (text, status) = answered(
        replica_app.clone(),
        &format!("{PREFIXES}SELECT ?x WHERE {{ ?x a ex:E }}"),
    )
    .await?;
    assert!(
        status
            .as_deref()
            .is_some_and(|s| s.starts_with("not-certified")),
        "{status:?}"
    );
    for x in ["x", "w", "y"] {
        assert!(text.contains(&format!("example.com/{x}")), "{text}");
    }
    // More commits still apply: the replica interned nothing of its own.
    update(&base, "INSERT DATA { ex:z a ex:B }").await;
    catch_up(&base, &replica_state).await;
    assert_eq!(
        replica_state.store().current_revision(),
        primary_state.store().current_revision()
    );
    // At one revision, one U1: the replica's, built from the records, is the primary's,
    // maintained by its commits.
    let (primary, replica) = (primary_state.store(), replica_state.store());
    assert_eq!(replica.dl_bounds().revision, replica.current_revision());
    assert_eq!(
        replica.dl_upper_facts(false).expect("the replica's U1"),
        primary.dl_upper_facts(false).expect("the primary's U1")
    );
    Ok(())
}

/// A replica's data directory, made by its bootstrap, is durably named:
/// into `sealed/a`, where `sealed` exists but can't be opened (mode
/// 0o311), so its sync, which must name `a`, fails, the bootstrap must refuse. Before the fix it
/// made `a` itself, and the placement then took it for a directory provisioned beforehand. Guard:
/// into `open/a` it takes the image and the store opens with it. Unix only (permissions); as root,
/// where the mode doesn't keep the directory closed, the first row isn't checked.
#[cfg(unix)]
#[tokio::test]
async fn a_bootstrap_names_the_data_directory_it_makes() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    let primary_dir = tempfile::tempdir()?;
    let primary_state = state(
        StoreService::new(StoreConfig::on_disk(primary_dir.path()))?,
        ReplicationConfig {
            mode: ReplicationMode::Primary,
            ..ReplicationConfig::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let primary_app = build_app(primary_state.clone());
    tokio::spawn(async move {
        axum::serve(listener, primary_app).await.expect("primary");
    });
    update(&base, "INSERT DATA { ex:a a ex:C }").await;
    let config = ReplicationConfig {
        mode: ReplicationMode::Replica,
        primary: Some(base.clone()),
        ..ReplicationConfig::default()
    };
    let replicas = tempfile::tempdir()?;
    let mut wrong = Vec::new();

    let sealed = replicas.path().join("sealed");
    std::fs::create_dir(&sealed)?;
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o311))?;
    if std::fs::read_dir(&sealed).is_ok() {
        eprintln!("row sealed: not checked (the directory opens: root?)");
    } else {
        let taken = replication::bootstrap(&config, &sealed.join("a")).await;
        eprintln!(
            "row sealed: {}",
            if taken.is_err() { "ok" } else { "FAILED" }
        );
        if let Ok(taken) = taken {
            wrong.push(format!(
                "bootstrapped under a directory whose sync fails: {taken:?}"
            ));
        }
    }
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755))?;

    let open = replicas.path().join("open").join("a");
    let taken = replication::bootstrap(&config, &open).await;
    let ok = matches!(taken, Ok(Some(revision)) if revision == primary_state.store().current_revision())
        && StoreService::new(StoreConfig::on_disk(&open))?
            .stats()?
            .quad_count
            > 0;
    eprintln!("row open (guard): {}", if ok { "ok" } else { "FAILED" });
    if !ok {
        wrong.push(format!("guard: bootstrap into open/a: {taken:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (`docs/ops/replication.md`): a primary's image is a repository's, whatever it holds: a replica
/// starts from one with the server's own graphs alone, and from one emptied of them, and starts
/// again after that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_starts_from_whatever_its_primary_holds() -> Result<(), Box<dyn std::error::Error>>
{
    let primary_dir = tempfile::tempdir()?;
    let primary_state = state(
        StoreService::new(StoreConfig::on_disk(primary_dir.path()))?,
        ReplicationConfig {
            mode: ReplicationMode::Primary,
            ..ReplicationConfig::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let primary_app = build_app(primary_state.clone());
    tokio::spawn(async move {
        axum::serve(listener, primary_app).await.expect("primary");
    });
    let config = ReplicationConfig {
        mode: ReplicationMode::Replica,
        primary: Some(base.clone()),
        ..ReplicationConfig::default()
    };
    let statement = "DATA { GRAPH <urn:nrese:system:access> { ex:a ex:b ex:c } }";
    for (operation, held) in [("INSERT", 1), ("DELETE", 0)] {
        update(&base, &format!("{operation} {statement}")).await;
        let replica_dir = tempfile::tempdir()?;
        // What a start that was stopped before its image was placed leaves.
        std::fs::write(replica_dir.path().join("store.role"), "role repository\n")?;
        replication::bootstrap(&config, replica_dir.path())
            .await?
            .expect("a directory without a store takes the image");
        for start in 1..=2 {
            let store = StoreService::new(StoreConfig {
                replica: true,
                ..StoreConfig::on_disk(replica_dir.path())
            })
            .map_err(|error| format!("{operation}, start {start}: {error}"))?;
            assert_eq!(
                store.stats()?.quad_count,
                held,
                "{operation}, start {start}"
            );
        }
    }
    Ok(())
}
