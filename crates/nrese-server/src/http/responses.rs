use serde::Serialize;

use crate::error::ApiError;
use crate::runtime_posture::{
    ADMIN_BACKUP_ENDPOINT, ADMIN_RESTORE_ENDPOINT, AI_QUERY_SUGGESTIONS_ENDPOINT,
    AI_STATUS_ENDPOINT, GRAPH_STORE_ENDPOINT, HEALTH_ENDPOINT, QUERY_ENDPOINT, READINESS_ENDPOINT,
    SERVICE_DESCRIPTION_ENDPOINT, TELL_ENDPOINT, UPDATE_ENDPOINT, USER_CONSOLE_PATH,
    VERSION_ENDPOINT,
};
use crate::state::AppState;

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub status: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ReadyResponse {
    /// `ready`, `starting`, or `quarantined` (inconsistent data under the configured
    /// reasoning).
    pub status: &'static str,
    /// `consistent`, `inconsistent`, `undecided` or `unknown` (no current assessment).
    pub consistency: &'static str,
    /// Beside `consistent`, what it rests on: `rules`, the rules in use found no contradiction;
    /// `proven`, a check found that the data can all be true together.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consistency_ground: Option<&'static str>,
    /// Beside `consistent`, an ontology the data import that isn't loaded: the word speaks of the
    /// loaded data alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread_import: Option<String>,
    /// Violations found by the materialisation rules, when reported: 0 where only OWL 2 DL finds
    /// the data inconsistent, `null` there until the rules have checked the version.
    pub violations: Option<usize>,
    /// When inconsistent: by which reasoning. When undecided: why, and the ways out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consistency_reason: Option<String>,
    /// The causes of an undecided OWL 2 QL assessment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undecided: Option<nrese_store::service::UndecidedReport>,
    pub revision: u64,
    pub quad_count: u64,
    pub named_graph_count: usize,
    pub ontology_path: Option<String>,
    pub deployment_posture: &'static str,
    pub store_mode: &'static str,
    pub durability: &'static str,
    pub reasoning_mode: &'static str,
    pub reasoning_profile: &'static str,
    pub reasoning_read_model: &'static str,
    pub reasoning_semantic_tier: &'static str,
    /// Under `owl2-dl`: the data's consistency under OWL 2 DL, as last checked.
    pub dl: Option<DlReady>,
    /// The SHACL commit gate and the shapes it checks against, as the store keeps them
    /// (the repository's info and summary; health checks leave it out).
    pub shacl: ShaclReady,
    /// Unavailable repositories and stopped maintenance workers. The server stays ready
    /// for stores that can serve.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<String>,
    /// Where a merge of index runs since the start found `budgets.compaction_memory` below
    /// its floor: that floor and the setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<String>,
}

/// `compaction` of the status document: where a merge of index runs since the start (in a
/// commit, in the background or asked for) found `budgets.compaction_memory` below its
/// floor, the latest one's floor and the setting.
fn compaction_status(stats: &nrese_store::EngineStats) -> Option<String> {
    let memory = stats.compaction_memory?;
    let floor = match stats.compaction_floor_bytes {
        u64::MAX => "more than can be stated".to_owned(),
        floor => format!("{floor} bytes"),
    };
    (stats.compactions_below_floor > 0).then(|| {
        format!(
            "below the floor (one order needs {floor} by a conservative planning bound; \
             budgets.compaction_memory is {memory} bytes)"
        )
    })
}

/// The SHACL commit gate's state (`shacl.gate`, `shacl.gate_severity`) and the shapes it
/// checks commits against ([`nrese_store::ShaclGateState`]).
#[derive(Debug, Serialize)]
pub struct ShaclReady {
    /// `off`, `report` or `enforce`.
    pub gate: &'static str,
    /// Under `enforce`: the least severity it refuses (`info`, `warning`, `violation`).
    pub severity: Option<&'static str>,
    /// The revision the shapes were compiled at.
    pub revision: u64,
    /// The shapes in the shapes graph, nested ones included; null where they don't compile.
    pub shapes: Option<usize>,
    /// Whether no active shape has a target and there is no `sh:entailment` (an enforcing
    /// gate then checks no data write); null where they don't compile.
    pub vacuous: Option<bool>,
    /// Why the shapes weren't counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_counted: Option<String>,
}

impl From<nrese_store::ShaclGateState> for ShaclReady {
    fn from(state: nrese_store::ShaclGateState) -> Self {
        Self {
            gate: state.gate.name(),
            severity: state.gate.severity().map(nrese_store::GateSeverity::name),
            revision: state.revision,
            shapes: state.shapes,
            vacuous: state.vacuous,
            not_counted: state.not_counted,
        }
    }
}

