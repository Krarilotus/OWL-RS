use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_reasoner::ReasonerService;
use nrese_store::{MutationPipeline, ReasoningRunRecord, StoreMode, StoreService};

use crate::ai::AiSuggestionService;
use crate::error::ApiError;
use crate::http::request_metrics::RequestMetrics;
use crate::policy::PolicyAction;
use crate::policy::PolicyConfig;
use crate::rate_limit::RateLimiter;
use crate::repositories::{Catalog, DEFAULT_REPOSITORY};
use crate::runtime_posture::{DeploymentPosture, RuntimePosture};
use axum::http::HeaderMap;

#[derive(Clone)]
pub struct AppState {
    /// The repository's write path; a reconfiguration replaces it.
    pipeline: crate::repositories::PipelineSlot,
    policy: Arc<PolicyConfig>,
    /// The repository this state serves.
    repository: Arc<str>,
    /// What every repository's state shares, behind one count: each layer and the handler
    /// of every request clone the state.
    shared: Arc<Shared>,
}

/// What [`AppState`] shares with its clones and every repository's state.
#[derive(Clone)]
struct Shared {
    /// The server URL clients reach, including its proxy path prefix, if configured.
    public_url: Option<String>,
    ready: Arc<AtomicBool>,
    ai: Arc<AiSuggestionService>,
    deployment_posture: DeploymentPosture,
    rate_limiter: Arc<RateLimiter>,
    request_metrics: Arc<RequestMetrics>,
    /// Users, workspaces and graph policies ([`crate::access`]), server-wide.
    access: Arc<nrese_store::access::AccessControl>,
    /// Long operations (imports) running or finished ([`nrese_store::jobs`]).
    jobs: Arc<nrese_store::jobs::Jobs>,
    /// This server's part in replication ([`crate::replication`]).
    replication: Arc<crate::replication::ReplicationState>,
    /// Why the default repository can't serve until a restart, if it can't
    /// ([`nrese_store::StoreService::unavailable`]): read on every request
    /// ([`crate::app`]'s `screen`), one atomic load.
    default_unavailable: Arc<std::sync::OnceLock<String>>,
    /// The repositories, the served default one's store among them. Last, so dropped last:
    /// the system store (`access`, and with it the access state) is released before the
    /// served default store, and a caller that waits until its own handle of the served store
    /// is the only one finds the system store's directory free
    /// (`tests/it/state_release_tests.rs`). Named repositories' stores are not covered: the
    /// catalog releases the default repository before them.
    repositories: Arc<Catalog>,
}

/// What a repository that didn't open at start ([`Catalog::unavailable`]) answers to all
/// but operators, who see why in the repository list: not the server's paths.
pub(crate) const UNAVAILABLE: &str = "is unavailable: it didn't open at start, or a change to it failed and its state couldn't be confirmed; operators see why and how to repair it in the repository list";

/// What a repository a failed change left in no known state answers to all but operators
/// (who see the file and the repair in the repository list): a restart repairs it.
pub(crate) const UNAVAILABLE_UNTIL_RESTART: &str = "is unavailable until the server restarts: a change to it failed and its state couldn't be confirmed; operators see why and how to repair it in the repository list";

impl AppState {
    /// [`Self::try_new`]; panics if the access state can't be opened (for tests).
    pub fn new(
        store: StoreService,
        reasoner: ReasonerService,
        policy: PolicyConfig,
        ai: AiSuggestionService,
        deployment_posture: DeploymentPosture,
    ) -> Self {
        Self::try_new(store, reasoner, policy, ai, deployment_posture).expect("access state")
    }

