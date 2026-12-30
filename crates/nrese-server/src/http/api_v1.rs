//! The engine API's own routes ([ADR-0007](../../../../docs/adr/0007-one-engine-api.md)):
//! what the standard protocols have no JSON form for. Each is a thin translation of a store
//! operation; the capabilities the protocols cover are mounted under
//! `/api/v1/repositories/{id}` with the `/dataset/…` handlers ([`super::repository`]).

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use nrese_store::dl::explain::HeldBecause;
use nrese_store::jobs::JobFailure;
use nrese_store::reasoning::JustificationMode;
use nrese_store::{LoadProgress, Publication, RecordPublication, WriteEffect};
use serde::Serialize;

use crate::error::{ApiError, PublicationEffect};
use crate::http::guard;
use crate::http::repository::Repository;
use crate::repositories::DEFAULT_REPOSITORY;
use crate::state::AppState;

#[derive(Serialize, utoipa::ToSchema)]
struct RepositoryEntry {
    id: String,
    title: String,
    /// The path of its engine API.
    path: String,
    default: bool,
    /// Set when it didn't open at start (its stored settings or files can't be read): it
    /// answers 503 until repaired or removed. Operators see why, with the file and the
    /// repair; others only that it is unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable: Option<String>,
}

#[utoipa::path(get, path = "/api/v1/repositories", tag = "repositories",
    responses((status = 200, description = "The repositories, the default one first, then the others, those unavailable included", body = Vec<RepositoryEntry>)))]
/// The repositories: the default one first, then the others, with those that didn't open.
pub async fn repositories(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    let operator = state
        .authorize(crate::policy::PolicyAction::OperatorRead, &authenticated)
        .is_ok();
    let entry = |id: String, title: Option<String>, unavailable: Option<String>| RepositoryEntry {
        path: format!("/api/v1/repositories/{id}"),
        title: title.unwrap_or_else(|| format!("NRESE: {id}")),
        default: id == DEFAULT_REPOSITORY,
        id,
        unavailable,
    };
    let catalog = state.repositories();
    let default_unavailable = state.default_unavailable().map(|why| match operator {
        true => why.to_owned(),
        false => crate::state::UNAVAILABLE_UNTIL_RESTART.to_owned(),
    });
    // The title its settings hold, also while it is unavailable (its own read answers 503).
    let mut entries: Vec<RepositoryEntry> = vec![entry(
        DEFAULT_REPOSITORY.to_owned(),
        catalog.title(DEFAULT_REPOSITORY),
        default_unavailable,
    )];
    entries.extend(
        catalog
            .list()
            .into_iter()
            .map(|(id, title)| entry(id, title, None)),
    );
    entries.extend(
        catalog
            .unavailable_list()
            .into_iter()
            .map(|(id, why, title)| {
                let why = match operator {
                    true => why,
                    false => crate::state::UNAVAILABLE.to_owned(),
                };
                entry(id, title, Some(why))
            }),
    );
    Ok(Json(entries).into_response())
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
struct RepositoryView {
    id: String,
    title: String,
    path: String,
    default: bool,
    /// The reasoning mode in effect.
    reasoning: &'static str,
    /// In words, what a repository with rules of its own reasons with: whose mode, and whether
    /// the server's rules apply. Absent without such rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasons_with: Option<String>,
    /// Its settings as created or since changed; none while they are the defaults (the server's).
    #[serde(skip_serializing_if = "Option::is_none")]
    settings: Option<crate::repository_config::RepositorySettings>,
}

#[utoipa::path(get, path = "/api/v1/repositories/{id}", tag = "repositories", params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)")),
    responses((status = 200, description = "The repository", body = RepositoryView),
        (status = 404, description = "No such repository", body = crate::http::openapi::Problem)))]
/// One repository: its title, reasoning and settings; 404 if there is none.
pub async fn repository_get(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    let repository = state.for_repository(&id)?;
    // One observation: its settings and the reasoning in effect from the same change; a
    // repository removed meanwhile is gone.
    let (settings, reasoning) = repository
        .observe_repository()
        .ok_or_else(|| ApiError::not_found(format!("no repository '{id}'")))?;
    let server = state.repositories().server_reasoner().config();
    Ok(Json(repository_view(id, settings, reasoning, server)).into_response())
}

fn repository_view(
    id: String,
    settings: crate::repository_config::RepositorySettings,
    reasoning: &'static str,
    server: &nrese_reasoner::ReasonerConfig,
) -> RepositoryView {
    let reasons_with = reasons_with(&settings, reasoning, server);
    let settings = Some(settings)
        .filter(|settings| *settings != crate::repository_config::RepositorySettings::default());
    RepositoryView {
        path: format!("/api/v1/repositories/{id}"),
        title: settings
            .as_ref()
            .and_then(|settings| settings.title.clone())
            .unwrap_or_else(|| format!("NRESE: {id}")),
        default: id == DEFAULT_REPOSITORY,
        reasoning,
        reasons_with,
        settings,
        id,
    }
}

/// What a repository with rules of its own reasons with, in words: `reasoning` is the mode in
/// effect for its `settings`, `server` the server's configuration. `None` without rules.
fn reasons_with(
    settings: &crate::repository_config::RepositorySettings,
    reasoning: &str,
    server: &nrese_reasoner::ReasonerConfig,
) -> Option<String> {
    let own = format!(
        "this repository's rules '{}'",
        settings.rules.as_ref()?.name
    );
    let mut words = match (reasoning, &settings.reasoning) {
        ("custom", _) => format!("{own} alone"),
        (mode, Some(_)) => format!("this repository's mode {mode} with {own}"),
        (mode, None) => format!("the server's mode {mode} with {own}"),
    };
    if let Some(unused) = &server.rules {
        words.push_str(&format!(
            "; the server's rules '{}' don't apply",
            unused.name()
        ));
    }
    Some(words)
}

#[utoipa::path(put, path = "/api/v1/repositories/{id}", tag = "repositories", params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)")),
    request_body(content = Option<crate::repository_config::RepositorySettings>, description = "Its settings; none for the server's"),
    responses((status = 201, description = "Created: its `id` and `path`", body = serde_json::Value, headers(("Location"))),
        (status = 400, description = "Invalid id or settings", body = crate::http::openapi::Problem), (status = 404, description = "Administration is switched off in this deployment", body = crate::http::openapi::Problem),
        (status = 409, description = "It exists already or is being created or removed; its directory holds something else, or an earlier try's leftover that can't be deleted; or the folder of repositories isn't this server's to change (another server holds its lock, or this one couldn't take it at its start)", body = crate::http::openapi::Problem)))]
/// Creates repository `id`, empty, with the settings in the JSON body (`title`,
/// `reasoning` by mode name, `rules`; an empty body for the server's): 201 with its path,
/// 409 if it exists.
pub async fn repository_put(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    let settings: crate::repository_config::RepositorySettings =
        match body.iter().all(u8::is_ascii_whitespace) {
            true => Default::default(),
            false => serde_json::from_slice(&body)
                .map_err(|error| ApiError::bad_request(format!("repository settings: {error}")))?,
        };
    let repositories = state.clone();
    let created = id.clone();
    tokio::task::spawn_blocking(move || repositories.repositories().create(&created, settings))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))??;
    let path = format!("/api/v1/repositories/{id}");
    Ok((
        StatusCode::CREATED,
        [(axum::http::header::LOCATION, path.clone())],
        Json(serde_json::json!({ "id": id, "path": path })),
    )
        .into_response())
}

#[utoipa::path(delete, path = "/api/v1/repositories/{id}", tag = "repositories", params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)")),
    responses((status = 204, description = "Removed with its data"),
        (status = 400, description = "The default repository stays", body = crate::http::openapi::Problem), (status = 404, description = "No such repository", body = crate::http::openapi::Problem),
        (status = 409, description = "It is being created or removed; or the folder of repositories isn't this server's to change (this one couldn't take its lock at its start, and a lock file is there)", body = crate::http::openapi::Problem)))]
/// Removes repository `id` and its data; the default repository stays.
pub async fn repository_delete(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    tokio::task::spawn_blocking(move || state.repositories().delete(&id))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))??;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, path = "/api/v1/repositories/{id}/namespaces", tag = "namespaces", params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)")),
    responses((status = 200, description = "Prefix to IRI", body = std::collections::BTreeMap<String, String>)))]
/// The repository's namespace prefixes, as a JSON object of prefix to IRI.
pub async fn namespaces_get(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    Ok(Json(state.store().namespaces().all()).into_response())
}

