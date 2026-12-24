//! What a replica checks in its primary's log answers (`replication.mode = "replica"`): it
//! stops following, says why in its status (`diverged`), and answers not ready at
//! `/readyz` and `/api/v1/health`, where the counts of the primary's latest version differ
//! from its own at that revision, where the primary's latest revision is before its own,
//! where its primary's records don't continue its dictionary. Where the primary's log no
//! longer holds its next revision it says so and isn't ready either, but goes on asking. An
//! answer that contradicts itself, or sends some of the counts, is an error of the round,
//! retried, as any other error of the primary's is. A primary that sends no counts is followed
//! as before. A restarted replica is ready, not yet checked, until its first round.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::response::IntoResponse;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_server::ai::AiSuggestionService;
use nrese_server::policy::PolicyConfig;
use nrese_server::replication::{self, ReplicationConfig, ReplicationMode};
use nrese_server::{AppState, DeploymentPosture};
use nrese_store::{StoreConfig, StoreService};
use tower::util::ServiceExt;

use crate::support::{body_text, build_app};

const PREFIXES: &str = "PREFIX ex: <http://example.com/> ";

const RECORDS: &str = "x-nrese-records";
const LAST: &str = "x-nrese-last-revision";
const LATEST: &str = "x-nrese-latest-revision";
/// What the primary's latest version holds: asserted and inferred statements, dictionary
/// entries.
const COUNTS: [&str; 3] = [
    "x-nrese-latest-quads",
    "x-nrese-latest-inferred",
    "x-nrese-latest-terms",
];

/// How long a test waits for a follower before it fails instead of hanging.
const HANG: Duration = Duration::from_secs(20);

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

/// A primary on a real port, its data directory `dir`: its state and URL.
async fn primary(dir: &std::path::Path) -> (AppState, String) {
    primary_with(StoreConfig::on_disk(dir)).await
}

/// [`primary`], its store configured by `config`.
async fn primary_with(config: StoreConfig) -> (AppState, String) {
    let store = StoreService::new(config).expect("primary");
    let primary = state(
        store,
        ReplicationConfig {
            mode: ReplicationMode::Primary,
            ..ReplicationConfig::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let app = build_app(primary.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("primary");
    });
    (primary, base)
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
        response.text().await.unwrap_or_default()
    );
}

/// How a relay changes a log answer (its headers and its frames), given the revision it was
/// asked after.
type Edit = fn(u64, &mut HeaderMap, &mut Vec<u8>);

/// CRC-32 (IEEE), as a log frame's header carries it over its payload.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn number(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.parse().ok()
}

fn set(headers: &mut HeaderMap, name: &'static str, value: u64) {
    headers.insert(name, HeaderValue::from(value));
}

/// A relay of `primary`'s answers, each log answer changed by `edit`: its URL, and how many
/// log answers it relayed.
async fn relay(primary: String, edit: Edit) -> (String, Arc<AtomicUsize>) {
    relay_after(primary, &[], edit).await
}

/// [`relay`], its first log answers a bare status each (`first`), as a proxy before the primary
/// gives.
async fn relay_after(
    primary: String,
    first: &'static [StatusCode],
    edit: Edit,
) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let relayed = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&relayed);
    let client = reqwest::Client::new();
    tokio::spawn(async move {
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let (client, primary, counted) =
                (client.clone(), primary.clone(), Arc::clone(&counted));
            async move {
                let log = uri.path() == "/api/v1/replication/log";
                if log && let Some(&status) = first.get(counted.load(Ordering::Acquire)) {
                    counted.fetch_add(1, Ordering::AcqRel);
                    return status.into_response();
                }
                let answer = client
                    .get(format!("{primary}{uri}"))
                    .send()
                    .await
                    .expect("the primary");
                let status = StatusCode::from_u16(answer.status().as_u16()).expect("status");
                let mut headers = HeaderMap::new();
                for (name, value) in answer.headers() {
                    let name = HeaderName::from_bytes(name.as_str().as_bytes()).expect("name");
                    let value = HeaderValue::from_bytes(value.as_bytes()).expect("value");
                    headers.insert(name, value);
                }
                headers.remove("content-length");
                let mut body = answer.bytes().await.expect("body").to_vec();
                if log {
                    counted.fetch_add(1, Ordering::AcqRel);
                    let after = uri
                        .query()
                        .and_then(|query| {
                            query
                                .split('&')
                                .find_map(|pair| pair.strip_prefix("after="))
                        })
                        .and_then(|after| after.parse().ok())
                        .expect("after");
                    edit(after, &mut headers, &mut body);
                }
                (status, headers, body).into_response()
            }
        });
        axum::serve(listener, app).await.expect("relay");
    });
    (url, relayed)
}