    /// The server's state: the default repository's store, the others found beside it, and
    /// the access state in the system store (`system/` of the data directory, or in memory
    /// with the store), into which a policy file is imported at the first start.
    pub fn try_new(
        store: StoreService,
        reasoner: ReasonerService,
        policy: PolicyConfig,
        ai: AiSuggestionService,
        deployment_posture: DeploymentPosture,
    ) -> anyhow::Result<Self> {
        let access = Arc::new(open_access(store.config(), store.runtime(), &policy)?);
        let repositories =
            Arc::new(Catalog::open(store, reasoner).map_err(|error| anyhow::anyhow!(error))?);
        let default_unavailable = repositories
            .default_repository()
            .pipeline
            .read()
            .store()
            .unavailable_flag();
        let state = Self {
            pipeline: repositories.default_repository().pipeline.clone(),
            policy: Arc::new(policy),
            repository: Arc::from(DEFAULT_REPOSITORY),
            shared: Arc::new(Shared {
                public_url: None,
                default_unavailable,
                ready: Arc::new(AtomicBool::new(false)),
                ai: Arc::new(ai),
                deployment_posture,
                rate_limiter: Arc::new(RateLimiter::default()),
                request_metrics: Arc::default(),
                repositories,
                access,
                jobs: Arc::default(),
                replication: Arc::default(),
            }),
        };
        state.prepare_support_sets();
        Ok(state)
    }

    /// With `inferred = "supported"` in the access state, every repository's support
    /// graph sets computed in the background, so first reads don't wait for them.
    pub fn prepare_support_sets(&self) {
        if self.shared.access.state().settings.inferred != nrese_store::access::Inferred::Supported
        {
            return;
        }
        for (id, _) in self.shared.repositories.list() {
            if let Some(repository) = self.shared.repositories.get(&id) {
                repository.pipeline.read().store().prepare_support_sets();
            }
        }
    }