#[utoipa::path(put, path = "/api/v1/repositories/{id}/namespaces/{prefix}", tag = "namespaces",
    params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)"), ("prefix" = String, Path)),
    request_body(content = String, content_type = "text/plain", description = "The namespace IRI"),
    responses((status = 204, description = "Bound"), (status = 400, description = "Not a prefix, or not an IRI", body = crate::http::openapi::Problem)))]
/// Binds the prefix to the IRI in the body (plain text).
pub async fn namespace_put(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path((_, prefix)): Path<(String, String)>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    guard::enforce_update_write(&state, &authenticated).await?;
    let iri = std::str::from_utf8(&body)
        .map_err(|_| ApiError::bad_request("the namespace must be UTF-8"))?;
    state
        .store()
        .namespaces()
        .set(&prefix, iri)
        .map_err(super::rdf4j::store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(delete, path = "/api/v1/repositories/{id}/namespaces/{prefix}", tag = "namespaces",
    params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)"), ("prefix" = String, Path)),
    responses((status = 204, description = "Unbound"), (status = 404, description = "Not bound", body = crate::http::openapi::Problem)))]
/// Removes the prefix; 404 if it isn't bound.
pub async fn namespace_delete(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path((_, prefix)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    guard::enforce_update_write(&state, &authenticated).await?;
    match state
        .store()
        .namespaces()
        .remove(&prefix)
        .map_err(super::rdf4j::store_error)?
    {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::not_found(format!("no namespace '{prefix}'"))),
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct SessionOpened {
    id: String,
    /// Where its operations go.
    path: String,
    /// How long it lives untouched.
    idle_seconds: u64,
}

#[utoipa::path(post, path = "/api/v1/repositories/{id}/sessions", tag = "sessions", params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)")),
    responses((status = 201, description = "Opened", body = SessionOpened)))]
/// Opens a client transaction ([`nrese_store::Sessions`]): writes collected over requests
/// and committed as one.
pub async fn session_begin(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let access = guard::update_access(&state, &authenticated).await?;
    let sessions = state.store();
    let sessions = sessions.sessions();
    let session = sessions
        .begin(access.origin.as_deref())
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let opened = SessionOpened {
        path: format!("/api/v1/repositories/{id}/sessions/{session}"),
        idle_seconds: sessions.idle().as_secs(),
        id: session,
    };
    Ok((StatusCode::CREATED, Json(opened)).into_response())
}

fn no_session(session: &str) -> ApiError {
    ApiError::not_found(format!("no session '{session}'"))
}

/// Adds operations to `access`'s session `session`; 404 if it isn't open.
fn add(
    state: &AppState,
    session: &str,
    access: &nrese_store::access::AccessView,
    ops: Vec<nrese_store::StatementOp>,
) -> Result<StatusCode, ApiError> {
    match state
        .store()
        .sessions()
        .add(session, access.origin.as_deref(), ops)
    {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(no_session(session)),
        Err(refused) => Err(super::sparql::map_query_error(
            &state.policy(),
            refused.into(),
        )),
    }
}

#[utoipa::path(post, path = "/api/v1/repositories/{id}/sessions/{session}/update", tag = "sessions",
    params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)"), ("session" = String, Path, description = "The session's id"),
        ("using-graph-uri" = Option<Vec<String>>, Query, description = crate::http::openapi::AFTER_BODY),
        ("using-named-graph-uri" = Option<Vec<String>>, Query, description = crate::http::openapi::AFTER_BODY)),
    request_body(description = "The update, as for `…/update`",
        content((String = "application/sparql-update"), (String = "text/plain"),
            (crate::http::openapi::UpdateForm = "application/x-www-form-urlencoded"))),
    responses((status = 204, description = "Collected for the commit, which reads it"),
        (status = 400, description = "An empty or repeated update, or one in the URL beside one that is the body", body = crate::http::openapi::Problem),
        (status = 404, description = crate::http::openapi::NO_SESSION, body = crate::http::openapi::Problem), (status = 415, description = "Another `Content-Type`", body = crate::http::openapi::Problem),
        (status = 503, description = "No room in the memory queries and sessions share; the operations collected so far are kept", body = crate::http::openapi::Problem, headers(("Retry-After")))))]
/// A SPARQL update (as the update endpoint takes it), applied at the commit.
pub async fn session_update(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path((_, session)): Path<(String, String)>,
    raw: axum::extract::RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let access = guard::update_access(&state, &authenticated).await?;
    let request = super::rdf4j::update(&state.policy(), &raw, &headers, &body)?;
    add(
        &state,
        &session,
        &access,
        vec![nrese_store::StatementOp::Update(request)],
    )
}

/// RDF data to add (`POST`) or remove (`DELETE`) at the commit: into the graph `graph`
/// if given (an IRI), else into the graphs the data names (described in
/// [`super::openapi`], each method by itself).
pub async fn session_data(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path((_, session)): Path<(String, String)>,
    method: axum::http::Method,
    raw: axum::extract::RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let access = guard::update_access(&state, &authenticated).await?;
    state.policy().enforce_rdf_upload_bytes(body.len())?;
    let pairs = super::rdf4j::pairs(&raw)?;
    let contexts = pairs
        .iter()
        .filter(|(key, _)| key == "graph")
        .map(|(_, iri)| {
            nrese_rdf::NamedNode::new(iri.as_str())
                .map(nrese_rdf::GraphName::from)
                .map_err(|error| ApiError::bad_request(error.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let data = super::rdf4j::payload(&headers, &body)?;
    let op = match method {
        axum::http::Method::DELETE => nrese_store::StatementOp::RemoveData { data, contexts },
        _ => nrese_store::StatementOp::Add { data, contexts },
    };
    add(&state, &session, &access, vec![op])
}

/// A query on the data as the session's operations would leave it (described in
/// [`super::openapi`], each method by itself).
pub async fn session_query(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path((_, session)): Path<(String, String)>,
    raw: axum::extract::RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let access = guard::update_access(&state, &authenticated).await?;
    let ops = state
        .store()
        .sessions()
        .pending(&session, access.origin.as_deref())
        .ok_or_else(|| no_session(&session))?;
    let pending = nrese_store::StatementsRequest {
        session: Some(session.clone()),
        ..nrese_store::StatementsRequest::new(ops)
    };
    let mut operation = if body.is_empty() {
        super::requests::query_from_url(raw.0.as_deref())?
    } else {
        super::requests::query_from_post(
            raw.0.as_deref(),
            headers.get(axum::http::header::CONTENT_TYPE),
            &body,
        )?
    };
    operation.restrict(&access);
    let accept = super::requests::accept_header_value(&headers);
    super::sparql::execute_query_in(state, operation, accept, Some(pending)).await
}

#[utoipa::path(post, path = "/api/v1/repositories/{id}/sessions/{session}/commit", tag = "sessions",
    params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)"), ("session" = String, Path, description = "The session's id")),
    responses((status = 204, description = "Committed as one transaction", headers(("NRESE-SHACL"))),
        (status = 400, description = "An update with a syntax error (as `text/plain` where the server is set so), RDF that can't be read, or a commit a consistency check or the SHACL gate rejects",
            content((crate::http::openapi::Problem = "application/problem+json"), (String = "text/plain"))),
        (status = 404, description = crate::http::openapi::NO_SESSION, body = crate::http::openapi::Problem),
        (status = 408, description = "Timed out (`budgets.update_timeout`); nothing committed", body = crate::http::openapi::Problem),
        (status = 409, description = "The requester's rights changed meanwhile: begin a new session; or the SHACL gate's stored shapes don't compile (`shacl-shapes-unusable`). Nothing committed", body = crate::http::openapi::Problem),
        (status = 413, description = "An update's memory past `budgets.query_memory`", body = crate::http::openapi::Problem)))]
/// Commits the session's operations as one transaction, through the same gates as any
/// write.
pub async fn session_commit(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path((_, session)): Path<(String, String)>,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let access = guard::update_access(&state, &authenticated).await?;
    let request = state
        .store()
        .sessions()
        .take(&session, access.origin.as_deref())
        .ok_or_else(|| no_session(&session))?;
    let headers = super::rdf4j::commit(&state, request.ops, &access).await?;
    Ok((StatusCode::NO_CONTENT, headers))
}

#[utoipa::path(delete, path = "/api/v1/repositories/{id}/sessions/{session}", tag = "sessions",
    params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)"), ("session" = String, Path, description = "The session's id")),
    responses((status = 204, description = "Closed without committing"), (status = 404, description = crate::http::openapi::NO_SESSION, body = crate::http::openapi::Problem)))]