/// The `owl2-dl` mode's status.
#[derive(Debug, Serialize)]
pub struct DlReady {
    /// `consistent`, `inconsistent` or `unknown` (not checked yet, not decided, or off).
    pub consistency: &'static str,
    /// Why it is `unknown`.
    pub reason: Option<String>,
    /// The engine that decided: `context-core`, `hypertableau`, or `none`.
    pub engine: &'static str,
    /// The publication's revision where the check ran.
    pub revision: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct VersionResponse {
    pub service: &'static str,
    pub version: &'static str,
    /// The source revision the build was given ([`crate::build_revision`]); `null` without one.
    pub build_revision: Option<&'static str>,
    pub rust_edition: &'static str,
    pub deployment_posture: &'static str,
    pub store_mode: &'static str,
    pub durability: &'static str,
    pub durable_storage_available: bool,
    pub reasoning_mode: &'static str,
    pub reasoning_profile: &'static str,
    pub reasoning_read_model: &'static str,
    pub reasoning_semantic_tier: &'static str,
    /// Ruleset, semantics version and configured reasoning fingerprint from the same
    /// program and store settings that determine the primary's marker.
    /// A replica reports the OWL 2 QL identity with consistency assessment off.
    pub reasoning_semantics: Option<String>,
    /// What a query without a dataset reads: `default` (the default graph) or `union`
    /// (the merge of all graphs).
    pub default_graph: &'static str,
    pub graph_store_enabled: bool,
    pub graph_write_enabled: bool,
    pub sparql_update_enabled: bool,
    pub tell_enabled: bool,
    pub federated_service_enabled: bool,
    pub admin_surface_enabled: bool,
    pub operator_surface_enabled: bool,
    pub metrics_enabled: bool,
    pub user_console_path: &'static str,
    /// Whether this binary was built with the user console.
    pub user_console_embedded: bool,
    pub ai_query_suggestions_enabled: bool,
    pub ai_provider: &'static str,
    /// The resource budgets in effect (`[budgets]` in the configuration).
    pub budgets: BudgetsResponse,
}

/// Memory and sizes in bytes (0 = unlimited), times in milliseconds.
#[derive(Debug, Serialize)]
pub struct BudgetsResponse {
    pub query_memory: usize,
    pub total_query_memory: usize,
    pub query_timeout_ms: u64,
    pub update_timeout_ms: u64,
    pub graph_read_timeout_ms: u64,
    pub graph_write_timeout_ms: u64,
    pub query_text: usize,
    pub update_size: usize,
    pub upload_size: usize,
    pub result_cache: usize,
}

#[derive(Debug, Serialize)]
pub struct OperatorCapabilitiesResponse {
    pub operator_ui_path: Option<&'static str>,
    pub user_console_path: &'static str,
    pub reasoning_diagnostics_endpoint: Option<&'static str>,
    pub query_endpoint: &'static str,
    pub update_endpoint: &'static str,
    pub tell_endpoint: &'static str,
    pub ai_status_endpoint: &'static str,
    pub ai_query_suggestions_endpoint: &'static str,
    pub graph_store_endpoint: &'static str,
    pub admin_backup_endpoint: Option<&'static str>,
    pub admin_restore_endpoint: Option<&'static str>,
    pub service_description_endpoint: &'static str,
    pub version_endpoint: &'static str,
    pub health_endpoint: &'static str,
    pub readiness_endpoint: &'static str,
    pub metrics_endpoint: Option<&'static str>,
    pub deployment_posture: &'static str,
    pub store_mode: &'static str,
    pub durability: &'static str,
    pub durable_storage_available: bool,
    pub reasoning_profile: &'static str,
    pub reasoning_read_model: &'static str,
    pub reasoning_semantic_tier: &'static str,
    pub graph_store_enabled: bool,
    pub graph_write_enabled: bool,
    pub sparql_update_enabled: bool,
    pub tell_enabled: bool,
    pub federated_service_enabled: bool,
    pub admin_surface_enabled: bool,
    pub operator_surface_enabled: bool,
    pub metrics_enabled: bool,
    pub ai_query_suggestions_enabled: bool,
    pub ai_provider: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ExtendedHealthResponse {
    pub service: &'static str,
    pub version: &'static str,
    pub status: &'static str,
    pub ready: bool,
    pub revision: u64,
    pub quad_count: u64,
    pub named_graph_count: usize,
    pub deployment_posture: &'static str,
    pub store_mode: &'static str,
    pub durability: &'static str,
    pub reasoning_mode: &'static str,
    pub reasoning_profile: &'static str,
    pub ontology_path: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = RestoreReport)]
pub struct AdminRestoreResponse {
    pub status: &'static str,
    pub revision: u64,
    /// The backup's statements, as many as its `x-nrese-quad-count`.
    pub read: u64,
    /// Of those read, the same as another one.
    pub merged: u64,
    /// All the repository asserts now.
    pub quad_count: u64,
    pub repaired: nrese_store::Repaired,
    pub format: &'static str,
    pub checksum_sha256: String,
    /// The payload's closing checksum comment (`# nrese-sha256`) was there and matched.
    pub checksum_verified: bool,
    /// The repository held statements before.
    pub replaced_existing: bool,
}

/// Public readiness has no dataset diagnostics, even when authentication is off.
pub fn build_readiness_response(state: &AppState) -> StatusResponse {
    let diverged = state.replication().is_diverged();
    StatusResponse {
        status: readiness_status(state, || state.is_quarantined(), diverged),
    }
}

/// `starting`, `quarantined`, `diverged` (a replica out of line with its primary) or
/// `ready`: ready exactly where [`AppState::is_ready`] is.
fn readiness_status(
    state: &AppState,
    quarantined: impl FnOnce() -> bool,
    diverged: bool,
) -> &'static str {
    if !state.is_started() {
        "starting"
    } else if quarantined() {
        "quarantined"
    } else if diverged {
        "diverged"
    } else {
        "ready"
    }
}