    /// The identity of a local login the request carries: `Basic` credentials of a user
    /// with a password, or a session token. `None` without either (the authentication
    /// mode decides); 401 for wrong ones, 429 after too many.
    async fn local_identity(
        &self,
        headers: &HeaderMap,
        client: Option<std::net::IpAddr>,
    ) -> Result<Option<crate::auth::Identity>, ApiError> {
        use base64::Engine;
        if !self.policy.local_logins {
            return Ok(None);
        }
        let Some(value) = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
        else {
            return Ok(None);
        };
        let identity = |user: String| crate::auth::Identity {
            user: Some(user),
            local: true,
            ..Default::default()
        };
        if let Some(token) = value
            .strip_prefix("Bearer ")
            .map(str::trim)
            .filter(|token| token.starts_with(nrese_store::access::SESSION_PREFIX))
        {
            return match self.shared.access.session(token) {
                Some(principal) => Ok(principal.user.map(identity)),
                None => Err(ApiError::unauthorized(
                    "the session has ended; log in again",
                )),
            };
        }
        let Some(encoded) = value.strip_prefix("Basic ") else {
            return Ok(None);
        };
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| ApiError::unauthorized("malformed Basic credentials"))?;
        let (user, password) = decoded
            .split_once(':')
            .ok_or_else(|| ApiError::unauthorized("malformed Basic credentials"))?;
        let (user, password) = (user.to_owned(), password.to_owned());
        // The shared state, not the access control alone: a login its client abandoned keeps
        // the access control and the catalog together, so the system store still goes before
        // the served store ([`Shared`]). It can delay the catalog's release until its blocking
        // work ends, as it delays the access control's.
        let shared = Arc::clone(&self.shared);
        let login = move || shared.access.login(&user, &password, client);
        let principal = tokio::task::spawn_blocking(login)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
        match principal {
            Ok(principal) => Ok(principal.user.map(identity)),
            Err(nrese_store::access::AccessError::Throttled(message)) => {
                Err(ApiError::too_many_requests(message))
            }
            Err(nrese_store::access::AccessError::Busy(message)) => Err(ApiError::busy(message)),
            Err(_) => Err(ApiError::unauthorized("wrong user name or password")),
        }
    }

    /// Long operations (imports), server-wide.
    pub fn jobs(&self) -> &Arc<nrese_store::jobs::Jobs> {
        &self.shared.jobs
    }

    /// The access state ([`crate::access`]).
    pub fn access(&self) -> &nrese_store::access::AccessControl {
        &self.shared.access
    }

    /// The id of the repository this state serves.
    pub fn repository_id(&self) -> &str {
        &self.repository
    }

    /// What `identity` may read and write in this state's repository.
    pub fn access_view(&self, identity: &crate::auth::Identity) -> crate::access::AccessView {
        let principal = crate::access::principal(identity);
        // The state admits local logins' writes, and others' unless credentials (admin, none) do.
        use nrese_store::access::Grant::{Login, Write};
        let credentials = identity.admin || self.policy.auth == crate::auth::AuthConfig::None;
        let by_state = identity.local || !credentials;
        let grant = by_state.then_some(if identity.local { Login } else { Write });
        let mut view = (self.shared.access).view_checked(&principal, &self.repository, grant);
        view.origin = Some(principal.display());
        view
    }

    /// `identity` as the access state's changes see it: an administrator also when the
    /// server has no authentication (every endpoint is open then).
    pub fn access_principal(
        &self,
        identity: &crate::auth::Identity,
    ) -> nrese_store::access::Principal {
        let mut principal = crate::access::principal(identity);
        principal.admin |= matches!(self.policy.auth, crate::auth::AuthConfig::None);
        principal
    }

    /// The repositories ([`nrese_store::catalog`]).
    pub fn repositories(&self) -> &Catalog {
        &self.shared.repositories
    }

    /// Arms a one-shot hold after a rebuild chooses its program and before it takes the
    /// writer slot.
    #[cfg(feature = "fault-points")]
    pub fn hold_before_rebuild(&self) -> nrese_store::catalog::RebuildHold {
        self.shared.repositories.hold_before_rebuild()
    }

    /// Why the default repository can't serve until a restart, if it can't.
    pub fn default_unavailable(&self) -> Option<&str> {
        self.shared.default_unavailable.get().map(String::as_str)
    }

    /// Detailed health diagnostics for unavailable repositories and stopped maintenance
    /// workers, and the replication's divergence `diverged` (the caller's reading of it).
    pub fn degraded(&self, diverged: Option<&str>) -> Vec<String> {
        self.default_unavailable()
            .map(|_| DEFAULT_REPOSITORY.to_owned())
            .into_iter()
            .chain(
                self.shared
                    .repositories
                    .unavailable_list()
                    .into_iter()
                    .map(|(id, _, _)| id),
            )
            .map(|id| format!("{id}: unavailable"))
            .chain(
                self.shared
                    .repositories
                    .maintenance_errors()
                    .into_iter()
                    .map(|(id, error)| format!("{id}: {error}")),
            )
            .chain(
                self.shared
                    .access
                    .maintenance_error()
                    .map(|error| format!("system (access): {error}")),
            )
            .chain(diverged.map(|why| format!("replication: {why}")))
            .collect()
    }

    /// This server's state as repository `id` sees it: the default repository's own, or a
    /// copy with that repository's store and RDF4J state. Called on the default's state.
    pub fn for_repository(&self, id: &str) -> Result<Self, ApiError> {
        // The id as the route decoded it (`%6Erese` is the default repository too).
        if id == DEFAULT_REPOSITORY {
            if self.default_unavailable().is_some() {
                return Err(ApiError::unavailable(format!(
                    "repository '{id}' {UNAVAILABLE_UNTIL_RESTART}"
                )));
            }
            return Ok(self.clone());
        }
        let Some(repository) = self.shared.repositories.get(id) else {
            return Err(match self.shared.repositories.unavailable(id) {
                Some(_) => ApiError::unavailable(format!("repository '{id}' {UNAVAILABLE}")),
                None => ApiError::not_found(format!("no repository '{id}'")),
            });
        };
        // A repository with its own query budget answers with it; the rest of the policy
        // is the server's.
        let policy = match repository.settings.read().query_timeout() {
            Some(timeout) => {
                let mut policy = (*self.policy).clone();
                policy.timeouts.query = timeout;
                Arc::new(policy)
            }
            None => Arc::clone(&self.policy),
        };
        Ok(Self {
            pipeline: repository.pipeline,
            repository: Arc::from(id),
            policy,
            ..self.clone()
        })
    }

    /// Request outcomes and latencies, for `/metrics`.
    pub fn request_metrics(&self) -> &RequestMetrics {
        &self.shared.request_metrics
    }

    /// This state with `replication` as its part in replication (set once at start).
    ///
    /// Panics if `replication`'s role (a replica or not) isn't the one its store was opened
    /// with (`StoreConfig::replica`): a replica's store takes no certificate, and interns no
    /// term, from its open on, so a replica's state over a store opened as a primary would
    /// serve that store's certificate, and a primary's over a replica's store none. The
    /// server's start sets the role before the open (`main.rs`).
    pub fn with_replication(mut self, replication: crate::replication::ReplicationConfig) -> Self {
        let replica = replication.mode == crate::replication::ReplicationMode::Replica;
        assert_eq!(replica, self.store().config().replica, "the store's role");
        Arc::make_mut(&mut self.shared).replication =
            Arc::new(crate::replication::ReplicationState::new(replication));
        self
    }

    /// This server's part in replication ([`crate::replication`]).
    pub fn replication(&self) -> &crate::replication::ReplicationState {
        &self.shared.replication
    }

    /// Sets the externally reachable URL once at server startup.
    /// Startup passes ServerConfig's validated URL; in-process callers are trusted.
    pub fn with_public_url(mut self, public_url: Option<String>) -> Self {
        Arc::make_mut(&mut self.shared).public_url = public_url;
        self
    }

    /// The externally reachable server URL, if configured.
    pub fn public_url(&self) -> Option<&str> {
        self.shared.public_url.as_deref()
    }

    pub fn store(&self) -> Arc<StoreService> {
        Arc::clone(self.pipeline.read().store())
    }

    /// The store-owned write path; every mutation goes through it.
    pub fn pipeline(&self) -> Arc<MutationPipeline> {
        Arc::clone(&self.pipeline.read())
    }

    /// The repository's settings: those it was created with, or for the default
    /// repository those changed through the engine API (empty: the server's).
    pub fn repository_settings(&self) -> crate::repository_config::RepositorySettings {
        self.shared
            .repositories
            .settings(self.repository_id())
            .unwrap_or_default()
    }

    /// The repository's settings and the reasoning mode in effect, as the catalogue
    /// published them together ([`crate::repositories::Repository::observe`]): never a
    /// change's new settings beside its old reasoning, or the reverse. `None` once it is
    /// removed (or can't serve).
    pub fn observe_repository(
        &self,
    ) -> Option<(crate::repository_config::RepositorySettings, &'static str)> {
        self.shared
            .repositories
            .observe(self.repository_id())
            .map(|(settings, pipeline)| (settings, pipeline.reasoner().mode_name()))
    }

    /// Changes this state's repository's settings to what `edit` makes of those current
    /// when the change applies ([`crate::repositories::Catalog::patch`]): its title, and
    /// its reasoning, which takes effect at once (the inferences are recomputed). The
    /// default repository's are kept in the data directory (on disk) and are in effect for it
    /// after a restart too; the configured reasoning stays the other repositories'.
    pub fn patch_repository_settings(
        &self,
        publication: nrese_store::RecordPublication,
        edit: impl FnOnce(
            &crate::repository_config::RepositorySettings,
        ) -> Result<
            crate::repository_config::RepositorySettings,
            crate::repositories::CatalogError,
        >,
    ) -> Result<(crate::repository_config::RepositorySettings, &'static str), ApiError> {
        Ok(self
            .shared
            .repositories
            .patch_recording(self.repository_id(), edit, publication)?)
    }

    pub fn mark_ready(&self) {
        self.shared.ready.store(true, Ordering::Release);
    }

    /// Started and serving strictly: not in reasoning quarantine (see
    /// `nrese_store::reasoning_state`), and, on a replica, following its primary
    /// ([`crate::replication::ReplicationStatus::diverged`]).
    pub fn is_ready(&self) -> bool {
        self.is_started() && !self.is_quarantined() && !self.replication().is_diverged()
    }

    /// Startup has finished (the server accepts requests).
    pub fn is_started(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    /// Requests are served once startup has finished, also in quarantine: reads there
    /// serve diagnosis, and writes the repair. Only `/readyz` and health report strict
    /// readiness ([`Self::is_ready`]).
    pub fn ensure_serving(&self) -> Result<(), ApiError> {
        if self.is_started() {
            Ok(())
        } else {
            Err(ApiError::unavailable("server is not ready yet"))
        }
    }

    /// The store is in quarantine ([`nrese_store::StoreService::is_quarantined`]): readable
    /// and repairable, but not ready.
    pub fn is_quarantined(&self) -> bool {
        self.store().is_quarantined()
    }

    pub fn reasoner_profile_name(&self) -> &'static str {
        self.pipeline().reasoner().profile_name()
    }

    pub fn reasoner_mode_name(&self) -> &'static str {
        self.pipeline().reasoner().mode_name()
    }

    pub fn reasoner_read_model_name(&self) -> &'static str {
        self.pipeline().reasoner().read_model_name()
    }

    pub fn reasoner(&self) -> Arc<ReasonerService> {
        Arc::clone(self.pipeline().reasoner())
    }

    pub fn policy(&self) -> Arc<PolicyConfig> {
        Arc::clone(&self.policy)
    }

    pub fn ai(&self) -> Arc<AiSuggestionService> {
        Arc::clone(&self.shared.ai)
    }

    pub fn deployment_posture(&self) -> DeploymentPosture {
        self.shared.deployment_posture
    }

    pub fn runtime_posture(&self) -> RuntimePosture {
        RuntimePosture::from_state(self)
    }

    /// Who the request is ([`crate::auth::Authenticated`]): a local login (`Basic`
    /// credentials of a user with a password, or a session token), else the
    /// authentication mode's credentials. 401 for missing or wrong ones. `client` is the
    /// client's address (`crate::http::authentication::client_address`), which failed
    /// logins are counted by.
    pub async fn authenticate(
        &self,
        headers: &HeaderMap,
        client: Option<std::net::IpAddr>,
    ) -> Result<crate::auth::Authenticated, ApiError> {
        let challenged = |error: ApiError| error.with_challenge(self.policy.challenge(headers));
        match self
            .local_identity(headers, client)
            .await
            .map_err(challenged)?
        {
            Some(identity) => {
                let principal = crate::access::principal(&identity);
                let admin = self.shared.access.state().is_admin(&principal);
                let mut grants = std::collections::BTreeSet::from([crate::auth::AccessGrant::Read]);
                if admin {
                    grants.insert(crate::auth::AccessGrant::Admin);
                }
                Ok(crate::auth::Authenticated {
                    identity,
                    grants,
                    known: true,
                    refusal: "the local login does not grant access to this endpoint",
                })
            }
            None => self
                .policy
                .auth
                .authenticate(headers)
                .await
                .map_err(challenged),
        }
    }

    /// Whether `authenticated` may do `action`: what its credentials grant, or the access
    /// state's rules (a role with a rule may read; one that may write a graph may update);
    /// then the rate limit. Returns who it is.
    pub fn authorize(
        &self,
        action: PolicyAction,
        authenticated: &crate::auth::Authenticated,
    ) -> Result<crate::auth::Identity, ApiError> {
        let state = self.shared.access.state();
        let also = |identity: &crate::auth::Identity| {
            let principal = crate::access::principal(identity);
            match action {
                PolicyAction::QueryRead
                | PolicyAction::GraphRead
                | PolicyAction::ServiceDescriptionRead => state.grants_read(&principal),
                PolicyAction::UpdateWrite | PolicyAction::GraphWrite | PolicyAction::TellWrite => {
                    state.grants_write(&principal)
                }
                PolicyAction::OperatorRead
                | PolicyAction::AdminWrite
                | PolicyAction::MetricsRead => state.is_admin(&principal),
            }
        };
        let identity = authenticated.check(action, &also)?;
        self.shared
            .rate_limiter
            .enforce(action, self.policy.rate_limits)?;
        Ok(identity)
    }

    pub fn last_reasoning_run(&self) -> Option<ReasoningRunRecord> {
        self.pipeline().last_reasoning_run()
    }

    pub fn store_mode(&self) -> StoreMode {
        self.pipeline().store().config().mode
    }

    pub fn store_mode_name(&self) -> &'static str {
        match self.store_mode() {
            StoreMode::InMemory => "in-memory",
            StoreMode::OnDisk => "on-disk",
        }
    }

    pub fn durability_name(&self) -> &'static str {
        match self.store_mode() {
            StoreMode::InMemory => "ephemeral",
            StoreMode::OnDisk => "durable",
        }
    }
}