/// Closes the session without committing.
pub async fn session_rollback(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path((_, session)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let access = guard::update_access(&state, &authenticated).await?;
    match state
        .store()
        .sessions()
        .rollback(&session, access.origin.as_deref())
    {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(no_session(&session)),
    }
}

/// What `explain` answers: a derivation, or with `justifications` the sets.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(untagged)]
enum ExplainAnswer {
    Derivation(Explanation),
    Sets(Justified),
}

/// Why a statement holds.
#[derive(Serialize, utoipa::ToSchema)]
struct Explanation {
    /// The statement first; each premise after the steps that use it.
    steps: Vec<ExplanationStep>,
    /// Under `owl2-dl`, for a statement the rules don't derive but OWL 2 DL entails: a
    /// minimal set of the ontology's axioms it follows from (`steps` is then empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    owl2_dl: Option<DlJustified>,
}

/// A justification under OWL 2 DL.
#[derive(Serialize, utoipa::ToSchema)]
struct DlJustified {
    /// The axioms, each in the functional-style syntax with the triples it was read from.
    axioms: Vec<DlAxiom>,
    /// No axiom can be left out (false: a budget ran out first; the set still entails it).
    minimal: bool,
    /// A fresh entailment test confirmed the set.
    verified: bool,
    /// Entailment tests run by the DL engines.
    tests: usize,
}

#[derive(Serialize, utoipa::ToSchema)]
struct DlAxiom {
    axiom: String,
    sources: Vec<DlSource>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct DlSource {
    /// The graph (`null`: the default graph).
    graph: Option<String>,
    triples: Vec<[String; 3]>,
}

impl From<nrese_store::dl::explain::DlExplanation> for DlJustified {
    fn from(e: nrese_store::dl::explain::DlExplanation) -> Self {
        Self {
            axioms: e
                .axioms
                .into_iter()
                .map(|a| DlAxiom {
                    axiom: a.axiom,
                    sources: a
                        .sources
                        .into_iter()
                        .map(|(graph, triples)| DlSource { graph, triples })
                        .collect(),
                })
                .collect(),
            minimal: e.minimal,
            verified: e.verified,
            tests: e.tests,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct ExplanationStep {
    /// The statement's terms.
    #[serde(skip_serializing_if = "String::is_empty")]
    subject: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    predicate: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    object: String,
    /// `asserted` or `inferred`.
    origin: &'static str,
    /// The rule that derives it, for an inferred step. An axiom's rule is `axiom`.
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
    /// The steps (indexes) it is derived from.
    premises: Vec<usize>,
}

impl From<nrese_store::reasoning::InferenceStep> for ExplanationStep {
    fn from(step: nrese_store::reasoning::InferenceStep) -> Self {
        Self {
            subject: step.subject,
            predicate: step.predicate,
            object: step.object,
            origin: step.origin,
            rule: step.rule,
            premises: step.premises,
        }
    }
}

#[utoipa::path(get, path = "/api/v1/repositories/{id}/explain", tag = "reasoning",
    params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)"), ("subj" = String, Query, description = "N-Triples term"),
        ("pred" = String, Query, description = "N-Triples term"), ("obj" = String, Query, description = "N-Triples term"),
        ("justifications" = Option<String>, Query, description = "Instead of one derivation, sets of asserted statements the statement follows from, minimal among the derivations the search collected: `one`, `core` (in every set), `union` (in some set), `top-k` (the `k` smallest), `all` (smallest first)"),
        ("k" = Option<usize>, Query, minimum = 1, description = "For `justifications=top-k`: how many (default 3)")),
    responses((status = 200, description = "`{\"steps\": [...]}`: the statement first, each step with its premises; with `justifications`, `{\"mode\", \"justifications\" | \"statements\", \"complete\", \"verified\"}`, or `{\"mode\", \"complete\", \"owl2_dl\"}` where only OWL 2 DL derives the statement", body = ExplainAnswer, headers(("NRESE-Completeness"))),
        (status = 400, description = "`subj`, `pred` or `obj` missing or not an N-Triples term, an unknown `justifications` mode, or a `k` that isn't a positive number", body = crate::http::openapi::Problem),
        (status = 403, description = "Statement explanations require a grant to read every graph (problem type `https://nrese.dev/problems/explanation-needs-every-graph`)", body = crate::http::openapi::Problem),
        (status = 404, description = "The statement doesn't hold, or reasoning is off; under `owl2-dl`, a statement the rules don't derive is explained by `owl2_dl` (a minimal set of axioms) if OWL 2 DL entails it", body = crate::http::openapi::Problem),
        (status = 422, description = "The statement holds and the search found no derivation within its limits (4,096 inferred statements examined, up to 16 ordinary derivations kept of each, plus any axiom candidate; with `justifications`, 4,096 distinct statements, the asserted ones too, and up to 256) nor, under `owl2-dl`, an OWL 2 DL justification; or whether it holds isn't known: under `owl2-rl`, `owl2-ql` and `owl2-dl` where the data import an ontology that isn't loaded, which may give it, and under `owl2-dl` beside user rules, or where OWL 2 DL doesn't decide it (problem type `https://nrese.dev/problems/incomplete-answer`)", body = crate::http::openapi::Problem, headers(("NRESE-Completeness")))))]
/// Why the statement `subj pred obj` (N-Triples terms, as RDF4J's parameters) holds: a
/// derivation from asserted statements, the statement first. 404 if it doesn't hold or
/// reasoning is off; 403 for users whose grant covers only some graphs.
pub async fn explain(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    raw: axum::extract::RawQuery,
) -> Result<Response, ApiError> {
    let access = guard::query_access(&state, &authenticated).await?;
    if !access.reads_everything() {
        return Err(ApiError::ExplanationNeedsEveryGraph);
    }
    let pairs = super::rdf4j::pairs(&raw)?;
    let get = |name: &str| -> Result<nrese_rdf::Term, ApiError> {
        let text = pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .ok_or_else(|| ApiError::bad_request(format!("explain needs {name}")))?;
        super::rdf4j::term(text)
    };
    let (subject, predicate, object) = (get("subj")?, get("pred")?, get("obj")?);
    let Some(program) = state.pipeline().reasoner().config().materialised_program() else {
        return Err(ApiError::not_found("reasoning is off: nothing is inferred"));
    };
    let store = state.store();
    let scope = nrese_store::ReadScope::of(access.read.clone());
    let param = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let justify = match param("justifications").as_deref() {
        None => None,
        Some("one") => Some(JustificationMode::One),
        Some("core") => Some(JustificationMode::Core),
        Some("union") => Some(JustificationMode::Union),
        Some("all") => Some(JustificationMode::All),
        Some("top-k") => Some(JustificationMode::Top(match param("k") {
            Some(k) => k
                .parse::<usize>()
                .ok()
                .filter(|k| *k > 0)
                .ok_or_else(|| ApiError::bad_request("k must be a positive number"))?,
            None => 3,
        })),
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "justifications is one, core, union, top-k or all, not {other}"
            )));
        }
    };
    let found = tokio::task::spawn_blocking(move || {
        let statement = [subject.as_ref(), predicate.as_ref(), object.as_ref()];
        store.explain_held(program, &scope, statement, justify)
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
    .map_err(|error| super::sparql::map_query_error(&state.policy(), error))?
    .ok_or_else(|| ApiError::not_found("the statement doesn't hold"))?;
    let claim = match &found {
        HeldBecause::Rules(_) => None,
        HeldBecause::Justified(sets) => Some(super::sparql::claim_header(&sets.claim)),
        HeldBecause::Dl(explanation) => Some(super::sparql::claim_header(&explanation.claim)),
    };
    let answer = match (found, justify) {
        (HeldBecause::Rules(steps), _) => ExplainAnswer::Derivation(Explanation {
            steps: steps.into_iter().map(ExplanationStep::from).collect(),
            owl2_dl: None,
        }),
        (HeldBecause::Justified(sets), _) => ExplainAnswer::Sets(Justified::from(*sets)),
        (HeldBecause::Dl(explanation), None) => ExplainAnswer::Derivation(Explanation {
            steps: Vec::new(),
            owl2_dl: Some(DlJustified::from(*explanation)),
        }),
        (HeldBecause::Dl(explanation), Some(mode)) => ExplainAnswer::Sets(Justified {
            mode: mode_name(mode),
            justifications: None,
            statements: None,
            complete: explanation.claim.complete,
            verified: None,
            owl2_dl: Some(DlJustified::from(*explanation)),
        }),
    };
    let mut response = Json(answer).into_response();
    if let Some(claim) = claim {
        response
            .headers_mut()
            .insert(super::sparql::COMPLETENESS, claim);
    }
    Ok(response)
}

/// The justifications of a statement (`explain?justifications=...`).
#[derive(Serialize, utoipa::ToSchema)]
struct Justified {
    /// `one`, `core`, `union`, `top-k` or `all`.
    mode: &'static str,
    /// `one`, `top-k`, `all`: the sets, smallest first. The statement follows from each; where
    /// `complete` is false, one may hold a statement too many.
    #[serde(skip_serializing_if = "Option::is_none")]
    justifications: Option<Vec<Vec<JustifiedStatement>>>,
    /// `core`: the statements in every set; `union`: those in some set. Where `complete` is
    /// false, either may name a statement too many, and `union` may lack some.
    #[serde(skip_serializing_if = "Option::is_none")]
    statements: Option<Vec<JustifiedStatement>>,
    /// Whether the answer is exact (no budget or limit cut it short; under `owl2-dl`, for
    /// any mode but `one`, only where the rules alone decide the ontology).
    complete: bool,
    /// `one`, `top-k`, `all`: whether a proof from each set was checked against the rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    verified: Option<bool>,
    /// Under `owl2-dl`, for a statement the rules don't derive but OWL 2 DL entails: one
    /// justification, in place of `justifications` or `statements`.
    #[serde(skip_serializing_if = "Option::is_none")]
    owl2_dl: Option<DlJustified>,
}

/// The mode as `justifications` names it.
fn mode_name(mode: JustificationMode) -> &'static str {
    match mode {
        JustificationMode::One => "one",
        JustificationMode::Core => "core",
        JustificationMode::Union => "union",
        JustificationMode::Top(_) => "top-k",
        JustificationMode::All => "all",
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct JustifiedStatement {
    /// The statement's terms.
    #[serde(skip_serializing_if = "String::is_empty")]
    subject: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    predicate: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    object: String,
    /// `asserted` or `inferred`.
    origin: &'static str,
}

impl From<nrese_store::service::StatementJustification> for Justified {
    fn from(answer: nrese_store::service::StatementJustification) -> Self {
        let convert =
            |set: Vec<nrese_store::reasoning::JustifiedStatement>| -> Vec<JustifiedStatement> {
                set.into_iter()
                    .map(|s| JustifiedStatement {
                        subject: s.subject,
                        predicate: s.predicate,
                        object: s.object,
                        origin: s.origin,
                    })
                    .collect()
            };
        let single = matches!(
            answer.mode,
            JustificationMode::Core | JustificationMode::Union
        );
        let mut sets: Vec<Vec<JustifiedStatement>> = answer.sets.into_iter().map(convert).collect();
        Self {
            mode: mode_name(answer.mode),
            statements: single.then(|| sets.pop().unwrap_or_default()),
            justifications: (!single).then_some(sets),
            complete: answer.claim.complete,
            verified: answer.verified,
            owl2_dl: None,
        }
    }
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
struct ReasoningConsistency {
    /// The consistency verdict of the published assertions.
    verdict: &'static str,
    /// Causes recorded by the assessment.
    causes: Vec<&'static str>,
    /// Beside `consistent`, what it rests on: `rules` or `proven`, as in the repository's info.
    #[serde(skip_serializing_if = "Option::is_none")]
    ground: Option<&'static str>,
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
struct ReasoningRun {
    ruleset: String,
    revision: u64,
    asserted: u64,
    inferred: u64,
    consistency: ReasoningConsistency,
    /// Violations found by the materialisation rules. A count of zero means the rules found none.
    violations: usize,
    /// Their list stopped at its memory budget: `violations` is a lower bound.
    violations_at_least: bool,
    elapsed_ms: u128,
}

impl From<&nrese_store::MaterialisationReport> for ReasoningRun {
    fn from(report: &nrese_store::MaterialisationReport) -> Self {
        Self {
            ruleset: report.ruleset.clone(),
            revision: report.revision,
            asserted: report.asserted,
            inferred: report.inferred,
            consistency: ReasoningConsistency {
                verdict: report.consistency.verdict,
                causes: report.consistency.causes.clone(),
                ground: report.consistency.ground,
            },
            violations: report.violations,
            violations_at_least: report.violations_at_least,
            elapsed_ms: report.elapsed.as_millis(),
        }
    }
}

#[utoipa::path(post, path = "/api/v1/repositories/{id}/reasoning/rematerialise", tag = "reasoning", params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)")),
    responses((status = 200, description = "The run", body = ReasoningRun, headers(("NRESE-SHACL"))), (status = 404, description = "Reasoning is off, or no such repository", body = crate::http::openapi::Problem)))]
/// Recomputes the repository's inferences from its asserted statements under its
/// ruleset (after a change of ontology files or rules outside the store, or to leave
/// quarantine after a repair). 404 without reasoning.
pub async fn rematerialise(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    Ok(admin_publication(state, move |state, publication| {
        match state
            .repositories()
            .rebuild_registered(state.repository_id(), Some(publication))
        {
            Ok(Some(report)) => Ok(Json(ReasoningRun::from(&report))),
            Ok(None) => Err(ApiError::not_found(
                "reasoning is off: nothing to materialise",
            )),
            Err(error) => Err(error.into()),
        }
    })
    .await)
}

#[derive(Serialize, utoipa::ToSchema)]
struct ImportReport {
    revision: u64,
    #[schema(value_type = ImportEffect)]
    load_effect: WriteEffect,
    /// Statements parsed, duplicates included.
    parsed: u64,
    inserted: u64,
    deleted: u64,
    /// Of those parsed, the same as another one, in the files or held before.
    merged: u64,
    /// All the repository asserts after the load, what it held before included.
    quad_count: u64,
    repaired: nrese_store::Repaired,
    /// Statements lost to syntax errors, with all that an element or statement skipped for one
    /// held; they are in the repository's quarantine.
    quarantined: u64,
    /// Whether there may be more: a count is exact only where it is certain, which it never is for
    /// JSON-LD, where a skipped element counts as one.
    quarantined_at_least: bool,
    /// The quarantine's records that hold them.
    quarantined_records: u64,
    /// `quarantined`, by its older name.
    skipped: u64,
    /// The load's id in the quarantine, if it quarantined any.
    #[serde(skip_serializing_if = "Option::is_none")]
    load: Option<String>,
    /// The first quarantined statements in the files' order: where, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    examples: Vec<QuarantineExample>,
    elapsed_ms: u128,
    /// Why the stored shapes don't compile, as they are when the report is written and whichever
    /// write stored them: while the SHACL gate is on, data writes are refused until the shapes
    /// graph is repaired or cleared.
    #[serde(skip_serializing_if = "Option::is_none")]
    shapes_problem: Option<String>,
    /// The inferences recomputed after the load, where the repository reasons.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningRun>,
}

// The load and settle only use this subset of the publication receipt's wire format.
#[derive(utoipa::ToSchema)]
#[expect(dead_code)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ImportEffect {
    NothingPublished,
    Published {
        revision: u64,
        receipt: ImportReceipt,
    },
}

#[derive(utoipa::ToSchema)]
#[expect(dead_code)]
#[serde(tag = "kind", content = "cause", rename_all = "snake_case")]
enum ImportReceipt {
    Off,
    Marked(ImportCause),
}

#[derive(utoipa::ToSchema)]
#[expect(dead_code)]
#[serde(rename_all = "kebab-case")]
enum ImportCause {
    Import,
    Rebuild,
}

/// A quarantined statement as a load reports it.
#[derive(Serialize, utoipa::ToSchema)]
struct QuarantineExample {
    id: String,
    file: String,
    /// From 1; 0 where the place isn't known, and `reason` then says what is.
    line: u64,
    column: u64,
    reason: String,
}

/// What a load does with statements it can't read: `invalid=quarantine|strict`, or the
/// older `strict=true` and `skip_errors=true`; `None`: the repository's setting.
fn invalid_statements(
    pairs: &[(String, String)],
) -> Result<Option<nrese_store::InvalidStatements>, ApiError> {
    let flag = |name: &str| {
        pairs
            .iter()
            .any(|(key, value)| key == name && value.eq_ignore_ascii_case("true"))
    };
    if let Some((_, name)) = pairs.iter().find(|(key, _)| key == "invalid") {
        return nrese_store::InvalidStatements::from_name(name)
            .map(Some)
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "invalid must be quarantine or strict, not '{name}'"
                ))
            });
    }
    Ok(match (flag("strict"), flag("skip_errors")) {
        (true, _) => Some(nrese_store::InvalidStatements::Strict),
        (false, true) => Some(nrese_store::InvalidStatements::Quarantine),
        (false, false) => None,
    })
}