fn following(primary: &str) -> ReplicationConfig {
    ReplicationConfig {
        mode: ReplicationMode::Replica,
        primary: Some(primary.to_owned()),
        poll: Duration::from_millis(10),
        ..ReplicationConfig::default()
    }
}

/// A replica in `dir` started from `primary`'s image, following `follows` (the primary, or a
/// relay of it).
async fn replica(primary: &str, follows: &str, dir: &std::path::Path) -> AppState {
    replication::bootstrap(&following(primary), dir)
        .await
        .expect("bootstrap")
        .expect("an empty data directory takes the image");
    started(follows, dir)
}

/// A replica's server started over its data directory `dir`, following `follows`.
fn started(follows: &str, dir: &std::path::Path) -> AppState {
    let store = StoreService::new(StoreConfig {
        replica: true,
        ..StoreConfig::on_disk(dir)
    })
    .expect("replica");
    state(store, following(follows))
}

async fn get(state: &AppState, uri: &str) -> (StatusCode, String) {
    let response = build_app(state.clone())
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("answer");
    let status = response.status();
    (status, body_text(response).await.expect("body"))
}

/// The replica's status, as its endpoint answers it.
async fn status(state: &AppState) -> serde_json::Value {
    let (code, text) = get(state, "/api/v1/replication/status").await;
    assert_eq!(code, StatusCode::OK, "{text}");
    serde_json::from_str(&text).expect("status")
}

/// Whether `state` answers ready at `/readyz` and at `/api/v1/health`: each 200, its status
/// `ready`, and (health's) `ready` true.
async fn ready(state: &AppState) -> [bool; 2] {
    let ready = |(code, text): (StatusCode, String)| {
        let json: serde_json::Value = serde_json::from_str(&text).expect("a status document");
        code == StatusCode::OK
            && json["status"] == "ready"
            && json.get("ready").is_none_or(|ready| ready == true)
    };
    [
        ready(get(state, "/readyz").await),
        ready(get(state, "/api/v1/health").await),
    ]
}

/// The value of metric `name` in `state`'s `/metrics`.
async fn metric(state: &AppState, name: &str) -> Option<String> {
    let (_, text) = get(state, "/metrics").await;
    text.lines().find_map(|line| {
        line.strip_prefix(name)?
            .strip_prefix(' ')
            .map(str::to_owned)
    })
}

