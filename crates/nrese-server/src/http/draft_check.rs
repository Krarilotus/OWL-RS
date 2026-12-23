//! Draft checks over HTTP: a data-modelling application's backend-agnostic store-check
//! protocol (`store-check/1`, see `docs/ops/http-api.md`, "Draft checks").
//!
//! `GET /api/v1/draft-check/capabilities` declares what this server checks;
//! `POST /api/v1/draft-check` runs one SHACL, query or reasoning check over the inputs in
//! the request, in a throwaway in-memory store ([`nrese_store::run_draft_check`]). No
//! repository is read or written, so the permission asked is the one to query.
//!
//! Every check ends in a reply that echoes the request's identity (request hash, scope,
//! build, semantics, profile, input hashes, limits), so the caller can bind the answer to
//! what it asked. Only a malformed request is an HTTP error; a check that cannot run says
//! so in its terminal status.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use nrese_store::{
    CancellationToken, DRAFT_CHECK_PROFILES, DRAFT_CHECK_PROTOCOL_EARLIER, DRAFT_CHECK_PROTOCOLS,
    DRAFT_CHECK_SEMANTICS, DraftInputs, DraftLimits, DraftOperation, DraftOutcome, DraftStatus,
    input_hash_mismatch, run_draft_check,
};
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::error::ApiError;
use crate::http::blocking::CancelOnDrop;
use crate::http::guard;
use crate::state::AppState;

/// This server's build as draft-check evidence names it: the version, the semantics,
/// and the source revision when the build was given one (`NRESE_BUILD_REVISION`).
pub(crate) fn build_id() -> String {
    let base = format!(
        "nrese-server {} {DRAFT_CHECK_SEMANTICS}",
        env!("CARGO_PKG_VERSION")
    );
    match crate::build_revision() {
        Some(revision) => format!("{base} {revision}"),
        None => base,
    }
}

/// What this server's draft checks offer.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct DraftCapabilities {
    /// The protocol's earlier name, named here until clients read `protocols`.
    protocol: &'static str,
    /// Every name a request may give the protocol by, the preferred (`store-check/1`) first.
    protocols: Vec<&'static str>,
    /// `shacl`, `query`, `reasoning`.
    operations: Vec<&'static str>,
    profiles: Vec<&'static str>,
    /// What the checks mean; a change of meaning gets a new identifier.
    semantics: Vec<&'static str>,
    build_id: String,
    /// The longest time limit a request may ask for, in seconds.
    max_seconds: f64,
}

/// One check: its identity, its limits and its pinned inputs (N-Triples; the query as
/// SPARQL text).
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DraftCheckRequest {
    protocol: String,
    /// `shacl`, `query` or `reasoning`.
    #[schema(value_type = String)]
    operation: DraftOperation,
    request_sha256: String,
    /// The caller's scope, echoed unchanged.
    #[schema(value_type = serde_json::Value)]
    scope: Box<RawValue>,
    build_id: String,
    semantics_id: String,
    profile: String,
    /// SHA-256 of the inputs: `@active_data`, `@active_schema`, `@active_shapes` and
    /// `@query` are verified; others are echoed.
    input_hashes: BTreeMap<String, String>,
    #[schema(value_type = Object)]
    limits: DraftLimits,
    #[schema(value_type = Object)]
    inputs: DraftInputs,
}

/// The check's terminal answer with the request's identity.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct DraftCheckReply {
    #[schema(value_type = String)]
    operation: DraftOperation,
    request_sha256: String,
    #[schema(value_type = serde_json::Value)]
    scope: Box<RawValue>,
    build_id: String,
    semantics_id: String,
    profile: String,
    input_hashes: BTreeMap<String, String>,
    #[schema(value_type = Object)]
    effective_limits: DraftLimits,
    #[serde(flatten)]
    #[schema(value_type = Object)]
    outcome: DraftOutcome,
}

#[utoipa::path(get, path = "/api/v1/draft-check/capabilities", tag = "draft-check",
    responses((status = 200, description = "What the server's draft checks offer", body = DraftCapabilities)))]
/// The operations, profiles and semantics of draft checks, and this build.
pub async fn capabilities(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    Ok(Json(DraftCapabilities {
        protocol: DRAFT_CHECK_PROTOCOL_EARLIER,
        protocols: DRAFT_CHECK_PROTOCOLS.to_vec(),
        operations: vec!["shacl", "query", "reasoning"],
        profiles: DRAFT_CHECK_PROFILES.to_vec(),
        semantics: vec![DRAFT_CHECK_SEMANTICS],
        build_id: build_id(),
        max_seconds: state.policy().timeouts.query.as_secs_f64(),
    })
    .into_response())
}

#[utoipa::path(post, path = "/api/v1/draft-check", tag = "draft-check",
    request_body = DraftCheckRequest,
    responses(
        (status = 200, description = "The check's terminal answer, whatever it is", body = DraftCheckReply),
        (status = 400, description = "Not a draft-check request", body = crate::http::openapi::Problem),
        (status = 413, description = "The request is larger than the upload limit", body = crate::http::openapi::Problem)))]