#[utoipa::path(post, path = "/api/v1/repositories/{id}/import", tag = "data",
    params(("id" = String, Path, description = "The repository's id (`nrese` is the default one)"), ("graph" = Option<String>, Query, description = "The graph for triple formats"),
        ("replace" = Option<bool>, Query, description = "Replace the repository's statements"),
        ("invalid" = Option<String>, Query, description = "Statements with syntax errors: `quarantine` (the rest loads) or `strict` (the load stops); the repository's setting without"),
        ("strict" = Option<bool>, Query, description = "The older form of `invalid=strict`"),
        ("skip_errors" = Option<bool>, Query, description = "The older form of `invalid=quarantine`"),
        ("async" = Option<bool>, Query, description = "Load as a job: 202 at once")),
    request_body(content = crate::http::openapi::RdfDocument, description = "The document to load"),
    responses((status = 200, description = "Loaded, inferences recomputed", body = ImportReport, headers(("NRESE-SHACL"))),
        (status = 202, description = "With `async=true`: started", body = JobStarted, headers(("Location"))),
        (status = 400, description = "Data that can't be read, a parameter value it doesn't take, or a SHACL gate that refuses unchecked loads", body = crate::http::openapi::Problem),
        (status = 415, description = crate::http::openapi::NOT_RDF, body = crate::http::openapi::Problem),
        (status = 500, description = "The server's fault: `detail` says what to do, `load_effect` what the load published", body = crate::http::openapi::Problem)))]