/// Asserts each part of a replica that stopped following: its status says why and that a
/// round came to its verdict; `/readyz` answers 503, `diverged`; `/api/v1/health` 503,
/// `diverged`, `ready` false and the replication among what's degraded; and its health
/// metric is 0.
async fn assert_stopped(state: &AppState, what: &str) {
    let status = status(state).await;
    assert!(status["diverged"].is_string(), "{what}: {status}");
    assert_eq!(status["checked"], true, "{what}: {status}");
    let (code, text) = get(state, "/readyz").await;
    let readyz: serde_json::Value = serde_json::from_str(&text).expect("readyz");
    assert_eq!(
        code,
        StatusCode::SERVICE_UNAVAILABLE,
        "{what}: /readyz {text}"
    );
    assert_eq!(readyz["status"], "diverged", "{what}: /readyz {text}");
    let (code, text) = get(state, "/api/v1/health").await;
    let health: serde_json::Value = serde_json::from_str(&text).expect("health");
    assert_eq!(
        code,
        StatusCode::SERVICE_UNAVAILABLE,
        "{what}: health {text}"
    );
    assert_eq!(health["status"], "diverged", "{what}: health {text}");
    assert_eq!(health["ready"], false, "{what}: health {text}");
    let degraded = health["degraded"].as_array().into_iter().flatten();
    assert!(
        degraded
            .filter_map(serde_json::Value::as_str)
            .any(|entry| entry.starts_with("replication: ")),
        "{what}: health {text}"
    );
    assert_eq!(
        metric(state, "nrese_replication_healthy").await.as_deref(),
        Some("0"),
        "{what}: the health metric"
    );
}

/// Follows until the status names an error of a round, and asserts it is retried, not a
/// stop: the follower asks again, the status names no divergence, and the replica answers
/// ready.
async fn assert_retried(state: &AppState, relayed: &AtomicUsize, what: &str) {
    let follower = replication::follow(state.clone()).expect("follow");
    let waited = tokio::time::timeout(HANG, async {
        while !status(state).await["last_error"].is_string() || relayed.load(Ordering::Acquire) < 2
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let seen = status(state).await;
    assert!(waited.is_ok(), "{what}: no error retried: {seen}");
    assert!(seen["diverged"].is_null(), "{what}: {seen}");
    assert_eq!(ready(state).await, [true, true], "{what}: ready");
    follower.stop().await;
}

/// Spec: a replica that has applied up to its primary's latest revision, whose own counts
/// differ from those the primary's answer gives for that revision (here its asserted
/// statements, which the answer's records don't contradict), stops following: the round is
/// an error, its status says why, it answers not ready at `/readyz` and `/api/v1/health`,
/// and a later round applies nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_whose_counts_differ_from_its_primarys_at_the_same_revision_stops_following() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (_primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let (follows, _) = relay(base.clone(), |_, headers, _| {
        let quads = number(headers, COUNTS[0]).map_or(1, |quads| quads + 1);
        set(headers, COUNTS[0], quads);
    })
    .await;
    let replica = replica(&base, &follows, dirs[1].path()).await;
    update(&base, "INSERT DATA { ex:c ex:p ex:d }").await;
    let client = reqwest::Client::new();
    let first = replication::pull_once(&client, &follows, &replica).await;
    assert!(first.is_err(), "the counts differ: {first:?}");
    let reached = replica.store().current_revision();
    assert_stopped(&replica, "after the round").await;
    update(&base, "INSERT DATA { ex:e ex:p ex:f }").await;
    let later = replication::pull_once(&client, &follows, &replica).await;
    assert!(later.is_err(), "a later round: {later:?}");
    assert_eq!(
        replica.store().current_revision(),
        reached,
        "nothing more applied"
    );
}

/// Spec: a replica whose primary answers, well formed, that its latest revision is before
/// the replica's own (no records, the last at the revision asked after) stops following:
/// the round is an error, its status says why, and it answers not ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_ahead_of_its_primarys_latest_revision_stops_following() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (_primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let (follows, _) = relay(base.clone(), |after, headers, _| {
        if number(headers, RECORDS) == Some(0) && number(headers, LAST) == Some(after) {
            set(headers, LATEST, after - 1);
        }
    })
    .await;
    let replica = replica(&base, &follows, dirs[1].path()).await;
    let round = replication::pull_once(&reqwest::Client::new(), &follows, &replica).await;
    assert!(round.is_err(), "the primary's latest is before: {round:?}");
    assert_stopped(&replica, "after the round").await;
}