/// Every consumer of global figures checks scope here, after authorizing its action.
pub fn build_ready_response(
    state: &AppState,
    identity: &crate::auth::Identity,
) -> Result<ReadyResponse, ApiError> {
    super::guard::whole_read_scope(state.access_view(identity))?;
    let publication = state.store().publication_report();
    let consistency = publication.claim.consistency();
    let posture = state.runtime_posture();
    // One reading of the replication verdict for the status and what's degraded.
    let diverged = state.replication().diverged();
    Ok(ReadyResponse {
        status: readiness_status(state, || publication.quarantined, diverged.is_some()),
        consistency: consistency.as_str(),
        consistency_ground: publication.claim.ground(),
        unread_import: publication.unread_import,
        violations: publication.violations,
        consistency_reason: if publication.rule_policy_held {
            Some("the asserted data violate the user rule policy".to_owned())
        } else {
            match consistency {
                nrese_store::ConsistencyStatus::Undecided { violations, why } => {
                    Some(why.text(violations))
                }
                _ => publication.claim.consistency_reason().map(str::to_owned),
            }
        },
        undecided: publication.undecided,
        revision: publication.revision,
        quad_count: publication.stats.quad_count as u64,
        named_graph_count: publication.stats.named_graph_count,
        ontology_path: state
            .store()
            .preloaded_ontology_path()
            .map(|path| path.display().to_string()),
        deployment_posture: posture.deployment_posture,
        store_mode: state.store_mode_name(),
        durability: state.durability_name(),
        reasoning_mode: state.reasoner_mode_name(),
        reasoning_profile: posture.reasoning_profile,
        reasoning_read_model: posture.reasoning_read_model,
        reasoning_semantic_tier: posture.reasoning_semantic_tier,
        dl: publication
            .dl_mode
            .then(|| match publication.claim.dl_verdict() {
                Some(verdict) => DlReady {
                    consistency: verdict.as_str(),
                    reason: verdict.reason().map(str::to_owned),
                    engine: publication.dl_engine,
                    revision: Some(publication.revision),
                },
                None => DlReady {
                    consistency: "unknown",
                    reason: Some("not checked since the start".to_owned()),
                    engine: "none",
                    revision: None,
                },
            }),
        shacl: publication.shacl.into(),
        degraded: state.degraded(diverged.as_deref()),
        compaction: compaction_status(&state.store().engine_stats()),
    })
}