/// Bulk-loads the RDF document in the body (its format from `Content-Type`): into the
/// graph `graph` for triple formats (the default graph without), replacing the
/// repository's statements with `replace=true`. Statements with syntax errors go into the
/// repository's quarantine, or stop the load with `invalid=strict` (the repository's
/// `store.invalid_statements` without). Then the inferences are recomputed. For large loads: the
/// loader's parallel path, not one commit's; administrators only, since a bulk load
/// replaces whole indexes and passes no commit gate.
pub async fn import(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    raw: axum::extract::RawQuery,
    headers: HeaderMap,
    request: Request,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    state.ensure_serving()?;
    state
        .store()
        .check_bulk_load()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let body = match Bytes::from_request(request, &()).await {
        Ok(body) => body,
        Err(error) => return Ok(error.into_response()),
    };
    state.policy().enforce_rdf_upload_bytes(body.len())?;
    let pairs = super::rdf4j::pairs(&raw)?;
    let flag = |name: &str| {
        pairs
            .iter()
            .any(|(key, value)| key == name && value.eq_ignore_ascii_case("true"))
    };
    let graph = match pairs.iter().find(|(key, _)| key == "graph") {
        Some((_, iri)) => {
            nrese_rdf::NamedNode::new(iri.as_str())
                .map_err(|error| ApiError::bad_request(error.to_string()))?;
            nrese_store::GraphTarget::NamedGraph(iri.clone())
        }
        None => nrese_store::GraphTarget::DefaultGraph,
    };
    let format = super::rdf_payload::parse_graph_content_format(super::media::header_value_str(
        headers.get(axum::http::header::CONTENT_TYPE),
    ))?;
    let extension = match format {
        nrese_store::GraphResultFormat::NTriples => "nt",
        nrese_store::GraphResultFormat::Turtle => "ttl",
        nrese_store::GraphResultFormat::RdfXml => "rdf",
        nrese_store::GraphResultFormat::NQuads => "nq",
        nrese_store::GraphResultFormat::TriG => "trig",
        nrese_store::GraphResultFormat::JsonLd => "jsonld",
        nrese_store::GraphResultFormat::BinaryRdf => "brf",
    };
    let invalid = invalid_statements(&pairs)?;
    // Carry the temporary path with the load so unwinding or dropping the task removes it.
    let file = tokio::task::spawn_blocking(move || {
        let mut file = tempfile::Builder::new()
            .prefix("nrese-import-")
            .suffix(&format!(".{extension}"))
            .tempfile()?;
        std::io::Write::write_all(file.as_file_mut(), &body)?;
        Ok::<_, std::io::Error>(file.into_temp_path())
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
    .map_err(|error| ApiError::internal(error.to_string()))?;
    let request = nrese_store::BulkLoadRequest {
        files: vec![file.to_path_buf()],
        replace: flag("replace"),
        graph,
        invalid,
    };
    if flag("async") {
        let job = start_import(
            &state,
            request,
            "an uploaded document".to_owned(),
            Some(file),
        );
        return Ok(job.into_response());
    }
    let progress = std::sync::Arc::new(LoadProgress::default());
    let worker = progress.clone();
    let importing = state.clone();
    let outcome = super::effect::untracked(state.repository_id(), move || {
        Ok(
            import_worker(&importing, &request, &worker, Some(file), || {})
                .map_err(std::sync::Arc::new),
        )
    })
    .await;
    let load = progress.load_effect();
    let headers =
        super::mutation::publication_headers(state.store().config().shacl_gate, true, load);
    let response = match outcome {
        Ok(Ok((loaded, reasoning))) => {
            let store = state.store();
            Json(import_report(&store, &loaded, reasoning.as_ref(), load)).into_response()
        }
        Ok(Err(issue)) => {
            let error = match issue.as_ref() {
                ImportIssue::Load(nrese_store::StoreError::LoadQuarantineNotRecorded(error)) => {
                    ApiError::internal(error.unpublished_message("send"))
                }
                ImportIssue::Load(error) if error.is_term_too_deep() => {
                    ApiError::bad_request(format!("{error} (rdf.max_triple_term_depth)"))
                }
                ImportIssue::Load(error) if error.is_request_error() => {
                    ApiError::bad_request(error.to_string())
                }
                ImportIssue::Load(error) => {
                    let repository = state.repository_id();
                    match after_load(&progress, "send", None) {
                        Some(told) => {
                            // The answer leaves the cause out: only the log names it.
                            tracing::error!(%repository, %error, "an import stopped after its load");
                            ApiError::internal(told)
                        }
                        None if error.is_unsettled() => {
                            crate::access::unsettled(Some(repository), &error.to_string())
                        }
                        // Nothing of it is in: why, as a job says it.
                        None => ApiError::internal(error.to_string()),
                    }
                }
                ImportIssue::Both(failed, reasoning) => ApiError::internal(
                    both_failed(failed, reasoning, "send") + &progress.repaired_note(),
                ),
                ImportIssue::Settle { quarantined, error } => {
                    match rebuild_failed(load, quarantined.as_deref(), error, "send") {
                        Some(told) => ApiError::internal(told + &progress.repaired_note()),
                        None => ApiError::from(error.clone()).noted(&progress.repaired_note()),
                    }
                }
            };
            error.render(Some(PublicationEffect::Import(load)))
        }
        Err(error) => after_load(&progress, "send", None)
            .map_or(error, ApiError::internal)
            .render(Some(PublicationEffect::Import(load))),
    };
    Ok((headers, response).into_response())
}

fn after_load(
    progress: &LoadProgress,
    retry: &str,
    issue: Option<&nrese_store::StoreError>,
) -> Option<String> {
    let revision = progress.load_effect().revision()?;
    let detail = match issue {
        Some(nrese_store::StoreError::Installed { cause, .. }) => format!("{cause}. "),
        _ => String::new(),
    };
    Some(format!(
        "the load was published at revision {revision}, then the import stopped. {detail}Don't {retry} it again.{}",
        progress.repaired_note()
    ))
}

/// What a client is told of an installed `load` and of its `reasoning`, which both failed later.
fn both_failed(
    load: &nrese_store::StoreError,
    reasoning: &crate::repositories::CatalogError,
    retry: &str,
) -> String {
    format!("the load was {load}. Reasoning failed: {reasoning}. Don't {retry} it again.")
}

/// What a client is told of a `load` that is done and whose rebuild failed with `error`.
/// `None`: it changed nothing and quarantined nothing, so the rebuild's error is all there is
/// to tell, and the import may be sent again.
fn rebuild_failed(
    load: WriteEffect,
    quarantined: Option<&str>,
    error: &crate::repositories::CatalogError,
    retry: &str,
) -> Option<String> {
    let done = match load.revision() {
        Some(revision) => format!("the load completed at published revision {revision}."),
        None => "the load changed no data.".to_owned(),
    };
    let listed = match quarantined {
        Some(id) => format!(" The statements it couldn't read are listed under load ID {id}."),
        None if load.revision().is_none() => return None,
        None => String::new(),
    };
    Some(format!(
        "{done}{listed} Reasoning failed: {error}. Don't {retry} it again."
    ))
}

enum ImportIssue {
    Load(nrese_store::StoreError),
    /// The load is installed and failed later, and so did the rebuild after it.
    Both(nrese_store::StoreError, crate::repositories::CatalogError),
    Settle {
        /// The load's quarantine, if it kept one.
        quarantined: Option<String>,
        error: crate::repositories::CatalogError,
    },
}

fn import_worker(
    state: &AppState,
    request: &nrese_store::BulkLoadRequest,
    progress: &LoadProgress,
    remove: Option<tempfile::TempPath>,
    settling: impl FnOnce(),
) -> Result<
    (
        nrese_store::BulkLoadReport,
        Option<nrese_store::MaterialisationReport>,
    ),
    ImportIssue,
> {
    let store = state.store();
    let loaded = store.bulk_load_with(request, progress);
    // A load that is installed needs its inferences, whatever failed after it.
    if progress.load_effect().revision().is_none()
        && let Err(error) = loaded
    {
        return Err(ImportIssue::Load(error));
    }
    #[cfg(feature = "fault-points")]
    store.load_panic_point(nrese_store::LoadPanic::AfterReturn);
    drop(remove);
    settling();
    let reasoning = state
        .repositories()
        .rebuild_registered(state.repository_id(), None);
    match (loaded, reasoning) {
        (Ok(loaded), Ok(reasoning)) => Ok((loaded, reasoning)),
        (Ok(loaded), Err(error)) => Err(ImportIssue::Settle {
            quarantined: loaded.load,
            error,
        }),
        (Err(load), Ok(_)) => Err(ImportIssue::Load(load)),
        (Err(load), Err(error)) => Err(ImportIssue::Both(load, error)),
    }
}

fn import_report(
    store: &nrese_store::StoreService,
    loaded: &nrese_store::BulkLoadReport,
    reasoning: Option<&nrese_store::MaterialisationReport>,
    load_effect: WriteEffect,
) -> ImportReport {
    ImportReport {
        revision: reasoning.map_or(loaded.revision, |r| r.revision),
        load_effect,
        parsed: loaded.parsed,
        inserted: loaded.inserted,
        deleted: loaded.deleted,
        merged: loaded.merged,
        quad_count: loaded.quad_count,
        repaired: loaded.repaired.clone(),
        quarantined: loaded.quarantined,
        quarantined_at_least: loaded.quarantined_at_least,
        quarantined_records: loaded.quarantined_records,
        skipped: loaded.quarantined,
        load: loaded.load.clone(),
        examples: loaded
            .examples
            .iter()
            .map(|example| QuarantineExample {
                id: example.id.clone(),
                file: example.file.clone(),
                line: example.line,
                column: example.column,
                reason: example.reason.clone(),
            })
            .collect(),
        elapsed_ms: loaded.elapsed.as_millis(),
        shapes_problem: store.shacl_gate_state().dont_compile().map(str::to_owned),
        reasoning: reasoning.map(ReasoningRun::from),
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct JobStarted {
    job: u64,
    /// Where its state is.
    path: String,
}

/// Starts an import job: the load, then the inferences recomputed; `remove` is a file to
/// delete afterwards (an upload). 202 with where the job is.
fn start_import(
    state: &AppState,
    request: nrese_store::BulkLoadRequest,
    description: String,
    remove: Option<tempfile::TempPath>,
) -> (
    StatusCode,
    [(axum::http::HeaderName, String); 1],
    Json<JobStarted>,
) {
    // How the caller sends the data again: an upload, or the import directory's files.
    let retry = if remove.is_some() { "send" } else { "load" };
    // Made before the task is submitted: a task dropped before it runs ends its job too.
    let mut job = state
        .jobs()
        .start("import", state.repository_id(), &description, retry);
    let id = job.id();
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        job.running();
        job.phase("loading");
        let outcome = import_worker(&state, &request, job.progress(), remove, || {
            job.phase("reasoning")
        });
        let progress = job.progress();
        let load = progress.load_effect();
        let outcome = match outcome {
            Ok((loaded, reasoning)) => {
                let store = state.store();
                serde_json::to_value(import_report(&store, &loaded, reasoning.as_ref(), load))
                    .map_err(|error| JobFailure::Failed(error.to_string()))
            }
            Err(ImportIssue::Load(error)) => Err(match after_load(progress, retry, Some(&error)) {
                Some(detail) => JobFailure::Failed(detail),
                None => JobFailure::of_load(error, retry),
            }),
            Err(ImportIssue::Both(load, reasoning)) => {
                Err(JobFailure::Failed(both_failed(&load, &reasoning, retry)))
            }
            Err(ImportIssue::Settle { quarantined, error }) => Err(JobFailure::Failed(
                rebuild_failed(load, quarantined.as_deref(), &error, retry).unwrap_or_else(|| {
                    format!("the load changed no data. Reasoning failed: {error}")
                }),
            )),
        };
        job.finish(outcome);
    });
    let path = format!("/api/v1/jobs/{id}");
    (
        StatusCode::ACCEPTED,
        [(axum::http::header::LOCATION, path.clone())],
        Json(JobStarted { job: id, path }),
    )
}

#[derive(Serialize, utoipa::ToSchema)]
struct ServerFile {
    /// Its path in the import directory, with `/`.
    name: String,
    bytes: u64,
}

/// The import directory, or 404 if none is configured.
fn import_directory(state: &AppState) -> Result<std::path::PathBuf, ApiError> {
    let dir = state.policy().import_directory.clone().ok_or_else(|| {
        ApiError::not_found(
            "no import directory is configured (store.import_directory, NRESE_IMPORT_DIR)",
        )
    })?;
    dir.canonicalize()
        .map_err(|error| ApiError::internal(format!("{}: {error}", dir.display())))
}

/// The files administrators may import from the server's import directory.
#[utoipa::path(get, path = "/api/v1/repositories/{id}/import/files", tag = "data",
    params(("id" = String, Path, description = "The repository's id")),
    responses((status = 200, description = "The files", body = Vec<ServerFile>),
        (status = 404, description = "No import directory", body = crate::http::openapi::Problem)))]