/// The access state of a server whose default store has `template`'s settings, with the
/// policy file of `policy` imported if the state is new.
fn open_access(
    template: &nrese_store::StoreConfig,
    runtime: &Arc<nrese_store::Runtime>,
    policy: &PolicyConfig,
) -> anyhow::Result<nrese_store::access::AccessControl> {
    use anyhow::Context;
    use nrese_store::access::{AccessControl, Change, Principal};
    let store =
        nrese_store::SystemStore::with_runtime(access_config(template), Arc::clone(runtime))
            .context("the system store (access state)")?;
    let access = AccessControl::open(store, &policy.workspace_base)
        .map_err(|error| anyhow::anyhow!("the access state: {error}"))?;
    if let Some(file) = &policy.access {
        if access.is_new() {
            let server = Principal {
                user: Some("nrese-server".to_owned()),
                admin: true,
                ..Principal::default()
            };
            access
                .apply(
                    &server,
                    Change::Import((**file).clone()),
                    "the access policy file, at the first start",
                )
                .map_err(|error| anyhow::anyhow!("the access policy file: {error}"))?;
        } else if access.state().export() != **file {
            tracing::warn!(
                "the access policy file differs from the access state, which applies; \
                 import the file with POST /api/v1/access/import to apply it"
            );
        }
    }
    Ok(access)
}

