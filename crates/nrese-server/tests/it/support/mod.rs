use axum::body::Body;
use axum::http::{Method, Request};
use nrese_reasoner::{ReasonerConfig, ReasonerService};
use nrese_server::ai::AiSuggestionService;
use nrese_store::{StoreConfig, StoreService};
use tower::util::ServiceExt;

use nrese_server::policy::PolicyConfig;
use nrese_server::{AppState, DeploymentPosture};

pub use described::{body_is_as_described, build_app};

mod described;
pub mod held_service;

pub fn test_app() -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_settings(PolicyConfig::default(), ReasonerConfig::default())
}

pub fn test_app_with_policy(
    policy: PolicyConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_settings(policy, ReasonerConfig::default())
}

pub fn test_app_with_settings(
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_posture(policy, reasoner_config, DeploymentPosture::OpenWorkbench)
}

pub fn test_app_with_posture(
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
    deployment_posture: DeploymentPosture,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    let store = started(StoreService::new(StoreConfig::default())?, &reasoner_config)?;
    let reasoner = ReasonerService::new(reasoner_config);
    let state = AppState::new(
        store,
        reasoner,
        policy,
        AiSuggestionService::disabled(),
        deployment_posture,
    );
    state.mark_ready();
    Ok(build_app(state))
}

pub fn test_app_with_store_config(
    store_config: StoreConfig,
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    Ok(build_app(test_state_with_store_config(
        store_config,
        policy,
        reasoner_config,
    )?))
}

/// The state [`test_app_with_store_config`] serves, for a test that reaches the
/// repositories behind the app (`build_app(state.clone())`).
pub fn test_state_with_store_config(
    store_config: StoreConfig,
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> Result<AppState, Box<dyn std::error::Error>> {
    let store = started(StoreService::new(store_config)?, &reasoner_config)?;
    Ok(test_state_with_store(store, policy, reasoner_config))
}

/// `store` as the server starts it: the inferred stack materialised for the default
/// repository's reasoning, which its stored settings may choose, else the configured one (its
/// axioms, for an empty store), unless it is current (nrese-server's main).
fn started(
    store: StoreService,
    reasoner_config: &ReasonerConfig,
) -> Result<StoreService, Box<dyn std::error::Error>> {
    let default =
        nrese_server::repositories::Effective::of_default(store.config(), reasoner_config)?;
    let reasoner = default.reasoning.as_ref().unwrap_or(reasoner_config);
    if let Some(program) = reasoner.materialised_program()
        && !store.reasoning_is_current(&program)
    {
        store.rematerialise(&program)?;
    }
    Ok(store)
}

/// An app serving `store` as it is (already loaded or materialised).
pub fn test_app_with_store(
    store: StoreService,
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    Ok(build_app(test_state_with_store(
        store,
        policy,
        reasoner_config,
    )))
}

fn test_state_with_store(
    store: StoreService,
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> AppState {
    let reasoner = ReasonerService::new(reasoner_config);
    let state = AppState::new(
        store,
        reasoner,
        policy,
        AiSuggestionService::disabled(),
        DeploymentPosture::OpenWorkbench,
    );
    state.mark_ready();
    state
}

/// What every directory [`store_dir`] makes is named from, wherever it is: a directory a
/// killed test left behind (its drop skipped) is found by this name.
const STORE_DIR_PREFIX: &str = "nrese-test-store-";

/// The free space the memory root's file system must have for [`store_dir`] to use it. The
/// stores of the tests that use it reach a few hundred KB together at their largest (the
/// stopped follower's two, about 300 KB, the most); this leaves a wide margin above them and
/// keeps them off a memory file system that others have nearly filled.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const MEMORY_ROOM: u64 = 64 << 20;

/// The free files (inodes) the memory root's file system must have for [`store_dir`] to use
/// it: a file system with bytes free but no inode left refuses a store's next file. One such
/// test's stores hold at most about 50 files and directories at once, the tests together
/// under 200; this leaves a wide margin above them.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const MEMORY_FILES: u64 = 4096;

/// The directory in memory a run names for its tests' stores (scripts/lib/memory-root.sh,
/// which the gate's job makes and removes when it ends): a store a killed test leaves there
/// goes with the run's directory. Without it, `/dev/shm` itself.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const MEMORY_ROOT_VAR: &str = "NRESE_TEST_MEMORY_ROOT";

/// A temporary directory for a store whose test checks what the store reads and answers, not
/// what its device keeps across a crash: in memory where the machine has it with
/// [`MEMORY_ROOM`] and [`MEMORY_FILES`] free, under the run's root ([`MEMORY_ROOT_VAR`]) or
/// else `/dev/shm`, otherwise the system's temporary directory; named [`STORE_DIR_PREFIX`]
/// either way. The store runs the same code on either device, its syncs and its directory's
/// lock included; in memory the syncs don't wait for a disk, which was most of such a test's
/// time where it opens and commits to many stores, and more of it while other tests load the
/// same disk. What a store keeps across a crash of its machine is not what these tests
/// promise, and no test that promises it uses this. A directory in memory holds memory until
/// it is removed: its drop removes it, and a run's root goes when the run ends.
pub fn store_dir() -> std::io::Result<tempfile::TempDir> {
    let mut dir = tempfile::Builder::new();
    dir.prefix(STORE_DIR_PREFIX);
    if let Some(memory) = memory_with_room()
        && let Ok(made) = dir.tempdir_in(memory)
    {
        return Ok(made);
    }
    dir.tempdir()
}

/// The run's memory root ([`MEMORY_ROOT_VAR`]), else `/dev/shm`, where its file system has
/// [`MEMORY_ROOM`] and [`MEMORY_FILES`] free (to an unprivileged process: `f_bavail`,
/// `f_favail`).
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn memory_with_room() -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let root = std::env::var_os(MEMORY_ROOT_VAR).map_or_else(
        || std::path::PathBuf::from("/dev/shm"),
        std::path::PathBuf::from,
    );
    let path = std::ffi::CString::new(root.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` points to memory of the size `statvfs`
    // fills; it is read only where `statvfs` reports success, having filled it.
    let stat = unsafe {
        (libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) == 0).then(|| stat.assume_init())
    }?;
    let free = stat.f_bavail.saturating_mul(stat.f_frsize);
    (free >= MEMORY_ROOM && stat.f_favail >= MEMORY_FILES).then_some(root)
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
fn memory_with_room() -> Option<std::path::PathBuf> {
    None
}

pub fn minimal_fixture_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/ontologies/minimal_services.ttl")
}

pub async fn body_text(
    response: axum::response::Response,
) -> Result<String, Box<dyn std::error::Error>> {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    Ok(String::from_utf8(body.to_vec())?)
}

pub async fn dataset_info_text(app: axum::Router) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/info")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;
    body_text(response).await
}

pub async fn query_text(
    app: axum::Router,
    query: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query")
                .method(Method::POST)
                .header("content-type", "application/sparql-query")
                .body(Body::from(query.to_owned()))?,
        )
        .await?;
    body_text(response).await
}