pub async fn server_files(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    let dir = import_directory(&state)?;
    let files = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        let mut pending = vec![dir.clone()];
        while let Some(next) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&next) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_dir() {
                    pending.push(path);
                } else if meta.is_file()
                    && let Ok(relative) = path.strip_prefix(&dir)
                {
                    let name = relative
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    files.push(ServerFile {
                        name,
                        bytes: meta.len(),
                    });
                }
            }
        }
        files.sort_by(|a, b| a.name.cmp(&b.name));
        files
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(Json(files).into_response())
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ServerImport {
    /// Paths in the import directory (as listed).
    files: Vec<String>,
    /// The graph for triple formats; the default graph without.
    graph: Option<String>,
    #[serde(default)]
    replace: bool,
    /// `quarantine` or `strict`; the repository's setting without.
    invalid: Option<String>,
    /// The older form of `invalid = "quarantine"`.
    #[serde(default)]
    skip_errors: bool,
}

/// Imports files from the server's import directory as a job (administrators): no upload,
/// no size limit; formats from the files' extensions.
#[utoipa::path(post, path = "/api/v1/repositories/{id}/import/files", tag = "data",
    params(("id" = String, Path, description = "The repository's id")),
    request_body = ServerImport,
    responses((status = 202, description = "Started", body = JobStarted, headers(("Location"))),
        (status = 400, description = "A file outside the directory, or none; not such JSON; or a SHACL gate that refuses unchecked loads", body = crate::http::openapi::Problem),
        (status = 404, description = "No import directory, or no such file", body = crate::http::openapi::Problem)))]