/// Spec: a following replica given a well-formed answer, what it says, whose one record's
/// dictionary entries start past the replica's dictionary's end (its frame sealed again, and
/// the answer's count of dictionary entries moved with it) stops following: its follower
/// asks for no further answer, its status says why, and it answers not ready. (An answer
/// that contradicts itself is a retryable error instead: `replication_rounds_tests`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_whose_primarys_records_do_not_continue_its_dictionary_stops_following() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (_primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let (follows, relayed) = relay(base.clone(), |_, headers, frames| {
        // One frame: `len | crc | payload`, the payload `revision | dictionary_start | …`.
        if number(headers, RECORDS) == Some(1) {
            let start = u64::from_le_bytes(frames[16..24].try_into().expect("start"));
            frames[16..24].copy_from_slice(&(start + 1).to_le_bytes());
            let crc = crc32(&frames[8..]);
            frames[4..8].copy_from_slice(&crc.to_le_bytes());
            if let Some(terms) = number(headers, COUNTS[2]) {
                set(headers, COUNTS[2], terms + 1);
            }
        }
    })
    .await;
    let replica = replica(&base, &follows, dirs[1].path()).await;
    update(&base, "INSERT DATA { ex:c ex:p ex:d }").await;
    let follower = replication::follow(replica.clone()).expect("follow");
    let waited = tokio::time::timeout(HANG, async {
        while !status(&replica).await["diverged"].is_string() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let seen = status(&replica).await;
    assert!(waited.is_ok(), "never stopped: {seen}");
    let asked = relayed.load(Ordering::Acquire);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        relayed.load(Ordering::Acquire),
        asked,
        "asked again: {seen}"
    );
    assert_stopped(&replica, "after the refusal").await;
    follower.stop().await;
}

/// Spec (docs/ops/replication.md, falling behind): a replica whose primary checkpointed
/// without an archive (`store.wal_archive` off) past the replica's next revision, so that its
/// log answers 410, isn't ready: `/readyz` answers 503, `diverged`, and its status says which
/// revision the log no longer holds and to start again from an empty data directory. It goes
/// on asking, and stays so while the log stays gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_whose_primarys_log_no_longer_holds_its_next_revision_isnt_ready() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (_primary, base) = primary_with(StoreConfig {
        checkpoint_after_wal_bytes: 1,
        ..StoreConfig::on_disk(dirs[0].path())
    })
    .await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let replica = replica(&base, &base, dirs[1].path()).await;
    let next = replica.store().current_revision() + 1;
    update(&base, "INSERT DATA { ex:c ex:p ex:d }").await;
    // The checkpoint comes after the commit, on the store's maintenance thread.
    let log = format!("{base}/api/v1/replication/log?after={}", next - 1);
    let client = reqwest::Client::new();
    let waited = tokio::time::timeout(HANG, async {
        while client.get(&log).send().await.expect("the log").status() != StatusCode::GONE {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "setup: the log still holds revision {next}");
    let round = replication::pull_once(&client, &base, &replica).await;
    assert!(round.is_err(), "the log is gone: {round:?}");
    let (code, text) = get(&replica, "/readyz").await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "/readyz {text}");
    assert_stopped(&replica, "after the round").await;
    let seen = status(&replica).await;
    let why = seen["diverged"].as_str().unwrap_or_default();
    assert!(
        why.contains(&format!("no longer holds revision {next}:"))
            && why.contains("from an empty data directory"),
        "{seen}"
    );
    let (follows, asked) = relay(base, |_, _, _| {}).await;
    let replica = started_again(replica, &follows, dirs[1].path());
    let follower = replication::follow(replica.clone()).expect("follow");
    let asked_on = reached(|| async { asked.load(Ordering::Acquire) >= 3 }).await;
    assert!(asked_on, "asked {asked:?} times, not again");
    assert_stopped(&replica, "after three rounds").await;
    follower.stop().await;
}