pub fn build_version_response(state: &AppState) -> VersionResponse {
    let posture = state.runtime_posture();
    let pipeline = state.pipeline();
    let store = pipeline.store().config();
    VersionResponse {
        service: "nrese-server",
        version: env!("CARGO_PKG_VERSION"),
        build_revision: crate::build_revision(),
        rust_edition: "2024",
        deployment_posture: posture.deployment_posture,
        store_mode: state.store_mode_name(),
        durability: state.durability_name(),
        durable_storage_available: durable_storage_available(),
        reasoning_mode: state.reasoner_mode_name(),
        reasoning_profile: posture.reasoning_profile,
        reasoning_read_model: posture.reasoning_read_model,
        reasoning_semantic_tier: posture.reasoning_semantic_tier,
        reasoning_semantics: store.reasoning_semantics(pipeline.reasoner().config()),
        default_graph: if store.union_default_graph {
            "union"
        } else {
            "default"
        },
        graph_store_enabled: posture.graph_store_enabled,
        graph_write_enabled: posture.graph_write_enabled,
        sparql_update_enabled: posture.sparql_update_enabled,
        tell_enabled: posture.tell_enabled,
        federated_service_enabled: posture.federated_service_enabled,
        admin_surface_enabled: posture.admin_surface_enabled,
        operator_surface_enabled: posture.operator_surface_enabled,
        metrics_enabled: posture.metrics_enabled,
        user_console_path: USER_CONSOLE_PATH,
        user_console_embedded: crate::http::console::is_embedded(),
        ai_query_suggestions_enabled: posture.ai_query_suggestions_enabled,
        ai_provider: posture.ai_provider,
        budgets: {
            let (limits, timeouts) = (&state.policy().limits, &state.policy().timeouts);
            let store = state.store();
            let store = store.config();
            BudgetsResponse {
                query_memory: limits.max_query_memory_bytes,
                total_query_memory: store.total_query_memory_bytes,
                query_timeout_ms: timeouts.query.as_millis() as u64,
                update_timeout_ms: timeouts.update.as_millis() as u64,
                graph_read_timeout_ms: timeouts.graph_read.as_millis() as u64,
                graph_write_timeout_ms: timeouts.graph_write.as_millis() as u64,
                query_text: limits.max_query_bytes,
                update_size: limits.max_update_bytes,
                upload_size: limits.max_rdf_upload_bytes,
                result_cache: store.query_cache_bytes,
            }
        },
    }
}

pub fn build_operator_capabilities_response(state: &AppState) -> OperatorCapabilitiesResponse {
    let posture = state.runtime_posture();
    OperatorCapabilitiesResponse {
        operator_ui_path: posture.operator_ui_path(),
        user_console_path: USER_CONSOLE_PATH,
        reasoning_diagnostics_endpoint: posture.reasoning_diagnostics_path(),
        query_endpoint: QUERY_ENDPOINT,
        update_endpoint: UPDATE_ENDPOINT,
        tell_endpoint: TELL_ENDPOINT,
        ai_status_endpoint: AI_STATUS_ENDPOINT,
        ai_query_suggestions_endpoint: AI_QUERY_SUGGESTIONS_ENDPOINT,
        graph_store_endpoint: GRAPH_STORE_ENDPOINT,
        admin_backup_endpoint: posture
            .admin_surface_enabled
            .then_some(ADMIN_BACKUP_ENDPOINT),
        admin_restore_endpoint: posture
            .admin_surface_enabled
            .then_some(ADMIN_RESTORE_ENDPOINT),
        service_description_endpoint: SERVICE_DESCRIPTION_ENDPOINT,
        version_endpoint: VERSION_ENDPOINT,
        health_endpoint: HEALTH_ENDPOINT,
        readiness_endpoint: READINESS_ENDPOINT,
        metrics_endpoint: posture.metrics_path(),
        deployment_posture: posture.deployment_posture,
        store_mode: state.store_mode_name(),
        durability: state.durability_name(),
        durable_storage_available: durable_storage_available(),
        reasoning_profile: posture.reasoning_profile,
        reasoning_read_model: posture.reasoning_read_model,
        reasoning_semantic_tier: posture.reasoning_semantic_tier,
        graph_store_enabled: posture.graph_store_enabled,
        graph_write_enabled: posture.graph_write_enabled,
        sparql_update_enabled: posture.sparql_update_enabled,
        tell_enabled: posture.tell_enabled,
        federated_service_enabled: posture.federated_service_enabled,
        admin_surface_enabled: posture.admin_surface_enabled,
        operator_surface_enabled: posture.operator_surface_enabled,
        metrics_enabled: posture.metrics_enabled,
        ai_query_suggestions_enabled: posture.ai_query_suggestions_enabled,
        ai_provider: posture.ai_provider,
    }
}