/// Runs one isolated draft check over the inputs in the request.
pub async fn check(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    let policy = state.policy().clone();
    policy.enforce_rdf_upload_bytes(body.len())?;
    let not_a_request = |error: serde_json::Error| {
        ApiError::bad_request(format!("not a draft-check request: {error}"))
    };
    let mut request: DraftCheckRequest = serde_json::from_slice(&body).map_err(not_a_request)?;
    request.limits.pattern_text = Some(state.store().config().pattern_text_bytes);
    serde_json::Deserializer::from_slice(&body)
        .deserialize_any(ScopeIn)
        .map_err(not_a_request)?;
    if !DRAFT_CHECK_PROTOCOLS.contains(&request.protocol.as_str()) {
        return Err(ApiError::bad_request(format!(
            "unknown protocol '{}', expected one of '{}'",
            request.protocol,
            DRAFT_CHECK_PROTOCOLS.join("', '")
        )));
    }
    let server_max = policy.timeouts.query;
    let outcome = match refusal(&request, server_max) {
        Some(outcome) => outcome,
        None => {
            let seconds = Duration::from_secs_f64(request.limits.max_seconds).min(server_max);
            let memory = policy.limits.max_query_memory_bytes;
            run(&request, seconds, (memory > 0).then_some(memory)).await
        }
    };
    Ok(Json(DraftCheckReply {
        operation: request.operation,
        request_sha256: request.request_sha256,
        scope: request.scope,
        build_id: request.build_id,
        semantics_id: request.semantics_id,
        profile: request.profile,
        input_hashes: request.input_hashes,
        effective_limits: request.limits,
        outcome,
    })
    .into_response())
}

/// Reads a request's `scope` where it stands in the request, keeping nothing, so that
/// serde_json's own checks refuse what they refused when the scope was read into a
/// `serde_json::Value`: a lone surrogate escape, a number beyond a double's range, and
/// nesting past its limit, counted from the request. The scope itself is kept raw, read
/// without these checks. A request given as an array has its scope fourth.
struct ScopeIn;

impl<'de> Visitor<'de> for ScopeIn {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a draft-check request")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        while let Some(field) = fields.next_key::<String>()? {
            if field == "scope" {
                fields.next_value_seed(Walk)?;
            } else {
                fields.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        for _ in 0..3 {
            fields.next_element::<IgnoredAny>()?;
        }
        fields.next_element_seed(Walk)?;
        while fields.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

/// Reads a JSON value through and keeps none of it.
struct Walk;

impl<'de> DeserializeSeed<'de> for Walk {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        while items.next_element_seed(Walk)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        while entries.next_key_seed(Walk)?.is_some() {
            entries.next_value_seed(Walk)?;
        }
        Ok(())
    }
}

/// Why this server can't answer the request as asked, as a terminal outcome.
fn refusal(request: &DraftCheckRequest, server_max: Duration) -> Option<DraftOutcome> {
    let limits = &request.limits;
    if request.build_id != build_id() {
        return Some(DraftOutcome::refused(
            DraftStatus::Failed,
            "the request names another build; read the capabilities again",
        ));
    }
    if request.semantics_id != DRAFT_CHECK_SEMANTICS {
        return Some(DraftOutcome::refused(
            DraftStatus::Unsupported,
            format!("unknown semantics '{}'", request.semantics_id),
        ));
    }
    if !DRAFT_CHECK_PROFILES.contains(&request.profile.as_str()) {
        return Some(DraftOutcome::refused(
            DraftStatus::Unsupported,
            format!("unknown profile '{}'", request.profile),
        ));
    }
    if !limits.max_seconds.is_finite() || limits.max_seconds <= 0.0 {
        return Some(DraftOutcome::refused(
            DraftStatus::Failed,
            "max_seconds must be positive",
        ));
    }
    if limits.max_seconds > server_max.as_secs_f64() {
        // The reply echoes the asked limits as effective, so it can't silently lower them.
        return Some(DraftOutcome::refused(
            DraftStatus::Unsupported,
            format!(
                "max_seconds {} exceeds this server's {}",
                limits.max_seconds,
                server_max.as_secs_f64()
            ),
        ));
    }
    input_hash_mismatch(&request.inputs, &request.input_hashes)
        .map(|problem| DraftOutcome::refused(DraftStatus::Failed, problem))
}

/// The check in a blocking task. Its token is cancelled however this future ends: at the
/// time limit, when the check is done (harmless), or dropped because the client is gone.
async fn run(
    request: &DraftCheckRequest,
    seconds: Duration,
    memory: Option<usize>,
) -> DraftOutcome {
    let cancellation = CancellationToken::new();
    let _cancel = CancelOnDrop::new(cancellation.clone());
    let (operation, inputs, limits) = (request.operation, request.inputs.clone(), request.limits);
    let task = tokio::task::spawn_blocking(move || {
        run_draft_check(operation, &inputs, &limits, &cancellation, memory)
    });
    match tokio::time::timeout(seconds, task).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => {
            DraftOutcome::refused(DraftStatus::Failed, format!("the check stopped: {error}"))
        }
        Err(_) => DraftOutcome::refused(DraftStatus::Timeout, "the check exceeded its time limit"),
    }
}