/// `replica`'s server stopped and started over its data directory `dir`, following `follows`.
fn started_again(replica: AppState, follows: &str, dir: &std::path::Path) -> AppState {
    drop(replica);
    started(follows, dir)
}

/// Whether `met` holds within [`HANG`].
async fn reached<F: Future<Output = bool>>(met: impl Fn() -> F) -> bool {
    let waited = tokio::time::timeout(HANG, async {
        while !met().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    waited.await.is_ok()
}

/// Spec (docs/ops/replication.md, falling behind): a 410 needn't last (a proxy gave it, or the
/// primary moved the segment as it was asked). The replica isn't ready after it, and is again,
/// with no restart, once a round succeeds: a bare 410, then the primary's records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_told_once_that_the_log_is_gone_is_ready_after_the_next_answer() {
    const GONE: &[StatusCode] = &[StatusCode::GONE];
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let (follows, _) = relay_after(base.clone(), GONE, |_, _, _| {}).await;
    let replica = replica(&base, &follows, dirs[1].path()).await;
    update(&base, "INSERT DATA { ex:c ex:p ex:d }").await;
    let client = reqwest::Client::new();
    let gone = replication::pull_once(&client, &follows, &replica).await;
    assert!(gone.is_err(), "the 410: {gone:?}");
    assert_stopped(&replica, "after the 410").await;
    let next = replication::pull_once(&client, &follows, &replica).await;
    assert_eq!(next.map_err(|error| error.to_string()), Ok(1));
    let seen = status(&replica).await;
    assert!(
        seen["diverged"].is_null() && seen["last_error"].is_null(),
        "{seen}"
    );
    assert_eq!(seen["checked"], true, "{seen}");
    assert_eq!(ready(&replica).await, [true, true], "ready: {seen}");
    assert_eq!(
        metric(&replica, "nrese_replication_healthy")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        replica.store().current_revision(),
        primary.store().current_revision()
    );
}

/// Spec: a primary whose latest revision is after the replica's sends at least one record or
/// says that its log is gone. An answer with none is an error of the round: after a 410 it
/// doesn't make the replica ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_with_no_records_from_a_primary_ahead_clears_no_410() {
    const GONE: &[StatusCode] = &[StatusCode::GONE];
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (_primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let (follows, _) = relay_after(base.clone(), GONE, |after, headers, body| {
        set(headers, RECORDS, 0);
        set(headers, LAST, after);
        body.clear();
    })
    .await;
    let replica = replica(&base, &follows, dirs[1].path()).await;
    update(&base, "INSERT DATA { ex:c ex:p ex:d }").await;
    let client = reqwest::Client::new();
    let gone = replication::pull_once(&client, &follows, &replica).await;
    assert!(gone.is_err(), "the 410: {gone:?}");
    let empty = replication::pull_once(&client, &follows, &replica).await;
    assert!(empty.is_err(), "no records, the primary ahead: {empty:?}");
    assert_stopped(&replica, "after the empty answer").await;
}

/// Spec: the follower goes on by itself after a 410, and `last_error` is the last round's: a
/// 500, two 410s, then the primary's records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_goes_on_after_a_410_and_its_last_error_is_the_last_rounds() {
    const FIRST: &[StatusCode] = &[
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::GONE,
        StatusCode::GONE,
    ];
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let (follows, _) = relay_after(base.clone(), FIRST, |_, _, _| {}).await;
    let replica = replica(&base, &follows, dirs[1].path()).await;
    update(&base, "INSERT DATA { ex:c ex:p ex:d }").await;
    let follower = replication::follow(replica.clone()).expect("follow");
    let told = reached(|| async {
        let seen = status(&replica).await;
        seen["diverged"].is_string() && seen["last_error"] == seen["diverged"]
    });
    assert!(told.await, "{}", status(&replica).await);
    let caught_up = reached(|| async {
        replica.store().current_revision() == primary.store().current_revision()
            && ready(&replica).await == [true, true]
    });
    assert!(caught_up.await, "{}", status(&replica).await);
    let seen = status(&replica).await;
    assert!(
        seen["diverged"].is_null() && seen["last_error"].is_null(),
        "{seen}"
    );
    follower.stop().await;
}