pub fn build_extended_health_response(ready: ReadyResponse) -> ExtendedHealthResponse {
    ExtendedHealthResponse {
        service: "nrese-server",
        version: env!("CARGO_PKG_VERSION"),
        status: ready.status,
        // The body's own reading of readiness, not a second one.
        ready: ready.status == "ready",
        revision: ready.revision,
        quad_count: ready.quad_count,
        named_graph_count: ready.named_graph_count,
        deployment_posture: ready.deployment_posture,
        store_mode: ready.store_mode,
        durability: ready.durability,
        reasoning_mode: ready.reasoning_mode,
        reasoning_profile: ready.reasoning_profile,
        ontology_path: ready.ontology_path,
        degraded: ready.degraded,
    }
}

pub fn build_admin_restore_response(
    report: &nrese_store::DatasetRestoreReport,
) -> AdminRestoreResponse {
    AdminRestoreResponse {
        status: "restored",
        revision: report.revision,
        read: report.read,
        merged: report.merged,
        quad_count: report.quad_count,
        repaired: report.repaired.clone(),
        format: "n-quads",
        checksum_sha256: report.checksum_sha256.clone(),
        checksum_verified: report.checksum_verified,
        replaced_existing: report.replaced_existing,
    }
}

/// Engine v2 always includes durable storage (WAL + checkpoints); the field stays in the
/// capabilities API for existing clients.
pub const fn durable_storage_available() -> bool {
    true
}

#[cfg(test)]
mod compaction_status_tests {
    use super::compaction_status;

    /// Spec: http-api.md, `/dataset/info`: `compaction` is there only where a merge since
    /// the start found `budgets.compaction_memory` below its floor, and it names that floor
    /// (or that it can't be stated) and the setting.
    #[test]
    fn the_status_names_a_merge_below_the_floor_and_nothing_else() {
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let mut stats = engine.stats();
        assert_eq!(compaction_status(&stats), None, "unset");
        stats.compaction_memory = Some(1 << 20);
        assert_eq!(compaction_status(&stats), None, "no merge below the floor");
        stats.compactions_below_floor = 2;
        stats.compaction_floor_bytes = 18_000_000;
        assert_eq!(
            compaction_status(&stats).as_deref(),
            Some(
                "below the floor (one order needs 18000000 bytes by a conservative planning \
                 bound; budgets.compaction_memory is 1048576 bytes)"
            )
        );
        stats.compaction_floor_bytes = u64::MAX;
        assert_eq!(
            compaction_status(&stats).as_deref(),
            Some(
                "below the floor (one order needs more than can be stated by a conservative \
                 planning bound; budgets.compaction_memory is 1048576 bytes)"
            )
        );
    }

    /// Spec: http-api.md, `/dataset/info`: after a store's merges found
    /// `budgets.compaction_memory` (1 byte) below their floor, the document the server builds
    /// has `compaction`, and the floor it names is more than a byte: a merge's, never the 0 of
    /// before the first.
    #[test]
    fn the_dataset_info_names_the_floor_of_a_merge_below_it() {
        use crate::ai::AiSuggestionService;
        use crate::policy::PolicyConfig;
        use crate::runtime_posture::DeploymentPosture;
        use crate::state::AppState;
        use nrese_reasoner::{ReasonerConfig, ReasonerService};
        use nrese_store::{
            MutationCommand, MutationTicket, Requester, SparqlUpdateRequest, StoreConfig,
            StoreService,
        };

        let store = StoreService::new(StoreConfig {
            compaction_memory_bytes: 1,
            ..StoreConfig::in_memory()
        })
        .unwrap();
        let state = AppState::new(
            store,
            ReasonerService::new(ReasonerConfig::default()),
            PolicyConfig::default(),
            AiSuggestionService::disabled(),
            DeploymentPosture::OpenWorkbench,
        );
        state.mark_ready();
        // One statement a commit, through the server's pipeline: each adds a run, and small
        // runs merge inline.
        for n in 0..64 {
            let update =
                format!("INSERT DATA {{ <http://example.com/s{n}> <http://example.com/p> {n} }}");
            state
                .pipeline()
                .apply(
                    MutationCommand::Update(SparqlUpdateRequest::new(update)),
                    &Requester::all(),
                    &MutationTicket::new(),
                )
                .unwrap();
        }
        let admin = crate::auth::Identity {
            admin: true,
            ..Default::default()
        };
        let ready = super::build_ready_response(&state, &admin).unwrap();
        let compaction = ready
            .compaction
            .expect("no `compaction` after merges below the floor");
        let floor: u64 = compaction
            .split("one order needs ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|bytes| bytes.parse().ok())
            .unwrap_or_else(|| panic!("no floor in bytes in {compaction:?}"));
        assert!(floor > 1, "{compaction}");
    }
}