pub async fn import_server_files(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    body: Bytes,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    state.ensure_serving()?;
    state
        .store()
        .check_bulk_load()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let request: ServerImport =
        serde_json::from_slice(&body).map_err(|error| ApiError::bad_request(error.to_string()))?;
    if request.files.is_empty() {
        return Err(ApiError::bad_request("no files to import"));
    }
    let dir = import_directory(&state)?;
    let mut files = Vec::new();
    for name in &request.files {
        let path = std::path::Path::new(name);
        if path.is_absolute()
            || path
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(ApiError::bad_request(format!(
                "'{name}' is not a path inside the import directory"
            )));
        }
        let full = dir.join(path).canonicalize().map_err(|_| {
            ApiError::not_found(format!("no file '{name}' in the import directory"))
        })?;
        if !full.starts_with(&dir) || !full.is_file() {
            return Err(ApiError::bad_request(format!(
                "'{name}' is not a file inside the import directory"
            )));
        }
        files.push(full);
    }
    let graph = match request.graph {
        Some(iri) => {
            nrese_rdf::NamedNode::new(iri.as_str())
                .map_err(|error| ApiError::bad_request(error.to_string()))?;
            nrese_store::GraphTarget::NamedGraph(iri)
        }
        None => nrese_store::GraphTarget::DefaultGraph,
    };
    let description = request.files.join(", ");
    let load = nrese_store::BulkLoadRequest {
        files,
        replace: request.replace,
        graph,
        invalid: match request.invalid.as_deref() {
            Some(name) => Some(nrese_store::InvalidStatements::from_name(name).ok_or_else(
                || {
                    ApiError::bad_request(format!(
                        "invalid must be quarantine or strict, not '{name}'"
                    ))
                },
            )?),
            None => request
                .skip_errors
                .then_some(nrese_store::InvalidStatements::Quarantine),
        },
    };
    Ok(start_import(&state, load, description, None).into_response())
}

/// The jobs (imports) running and the latest finished, the latest first (operators).
#[utoipa::path(get, path = "/api/v1/jobs", tag = "data",
    responses((status = 200, description = "The jobs", body = Vec<nrese_store::jobs::JobView>),
        (status = 404, description = crate::http::openapi::OPERATOR_OFF, body = crate::http::openapi::Problem)))]
pub async fn jobs(
    State(state): State<AppState>,
    authenticated: crate::auth::Authenticated,
) -> Result<Response, ApiError> {
    guard::enforce_operator_read(&state, &authenticated).await?;
    Ok(Json(state.jobs().list()).into_response())
}

/// One job: its state, progress and, when done, its report (operators).
#[utoipa::path(get, path = "/api/v1/jobs/{job}", tag = "data", params(("job" = u64, Path)),
    responses((status = 200, description = "The job", body = nrese_store::jobs::JobView),
        (status = 400, description = "Not a job's number", body = crate::http::openapi::Problem), (status = 404, description = "No such job", body = crate::http::openapi::Problem)))]
pub async fn job(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(job): Path<u64>,
) -> Result<Response, ApiError> {
    guard::enforce_operator_read(&state, &authenticated).await?;
    let view = state
        .jobs()
        .get(job)
        .ok_or_else(|| ApiError::not_found(format!("no job {job}")))?;
    Ok(Json(view).into_response())
}

/// Cancels a running job (administrators): an import stops before its next file and
/// commits nothing.
#[utoipa::path(delete, path = "/api/v1/jobs/{job}", tag = "data", params(("job" = u64, Path)),
    responses((status = 204, description = "Cancelling"),
        (status = 400, description = "Not a job's number", body = crate::http::openapi::Problem), (status = 404, description = "No such job running", body = crate::http::openapi::Problem)))]
pub async fn job_cancel(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(job): Path<u64>,
) -> Result<StatusCode, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    match state.jobs().cancel(job) {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::not_found(format!("no job {job} is running"))),
    }
}

/// The queries running on the repository now, the longest-running first (operators).
#[utoipa::path(get, path = "/api/v1/repositories/{id}/queries", tag = "sparql",
    params(("id" = String, Path, description = "The repository's id")),
    responses((status = 200, description = "The running queries", body = Vec<nrese_store::RunningQuery>)))]
pub async fn running_queries(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
) -> Result<Response, ApiError> {
    guard::enforce_operator_read(&state, &authenticated).await?;
    Ok(Json(state.store().running_queries().list()).into_response())
}

/// Cancels running query `query` (administrators): it stops at its next check and answers
/// its client with an error.
#[utoipa::path(delete, path = "/api/v1/repositories/{id}/queries/{query}", tag = "sparql",
    params(("id" = String, Path, description = "The repository's id"), ("query" = u64, Path)),
    responses((status = 204, description = "Cancelled"),
        (status = 400, description = "Not a query's number", body = crate::http::openapi::Problem), (status = 404, description = "Not running, or no such repository", body = crate::http::openapi::Problem)))]
pub async fn cancel_query(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    Path((_, query)): Path<(String, u64)>,
) -> Result<StatusCode, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    match state.store().running_queries().cancel(query) {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::not_found(format!("no query {query} is running"))),
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct GraphSize {
    /// The graph's IRI (a blank node in N-Triples form); absent for the default graph.
    #[serde(skip_serializing_if = "Option::is_none")]
    graph: Option<String>,
    /// Its asserted statements.
    statements: u64,
}

/// The graphs with statements the requester may read, each with its number of asserted
/// statements: the default graph first, then the named graphs in IRI order.
#[utoipa::path(get, path = "/api/v1/repositories/{id}/graphs", tag = "data",
    params(("id" = String, Path, description = "The repository's id")),
    responses((status = 200, description = "The graphs", body = Vec<GraphSize>)))]
pub async fn graphs(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
) -> Result<Response, ApiError> {
    let access = guard::graph_read_access(&state, &authenticated).await?;
    let store = state.store();
    let scope = access.read_scope();
    let sizes = tokio::task::spawn_blocking(move || store.graph_sizes(&scope))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let graphs: Vec<GraphSize> = sizes
        .into_iter()
        .map(|(graph, statements)| GraphSize {
            graph: graph.map(|graph| match graph {
                nrese_rdf::NamedOrBlankNode::NamedNode(node) => node.as_str().to_owned(),
                other => other.to_string(),
            }),
            statements,
        })
        .collect();
    Ok(Json(graphs).into_response())
}

/// Changes repository `id`'s settings (administrators): the fields given replace the
/// current ones (`null` removes one); a change of `reasoning` or `rules` takes effect at
/// once, the inferences recomputed. The repository as it is then.
#[utoipa::path(patch, path = "/api/v1/repositories/{id}", tag = "repositories",
    params(("id" = String, Path, description = "The repository's id")),
    request_body(content = crate::repository_config::RepositorySettings,
        description = "The settings to change; absent fields stay"),
    responses((status = 200, description = "Changed", body = RepositoryView, headers(("NRESE-SHACL"))),
        (status = 400, description = "Invalid settings", body = crate::http::openapi::Problem),
        (status = 404, description = "No such repository", body = crate::http::openapi::Problem)))]
pub async fn repository_patch(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    let repository = state.for_repository(&id)?;
    let refused =
        |error: serde_json::Error| ApiError::bad_request(format!("repository settings: {error}"));
    // Read through first, so that only a patch of settings of the right kind is read into
    // a tree.
    crate::http::settings_patch::check(&body).map_err(refused)?;
    let changes: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&body).map_err(refused)?;
    // Merged into the settings current when the change applies, not into a copy read
    // here: a change made meanwhile stays (C-1001).
    let merge = move |current: &crate::repository_config::RepositorySettings| {
        let invalid = |error: serde_json::Error| {
            crate::repositories::CatalogError::Invalid(format!("repository settings: {error}"))
        };
        let mut merged = serde_json::to_value(current)
            .map_err(|error| crate::repositories::CatalogError::Store(error.to_string()))?;
        let fields = merged.as_object_mut().expect("settings are an object");
        let titled = changes.contains_key("title");
        for (key, value) in changes {
            match value {
                serde_json::Value::Null => {
                    fields.remove(&key);
                }
                value => {
                    fields.insert(key, value);
                }
            }
        }
        let merged = serde_json::from_value(merged).map_err(invalid)?;
        // Sent, it is set, also where it is the one there: the catalogue sees only a change.
        if titled {
            crate::repositories::check_title(&merged)?;
        }
        Ok(merged)
    };
    Ok(change_repository(repository, merge).await)
}