/// Spec (docs/ops/replication.md): an error of the primary's other than a log that is gone
/// (here 500) is retried, the replica following on and ready.
/// Guard (passes before the check too).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_retries_a_primary_that_answers_an_error_of_its_own() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (_primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let failing = format!("http://{}", listener.local_addr().expect("address"));
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    tokio::spawn(async move {
        let app = axum::Router::new().fallback(move || {
            counted.fetch_add(1, Ordering::AcqRel);
            async { StatusCode::INTERNAL_SERVER_ERROR }
        });
        axum::serve(listener, app)
            .await
            .expect("the failing primary");
    });
    let replica = replica(&base, &failing, dirs[1].path()).await;
    assert_retried(&replica, &asked, "a 500").await;
}

/// Spec: a primary that sends no counts with its log answers (as v1.5.0 does) is followed as
/// before: the replica reaches the primary's revision, its status names no divergence, and
/// it answers ready.
/// Guard (passes before the check too).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_follows_a_primary_that_sends_no_counts() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let (follows, _) = relay(base.clone(), |_, headers, _| {
        for name in COUNTS {
            headers.remove(name);
        }
    })
    .await;
    let replica = replica(&base, &follows, dirs[1].path()).await;
    update(&base, "INSERT DATA { ex:c ex:p ex:d }").await;
    update(&base, "DELETE DATA { ex:a ex:p ex:b }").await;
    let client = reqwest::Client::new();
    while replication::pull_once(&client, &follows, &replica)
        .await
        .expect("a round")
        > 0
    {}
    assert_eq!(
        replica.store().current_revision(),
        primary.store().current_revision()
    );
    let status = status(&replica).await;
    assert!(status["diverged"].is_null(), "{status}");
    assert_eq!(ready(&replica).await, [true, true], "ready");
}

/// The primary's record with three new dictionary entries for its IRIs, each 25 bytes long
/// (as a triple term's key is).
const THREE_KEYS: &str = "INSERT DATA { <http://example.com/aaaaa> \
     <http://example.com/bbbbb> <http://example.com/ccccc> }";
const KEY_LEN: usize = 25;

/// Where the keys of [`THREE_KEYS`]'s IRIs are in a one-record answer's frame: `len | crc`,
/// then `revision | dictionary_start | key count | (key length | key)…`. An edit that finds
/// none changes nothing (a panic in the relay would read as a failed round).
fn iri_keys(frames: &[u8]) -> Vec<usize> {
    let word = |at: usize| u32::from_le_bytes(frames[at..at + 4].try_into().expect("u32")) as usize;
    let mut at = 28;
    let mut found = Vec::new();
    for _ in 0..word(24) {
        let len = word(at);
        at += 4;
        if len == KEY_LEN && frames[at..].starts_with(b"Ihttp://example.com/") {
            found.push(at);
        }
        at += len;
    }
    found
}

/// Seals a one-record answer's frame again after an edit of its payload.
fn sealed(frames: &mut [u8]) {
    let crc = crc32(&frames[8..]);
    frames[4..8].copy_from_slice(&crc.to_le_bytes());
}