/// The system store's settings beside a default store with `template`'s: its memory policy
/// is the default store's (the operator's setting, resolved as it opened), never a default
/// of its own that no setting reaches.
fn access_config(template: &nrese_store::StoreConfig) -> nrese_store::StoreConfig {
    let config = match template.mode {
        StoreMode::OnDisk => nrese_store::StoreConfig::on_disk(template.data_dir.join("system")),
        StoreMode::InMemory => nrese_store::StoreConfig::in_memory(),
    };
    nrese_store::StoreConfig {
        process_memory_bytes: template.process_memory_bytes,
        ..config
    }
}

#[cfg(test)]
mod tests {
    use nrese_store::memory::Unread;
    use nrese_store::{ProcessMemory, StoreConfig};

    /// The states of one server share what the server holds: every request's layers and
    /// handler hold a clone of the state, and the start marked through one is seen through a
    /// clone made before it and through the default repository's state.
    #[test]
    fn a_states_clones_share_the_servers_start() {
        let state = super::AppState::new(
            nrese_store::StoreService::new(StoreConfig::in_memory()).unwrap(),
            nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
            crate::policy::PolicyConfig::default(),
            crate::ai::AiSuggestionService::disabled(),
            super::DeploymentPosture::OpenWorkbench,
        );
        let clone = state.clone();
        let default = state.for_repository(super::DEFAULT_REPOSITORY).unwrap();
        assert!(!clone.is_started() && !default.is_started());
        state.mark_ready();
        assert!(clone.is_started(), "a clone");
        assert!(default.is_started(), "the default repository's state");
    }

    /// DC-07: the system store takes the default store's memory policy.
    /// With the limit switched off (0) it needs no reading, so a server whose memory can't
    /// be read, and whose limits are all 0, opens its system store too.
    #[test]
    fn the_system_store_takes_the_default_stores_memory_policy() {
        for template in [
            StoreConfig::in_memory(),
            StoreConfig::on_disk(std::path::PathBuf::from("unused")),
        ] {
            let template = StoreConfig {
                process_memory_bytes: ProcessMemory::Bytes(0),
                ..template
            };
            let policy = super::access_config(&template).process_memory_bytes;
            assert_eq!(policy, ProcessMemory::Bytes(0), "{:?}", template.mode);
            assert_eq!(
                policy.resolve_with(true, || Err(Unread::Failed)).ok(),
                Some(0),
                "opens where memory isn't read"
            );
        }
    }
}