async fn change_repository(
    repository: AppState,
    edit: impl FnOnce(
        &crate::repository_config::RepositorySettings,
    ) -> Result<
        crate::repository_config::RepositorySettings,
        crate::repositories::CatalogError,
    > + Send
    + 'static,
) -> Response {
    admin_publication(repository, move |changing, publication| {
        let (settings, reasoning) = changing.patch_repository_settings(publication, edit)?;
        Ok(Json(repository_view(
            changing.repository_id().to_owned(),
            settings,
            reasoning,
            changing.repositories().server_reasoner().config(),
        )))
    })
    .await
}

async fn admin_publication<T: IntoResponse + Clone + Send + Sync + 'static>(
    repository: AppState,
    work: impl FnOnce(&AppState, RecordPublication) -> Result<T, ApiError> + Send + 'static,
) -> Response {
    let gate = repository.store().config().shacl_gate;
    let (answer, publication) = Publication::record();
    let id = repository.repository_id().to_owned();
    let outcome = super::effect::untracked(&id, move || work(&repository, publication)).await;
    let effect = answer.effect();
    let headers = super::mutation::publication_headers(gate, true, effect);
    let response = match outcome {
        Ok(body) => body.into_response(),
        Err(error) => error.render(effect.revision().map(|_| PublicationEffect::Write(effect))),
    };
    (headers, response).into_response()
}

/// The Graph Store target of the repository's shapes graph (`?graph=`).
fn shapes_target(state: &AppState) -> Result<axum::extract::RawQuery, ApiError> {
    let shapes = state.store().config().shapes_graph.clone();
    serde_urlencoded::to_string([("graph", shapes)])
        .map(|query| axum::extract::RawQuery(Some(query)))
        .map_err(|error| ApiError::internal(error.to_string()))
}

#[utoipa::path(get, path = "/api/v1/repositories/{id}/shapes", tag = "shacl",
    params(("id" = String, Path, description = "The repository's id")),
    responses((status = 200, response = crate::http::openapi::Graph), (status = 400, description = "A graph the asked format can't write (RDF/XML: a predicate that doesn't end in an XML name)", body = crate::http::openapi::Problem),
        (status = 404, description = "No shapes, or no such repository", body = crate::http::openapi::Problem),
        (status = 406, description = crate::http::openapi::NO_FORMAT, body = crate::http::openapi::Problem), (status = 408, description = crate::http::openapi::READ_408, body = crate::http::openapi::Problem),
        (status = 413, description = crate::http::openapi::HELD_413, body = crate::http::openapi::Problem),
        (status = 426, description = crate::http::openapi::HTTP_1_0, body = crate::http::openapi::Problem, headers(("Upgrade")))))]
/// The repository's SHACL shapes: its shapes graph (`shacl.shapes_graph`), as the Graph
/// Store Protocol reads it.
pub async fn shapes_get(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let target = shapes_target(&state)?;
    super::graph_store::get_graph(state, authenticated, target, headers).await
}

#[utoipa::path(put, path = "/api/v1/repositories/{id}/shapes", tag = "shacl",
    params(("id" = String, Path, description = "The repository's id")),
    request_body(content = crate::http::openapi::RdfDocument, description = "The shapes, as RDF"),
    responses((status = 201, description = "Stored (the graph was empty)", headers(("NRESE-SHACL"))), (status = 200, description = "Replaced", headers(("NRESE-SHACL"))),
        (status = 415, description = crate::http::openapi::NOT_RDF, body = crate::http::openapi::Problem),
        (status = 400, description = "Shapes that can't be read or don't compile, one message per problem; nothing stored", body = crate::http::openapi::Problem)))]
/// Replaces the repository's shapes. They are checked before they are stored: shapes that
/// don't compile are refused with every problem, and the shapes graph stays as it was (as
/// for every write to it, whatever the protocol).
pub async fn shapes_put(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let target = shapes_target(&state)?;
    super::graph_store::put_graph(state, authenticated, target, headers, body).await
}

#[utoipa::path(delete, path = "/api/v1/repositories/{id}/shapes", tag = "shacl",
    params(("id" = String, Path, description = "The repository's id")),
    responses((status = 204, description = "Removed", headers(("NRESE-SHACL"))), (status = 404, description = "No shapes, or no such repository", body = crate::http::openapi::Problem),
        (status = 408, description = "Timed out (`budgets.graph_write_timeout`); nothing committed", body = crate::http::openapi::Problem)))]
/// Removes the repository's shapes.
pub async fn shapes_delete(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let target = shapes_target(&state)?;
    super::graph_store::delete_graph(state, authenticated, target).await
}

#[utoipa::path(get, path = "/api/v1/repositories/{id}/rules", tag = "reasoning",
    params(("id" = String, Path, description = "The repository's id")),
    responses((status = 200, description = "The repository's user rules", body = crate::repository_config::RepositoryRules),
        (status = 404, description = "No user rules", body = crate::http::openapi::Problem)))]
/// The repository's user rules (Notation3 or a GraphDB ruleset), as they were stored.
pub async fn rules_get(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    match state.repository_settings().rules {
        Some(rules) => Ok(Json(rules).into_response()),
        None => Err(ApiError::not_found("the repository has no user rules")),
    }
}

#[utoipa::path(put, path = "/api/v1/repositories/{id}/rules", tag = "reasoning",
    params(("id" = String, Path, description = "The repository's id"),
        ("format" = Option<String>, Query, description = "`n3` or `pie`; else from `name`'s extension, else `n3`"),
        ("name" = Option<String>, Query, description = "Shown in errors and diagnostics (default `rules`)")),
    request_body(content = String, description = "The rules: a Notation3 document or a GraphDB ruleset (`.pie`)"),
    responses((status = 200, description = "Stored; the inferences recomputed", body = RepositoryView, headers(("NRESE-SHACL"))),
        (status = 400, description = "Rules that don't compile: the first problem, with its line and column; or another `format`. Nothing changed", body = crate::http::openapi::Problem)))]
/// Replaces the repository's user rules (administrators). They are compiled before they are
/// stored, and take effect at once (the inferences recomputed). The mode the
/// repository names decides what they are, not the file's format: with `custom` the whole
/// program, with any other mode added to its ruleset. Where it names none, Notation3 rules join
/// the server's mode, in place of the server's rules (alone on a server without reasoning), and
/// a GraphDB ruleset, a whole program of its own, runs alone: the repository becomes `custom`.
pub async fn rules_put(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: axum::extract::RawQuery,
    body: Bytes,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    let repository = state.for_repository(&id)?;
    let pairs = super::rdf4j::pairs(&raw)?;
    let param = |key: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    };
    let name = param("name").unwrap_or_else(|| "rules".to_owned());
    let format = match param("format").as_deref() {
        Some(format @ ("n3" | "pie")) => format.to_owned(),
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "rules are 'n3' or 'pie', not '{other}'"
            )));
        }
        None if name.ends_with(".pie") => "pie".to_owned(),
        None => "n3".to_owned(),
    };
    let text = String::from_utf8(body.to_vec())
        .map_err(|_| ApiError::bad_request("the rules are not UTF-8"))?;
    Ok(change_repository(repository, move |current| {
        let mut settings = current.clone();
        // A ruleset is a whole program; Notation3 rules join the server's mode, which stays
        // the server's: it is never written here.
        if settings.reasoning.is_none() && format == "pie" {
            settings.reasoning = Some("custom".to_owned());
        }
        settings.rules = Some(crate::repository_config::RepositoryRules { name, format, text });
        Ok(settings)
    })
    .await)
}

#[utoipa::path(delete, path = "/api/v1/repositories/{id}/rules", tag = "reasoning",
    params(("id" = String, Path, description = "The repository's id")),
    responses((status = 204, description = "Removed; the inferences recomputed", headers(("NRESE-SHACL"))),
        (status = 404, description = "No user rules", body = crate::http::openapi::Problem)))]
/// Removes the repository's user rules (administrators). A mode it names stays, but for
/// `custom` (the rules alone); without one it reasons as the server does, with the server's
/// rules.
pub async fn rules_delete(
    authenticated: crate::auth::Authenticated,
    Repository(state): Repository,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    Ok(admin_publication(state, |changing, publication| {
        changing.patch_repository_settings(publication, |current| {
            let mut settings = current.clone();
            if settings.rules.take().is_none() {
                return Err(crate::repositories::CatalogError::NotFound(
                    "the repository has no user rules".to_owned(),
                ));
            }
            // `custom` is the rules alone: without them, the server's reasoning.
            if settings.reasoning.as_deref() == Some("custom") {
                settings.reasoning = None;
            }
            Ok(settings)
        })?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await)
}

#[cfg(test)]
mod import_job_tests;