/// Spec: a log answer that contradicts itself or sends some of the counts is an error of
/// the round, retried, the replica following on: no records and a body with a latest revision
/// before the replica's; a malformed dictionary key; a key twice in the answer; a triple
/// term whose subject isn't an earlier IRI or blank node; two of the three counts; a count
/// that isn't a number; a count of dictionary entries that the last record of an answer
/// reaching the primary's latest revision contradicts; a count given twice with different
/// values. Its status names the error and no divergence; it answers ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_retries_an_answer_that_contradicts_itself_or_sends_some_of_the_counts() {
    let rows: [(&str, Edit); 8] = [
        (
            "no records and a body, the latest before",
            |after, headers, body| {
                if number(headers, RECORDS) == Some(0) && number(headers, LAST) == Some(after) {
                    set(headers, LATEST, after - 1);
                    body.extend_from_slice(b"a body");
                }
            },
        ),
        ("a malformed key", |_, headers, frames| {
            if number(headers, RECORDS) == Some(1)
                && let Some(&key) = iri_keys(frames).first()
            {
                frames[key] = 0xff;
                sealed(frames);
            }
        }),
        ("a key twice in the answer", |_, headers, frames| {
            if number(headers, RECORDS) == Some(1)
                && let [first, second, ..] = iri_keys(frames)[..]
            {
                frames.copy_within(first..first + KEY_LEN, second);
                sealed(frames);
            }
        }),
        (
            "a triple term with no IRI for subject",
            |_, headers, frames| {
                if number(headers, RECORDS) == Some(1)
                    && let Some(&key) = iri_keys(frames).first()
                {
                    let mut triple = [0u8; KEY_LEN];
                    triple[0] = b'Q';
                    frames[key..key + KEY_LEN].copy_from_slice(&triple);
                    sealed(frames);
                }
            },
        ),
        ("two of the counts", |_, headers, _| {
            headers.remove(COUNTS[0]);
        }),
        ("a count that isn't a number", |_, headers, _| {
            headers.insert(COUNTS[1], HeaderValue::from_static("many"));
        }),
        (
            "a count of dictionary entries its last record contradicts",
            |_, headers, _| {
                if number(headers, RECORDS) == Some(1)
                    && number(headers, LAST) == number(headers, LATEST)
                    && let Some(terms) = number(headers, COUNTS[2])
                {
                    set(headers, COUNTS[2], terms + 1);
                }
            },
        ),
        ("a count given twice, two values", |_, headers, _| {
            if let Some(quads) = number(headers, COUNTS[0]) {
                headers.append(COUNTS[0], HeaderValue::from(quads + 1));
            }
        }),
    ];
    for (what, edit) in rows {
        let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
        let (_primary, base) = primary(dirs[0].path()).await;
        update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
        let (follows, relayed) = relay(base.clone(), edit).await;
        let replica = replica(&base, &follows, dirs[1].path()).await;
        update(&base, THREE_KEYS).await;
        assert_retried(&replica, &relayed, what).await;
    }
}

/// Spec: a replica that stopped following is started again over its data directory: until
/// its first round its status says no round came to a verdict (`checked` false) and names
/// no divergence, and it answers ready; its first round stops it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_replica_is_ready_unchecked_until_its_first_round_stops_it_again() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let (_primary, base) = primary(dirs[0].path()).await;
    update(&base, "INSERT DATA { ex:a ex:p ex:b }").await;
    let (follows, _) = relay(base.clone(), |after, headers, _| {
        if number(headers, RECORDS) == Some(0) && number(headers, LAST) == Some(after) {
            set(headers, LATEST, after - 1);
        }
    })
    .await;
    let client = reqwest::Client::new();
    let replica = replica(&base, &follows, dirs[1].path()).await;
    let round = replication::pull_once(&client, &follows, &replica).await;
    assert!(round.is_err(), "the primary's latest is before: {round:?}");
    assert_stopped(&replica, "before the restart").await;
    drop(replica);
    let restarted = started(&follows, dirs[1].path());
    let seen = status(&restarted).await;
    assert_eq!(seen["checked"], false, "the restart: {seen}");
    assert!(seen["diverged"].is_null(), "the restart: {seen}");
    assert_eq!(ready(&restarted).await, [true, true], "the restart: ready");
    let round = replication::pull_once(&client, &follows, &restarted).await;
    assert!(round.is_err(), "the first round: {round:?}");
    assert_stopped(&restarted, "after the first round").await;
}
