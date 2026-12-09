//! The RDF4J REST protocol (what RDF4J's `HTTPRepository`, GraphDB's clients and tools
//! built on them speak), over the one dataset this server holds.
//!
//! | Path | What |
//! |---|---|
//! | `GET /protocol` | the protocol version, `12` |
//! | `GET /repositories` | the repository list |
//! | `PUT`, `DELETE /repositories/{id}` | a repository created (title and reasoning from the configuration in the body, [`crate::repository_config`]) or removed with its data |
//! | `GET`/`POST /repositories/{id}` | a SPARQL query (`query`, `infer`, the dataset parameters) |
//! | `GET /repositories/{id}/statements` | the statements matching `subj`, `pred`, `obj`, `context` (`infer`), as RDF |
//! | `POST /repositories/{id}/statements` | an RDF payload added (into `context`), or a SPARQL update (`update=`) |
//! | `PUT /repositories/{id}/statements` | the statements of `context` (or all) replaced by the payload |
//! | `DELETE /repositories/{id}/statements` | the statements matching `subj`, `pred`, `obj`, `context` removed |
//! | `GET /repositories/{id}/size` | the number of statements (in `context`) |
//! | `GET /repositories/{id}/contexts` | the named graphs |
//! | `/repositories/{id}/namespaces[/{prefix}]` | namespace prefixes: list, read, set, remove |
//! | `/repositories/{id}/rdf-graphs/service` | the SPARQL Graph Store protocol |
//! | `/repositories/{id}/transactions[/{txid}]` | transactions: begin, `action=ADD`, `DELETE`, `UPDATE`, `COMMIT`, `PING`; `DELETE` rolls back |
//!
//! The configured store is repository `nrese`; others are created with `PUT` and removed
//! with `DELETE /repositories/{id}` ([`crate::repositories`]). Terms in
//! `subj`, `pred`, `obj` and `context` are written as in N-Triples (`<iri>`, `_:b`,
//! `"text"@en`, `"1"^^<…#int>`); `context=null` is the default graph. A transaction's
//! operations are kept on the server and applied in one commit; reads inside one
//! (`action=QUERY`, `GET`, `SIZE`) see its changes: its operations are applied to a
//! speculative engine transaction over the latest revision, never committed, so it takes no
//! writer slot and other clients commit meanwhile (`StoreService::with_pending`). That is
//! RDF4J's SNAPSHOT_READ: a transaction asking for a stronger level is refused at its begin
//! ([`transaction_begin`]). Namespaces
//! are kept in `rdf4j-namespaces.json` in an on-disk store's directory (in memory
//! otherwise), written whole at every change.

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use nrese_rdf::{GraphName, Literal, Term};

use crate::access::AccessView;
use nrese_store::{
    MutationCommand, RdfPayload, SparqlUpdateRequest, StatementOp, StatementOps, StatementPattern,
    StatementsRequest,
};

use crate::error::ApiError;
use crate::http::graph_store;
use crate::http::guard;
use crate::http::media::{GRAPHS, header_value_str, media_type_matches, negotiated};
use crate::http::mutation;
use crate::http::rdf_payload::{parse_graph_content_format, parse_rdf_base_iri};
use crate::http::requests::{
    accept_header_value, query_from_post, query_from_url, update_from_post,
};
use crate::http::sparql;
use crate::policy::PolicyConfig;
use crate::repositories::DEFAULT_REPOSITORY;
use crate::state::AppState;

/// The RDF4J protocol version answered at `/protocol`.
const PROTOCOL: &str = "12";
/// URL parameters, repeated ones in order.
pub(crate) fn pairs(raw: &RawQuery) -> Result<Vec<(String, String)>, ApiError> {
    serde_urlencoded::from_str(raw.0.as_deref().unwrap_or_default())
        .map_err(|error| ApiError::bad_request(error.to_string()))
}

fn param<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// A term written as in N-Triples, the whole parameter (spaces and line ends around it
/// aside), read by the N-Triples reader ([`nrese_rdf_io::parse_term`]).
pub(crate) fn term(text: &str) -> Result<Term, ApiError> {
    nrese_rdf_io::parse_term(text.trim()).map_err(|error| {
        ApiError::bad_request(format!("'{text}' is not an N-Triples term: {error}"))
    })
}

/// The graphs of the `context` parameters (`null`: the default graph).
pub(crate) fn contexts(pairs: &[(String, String)]) -> Result<Vec<GraphName>, ApiError> {
    pairs
        .iter()
        .filter(|(key, _)| key == "context")
        .map(|(_, value)| match value.trim() {
            "null" => Ok(GraphName::DefaultGraph),
            other => match term(other)? {
                Term::NamedNode(n) => Ok(GraphName::NamedNode(n)),
                Term::BlankNode(b) => Ok(GraphName::BlankNode(b)),
                _ => Err(ApiError::bad_request(format!(
                    "context '{other}' is neither an IRI, a blank node nor null"
                ))),
            },
        })
        .collect()
}

/// The statement pattern of `subj`, `pred`, `obj` and `context`.
fn pattern(pairs: &[(String, String)]) -> Result<StatementPattern, ApiError> {
    let optional = |name: &str| param(pairs, name).map(term).transpose();
    let predicate = match optional("pred")? {
        None => None,
        Some(Term::NamedNode(n)) => Some(n),
        Some(_) => return Err(ApiError::bad_request("pred must be an IRI")),
    };
    Ok(StatementPattern {
        subject: optional("subj")?,
        predicate,
        object: optional("obj")?,
        contexts: contexts(pairs)?,
    })
}

fn infer(pairs: &[(String, String)]) -> bool {
    param(pairs, "infer") != Some("false")
}

/// An RDF request body, shared, not copied.
pub(crate) fn payload(headers: &HeaderMap, body: &Bytes) -> Result<RdfPayload, ApiError> {
    Ok(RdfPayload {
        payload: body.clone(),
        format: parse_graph_content_format(header_value_str(headers.get(header::CONTENT_TYPE)))?,
        base_iri: parse_rdf_base_iri(headers),
    })
}

/// A transaction's `DELETE`: each statement of the payload a pattern, as RDF4J's server
/// reads it ([`StatementOp::RemovePatterns`]: `sesame:wildcard`, `rdf4j:nil`, the `context`
/// parameters, `preserveNodeId`). The payload is checked now and kept as it came.
fn removals(
    pairs: &[(String, String)],
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<Vec<StatementOp>, ApiError> {
    let data = payload(headers, body)?;
    let preserve = param(pairs, "preserveNodeId").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let op = StatementOp::remove_patterns(data, contexts(pairs)?, preserve)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(vec![op])
}

/// Whether the body is a SPARQL update (a form with `update`, or `sparql-update`).
fn is_update(headers: &HeaderMap) -> bool {
    let content_type = header_value_str(headers.get(header::CONTENT_TYPE));
    media_type_matches(content_type, "application/x-www-form-urlencoded")
        || media_type_matches(content_type, "application/sparql-update")
}

/// The SPARQL update of a request, within the policy's update limit (its decoded text, as
/// `/dataset/update` counts it): every RDF4J path that takes one comes here.
pub(crate) fn update(
    policy: &PolicyConfig,
    raw: &RawQuery,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<SparqlUpdateRequest, ApiError> {
    let operation = update_from_post(raw.0.as_deref(), headers.get(header::CONTENT_TYPE), body)?;
    policy.enforce_update_bytes(operation.update.len())?;
    let mut request = SparqlUpdateRequest::new(operation.update);
    request.using_graphs = operation.using_graphs;
    request.using_named_graphs = operation.using_named_graphs;
    let memory = policy.limits.max_query_memory_bytes;
    request.memory_limit = (memory > 0).then_some(memory);
    Ok(request)
}

/// A store error of a namespace change: the store's fault, or a memory stop as it is
/// answered on every route ([`crate::http::sparql::memory_stopped`]).
fn store_error(error: nrese_store::StoreError) -> ApiError {
    crate::http::sparql::memory_stopped(&error)
        .unwrap_or_else(|| ApiError::internal(error.to_string()))
}

/// A store error of a read: 403 for a forbidden one, 503 for one refused until the store is
/// rematerialised, 400 for the client's own (a transaction's staged write it replays, one
/// nesting a triple term too deep among them).
fn read_error(error: nrese_store::StoreError) -> ApiError {
    match error {
        error @ nrese_store::StoreError::Forbidden(_) => ApiError::forbidden(error.to_string()),
        error if error.is_term_too_deep() => {
            ApiError::bad_request(format!("{error} (rdf.max_triple_term_depth)"))
        }
        error if error.is_request_error() => ApiError::bad_request(error.to_string()),
        error => crate::http::sparql::refused_or(error, ApiError::internal),
    }
}

pub(crate) async fn apply(
    state: &AppState,
    ops: impl Into<nrese_store::StatementOps>,
    access: &AccessView,
) -> Result<HeaderMap, ApiError> {
    mutation::run(
        state,
        MutationCommand::Statements(StatementsRequest::new(ops)),
        access,
        state.policy().timeouts.update,
        "statement operation exceeded policy timeout",
    )
    .await
    .map(|(_, headers)| headers)
}

/// [`apply`] of a client transaction's commit, which ends it: so changed rights answer 409.
pub(crate) async fn commit(state: &AppState, ops: StatementOps, access: &AccessView) -> Ended {
    match apply(state, ops, access).await {
        Err(ApiError::RightsChanged(_)) => Err(ApiError::conflict(
            "the requester's rights changed while the transaction committed, and nothing was written: begin a new transaction",
        )),
        other => other,
    }
}

type Ended = Result<HeaderMap, ApiError>;

/// A table of terms as SPARQL results, JSON unless the client prefers XML.
fn table(headers: &HeaderMap, vars: &[&str], rows: Vec<Vec<Option<Term>>>) -> Response {
    let accept = accept_header_value(headers).unwrap_or_default();
    let xml = accept.contains("sparql-results+xml") && !accept.contains("sparql-results+json");
    if xml {
        let mut out = String::from(
            "<?xml version=\"1.0\"?>\n<sparql xmlns=\"http://www.w3.org/2005/sparql-results#\">\n<head>",
        );
        for var in vars {
            out.push_str(&format!("<variable name=\"{var}\"/>"));
        }
        out.push_str("</head>\n<results>\n");
        for row in rows {
            out.push_str("<result>");
            for (var, value) in vars.iter().zip(row) {
                let Some(value) = value else { continue };
                out.push_str(&format!("<binding name=\"{var}\">"));
                out.push_str(&match value {
                    Term::NamedNode(n) => format!("<uri>{}</uri>", xml_escape(n.as_str())),
                    Term::BlankNode(b) => format!("<bnode>{}</bnode>", xml_escape(b.as_str())),
                    Term::Literal(l) => match (l.language(), l.datatype().as_str()) {
                        (Some(language), _) => format!(
                            "<literal xml:lang=\"{}\">{}</literal>",
                            xml_escape(language),
                            xml_escape(l.value())
                        ),
                        (None, "http://www.w3.org/2001/XMLSchema#string") => {
                            format!("<literal>{}</literal>", xml_escape(l.value()))
                        }
                        (None, datatype) => format!(
                            "<literal datatype=\"{}\">{}</literal>",
                            xml_escape(datatype),
                            xml_escape(l.value())
                        ),
                    },
                    other => format!("<literal>{}</literal>", xml_escape(&other.to_string())),
                });
                out.push_str("</binding>");
            }
            out.push_str("</result>\n");
        }
        out.push_str("</results>\n</sparql>\n");
        return (
            [(header::CONTENT_TYPE, "application/sparql-results+xml")],
            out,
        )
            .into_response();
    }
    let bindings: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|row| {
            let mut binding = serde_json::Map::new();
            for (var, value) in vars.iter().zip(row) {
                let Some(value) = value else { continue };
                let json = match value {
                    Term::NamedNode(n) => serde_json::json!({"type": "uri", "value": n.as_str()}),
                    Term::BlankNode(b) => serde_json::json!({"type": "bnode", "value": b.as_str()}),
                    Term::Literal(l) => match (l.language(), l.datatype().as_str()) {
                        (Some(language), _) => serde_json::json!(
                            {"type": "literal", "value": l.value(), "xml:lang": language}
                        ),
                        (None, "http://www.w3.org/2001/XMLSchema#string") => {
                            serde_json::json!({"type": "literal", "value": l.value()})
                        }
                        (None, datatype) => serde_json::json!(
                            {"type": "literal", "value": l.value(), "datatype": datatype}
                        ),
                    },
                    other => serde_json::json!({"type": "literal", "value": other.to_string()}),
                };
                binding.insert((*var).to_owned(), json);
            }
            serde_json::Value::Object(binding)
        })
        .collect();
    let document = serde_json::json!({"head": {"vars": vars}, "results": {"bindings": bindings}});
    (
        [(header::CONTENT_TYPE, "application/sparql-results+json")],
        document.to_string(),
    )
        .into_response()
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn literal(text: impl Into<String>) -> Option<Term> {
    Some(Literal::new_simple_literal(text.into()).into())
}

fn text(body: String) -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
}

pub async fn protocol() -> Response {
    text(PROTOCOL.to_owned())
}

pub async fn repositories(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    let writable = state.runtime_posture().sparql_update_enabled;
    // Those that didn't open at start are listed neither readable nor writable.
    let ids = std::iter::once((
        DEFAULT_REPOSITORY.to_owned(),
        Some("NRESE".to_owned()),
        state.default_unavailable().is_none(),
    ))
    .chain(
        state
            .repositories()
            .list()
            .into_iter()
            .map(|(id, title)| (id, title, true)),
    )
    .chain(
        state
            .repositories()
            .unavailable_list()
            .into_iter()
            .map(|(id, _, title)| (id, title, false)),
    );
    let rows = ids
        .map(|(id, title, open)| {
            vec![
                literal(format!("/repositories/{id}")),
                literal(id.as_str()),
                literal(title.unwrap_or_else(|| format!("NRESE: {id}"))),
                Some(Literal::from(open).into()),
                Some(Literal::from(open && writable).into()),
            ]
        })
        .collect();
    Ok(table(
        &headers,
        &["uri", "id", "title", "readable", "writable"],
        rows,
    ))
}

/// Creates repository `id` (`PUT /repositories/{id}`) with the settings of the
/// configuration in the body (RDF, Turtle when no type is given).
pub async fn repository_put(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    let settings = match body.iter().all(u8::is_ascii_whitespace) {
        true => crate::repository_config::RepositorySettings::default(),
        false => {
            let content_type = header_value_str(headers.get(header::CONTENT_TYPE));
            let format = match content_type {
                None => nrese_store::GraphResultFormat::Turtle,
                Some(_) => parse_graph_content_format(content_type)?,
            };
            let quads = state
                .repositories()
                .parse_configuration(format, &body)
                .map_err(|error| configuration_error(&state.policy(), error))?;
            crate::repository_config::from_config(
                &id,
                &quads,
                crate::repository_config::RulesetFile::Read,
            )
            .map_err(ApiError::bad_request)?
        }
    };
    let repositories = state.clone();
    tokio::task::spawn_blocking(move || repositories.repositories().create(&id, settings))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))??;
    Ok(StatusCode::NO_CONTENT)
}

/// Removes repository `id` and its data (`DELETE /repositories/{id}`).
pub async fn repository_delete(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    state.repositories().delete(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn query_get(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_query_read(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    let mut operation = query_from_url(raw.0.as_deref())?;
    operation.restrict(&access);
    sparql::execute_query(state, operation, accept_header_value(&headers)).await
}

pub async fn query_post(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let state = state.for_repository(&id)?;
    // RDF4J sends updates to the statements path, but some clients post them here.
    let content_type = header_value_str(headers.get(header::CONTENT_TYPE));
    let form_update = media_type_matches(content_type, "application/x-www-form-urlencoded")
        && serde_urlencoded::from_bytes::<Vec<(String, String)>>(&body)
            .is_ok_and(|pairs| pairs.iter().any(|(key, _)| key == "update"));
    if form_update || media_type_matches(content_type, "application/sparql-update") {
        let access = guard::update_access(&state, &authenticated).await?;
        let request = update(&state.policy(), &raw, &headers, &body)?;
        let headers = apply(&state, vec![StatementOp::Update(request)], &access).await?;
        return Ok((StatusCode::NO_CONTENT, headers).into_response());
    }
    let access = guard::query_access(&state, &authenticated).await?;
    let mut operation =
        query_from_post(raw.0.as_deref(), headers.get(header::CONTENT_TYPE), &body)?;
    operation.restrict(&access);
    sparql::execute_query(state, operation, accept_header_value(&headers)).await
}

pub async fn statements_get(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_graph_read(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    statements(state, raw, headers, None, &access).await
}

/// The statements matching the request's pattern, on the committed data or as `pending`
/// would leave it.
async fn statements(
    state: AppState,
    raw: RawQuery,
    headers: HeaderMap,
    pending: Option<StatementsRequest>,
    access: &AccessView,
) -> Result<Response, ApiError> {
    let scope = access.read_scope();
    let reader = super::result_stream::Reader::of(&scope);
    if let Some(response) = reader.refuse_unframed() {
        return Ok(response);
    }
    state.ensure_serving()?;
    let pairs = pairs(&raw)?;
    let pattern = pattern(&pairs)?;
    let (media_type, format) = negotiated(header_value_str(headers.get(header::ACCEPT)), GRAPHS)?;
    let store = state.store();
    let infer = infer(&pairs);
    // Streamed as read: a whole repository in constant memory, for as long as the client
    // keeps reading (over HTTP/1.0 held whole: `result_stream`).
    let pace = super::result_stream::Pace::stalled_after(state.policy().timeouts.graph_read);
    let cancellation = nrese_store::CancellationToken::new();
    let token = cancellation.clone();
    super::result_stream::stream_blocking(
        pace,
        cancellation,
        super::result_stream::read_envelope(&state),
        reader,
        media_type,
        "reading the statements exceeded the policy timeout",
        move |out| {
            // Held whole, the read's view and its transaction's replay draw on the answer's
            // envelope.
            let read = nrese_store::ReadContext::new(scope)
                .infer(infer)
                .on(pending.as_ref())
                .cancelled_by(token)
                .within(out.holding().cloned());
            store
                .write_statements(&read, &pattern, format, &mut *out)
                .map(|_| ())
                .map_err(|error| out.refused(error, read_error))
        },
    )
    .await
}

pub async fn statements_post(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    let op = if is_update(&headers) {
        StatementOp::Update(update(&state.policy(), &raw, &headers, &body)?)
    } else {
        state.policy().enforce_rdf_upload_bytes(body.len())?;
        StatementOp::Add {
            data: payload(&headers, &body)?,
            contexts: contexts(&pairs(&raw)?)?,
        }
    };
    let headers = apply(&state, vec![op], &access).await?;
    Ok((StatusCode::NO_CONTENT, headers))
}

pub async fn statements_put(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    state.policy().enforce_rdf_upload_bytes(body.len())?;
    let contexts = contexts(&pairs(&raw)?)?;
    let ops = vec![
        StatementOp::RemoveMatching(StatementPattern {
            contexts: contexts.clone(),
            ..StatementPattern::default()
        }),
        StatementOp::Add {
            data: payload(&headers, &body)?,
            contexts,
        },
    ];
    let headers = apply(&state, ops, &access).await?;
    Ok((StatusCode::NO_CONTENT, headers))
}

pub async fn statements_delete(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    let pattern = pattern(&pairs(&raw)?)?;
    let headers = apply(&state, vec![StatementOp::RemoveMatching(pattern)], &access).await?;
    Ok((StatusCode::NO_CONTENT, headers))
}

pub async fn size(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
) -> Result<Response, ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_query_read(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    count(state, raw, None, &access).await
}

/// The number of statements (in the request's contexts), on the committed data or as
/// `pending` would leave it.
async fn count(
    state: AppState,
    raw: RawQuery,
    pending: Option<StatementsRequest>,
    access: &AccessView,
) -> Result<Response, ApiError> {
    state.ensure_serving()?;
    let pairs = pairs(&raw)?;
    let pattern = StatementPattern {
        contexts: contexts(&pairs)?,
        ..StatementPattern::default()
    };
    let store = state.store();
    let (scope, infer) = (access.read_scope(), infer(&pairs));
    let count = tokio::task::spawn_blocking(move || {
        let read = nrese_store::ReadContext::new(scope)
            .infer(infer)
            .on(pending.as_ref());
        store.count(&read, &pattern)
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
    .map_err(read_error)?;
    Ok(text(count.to_string()))
}

pub async fn contexts_get(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_query_read(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    state.ensure_serving()?;
    let rows = state
        .store()
        .contexts(&access.read_scope())
        .into_iter()
        .map(|graph| vec![Some(graph)])
        .collect();
    Ok(table(&headers, &["contextID"], rows))
}

pub async fn namespaces_get(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let rows = state
        .store()
        .namespaces()
        .all()
        .iter()
        .map(|(prefix, iri)| vec![literal(prefix.as_str()), literal(iri.as_str())])
        .collect();
    Ok(table(&headers, &["prefix", "namespace"], rows))
}

pub async fn namespaces_delete(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    state.store().namespaces().clear().map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn namespace_get(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path((id, prefix)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    match state.store().namespaces().get(&prefix) {
        Some(iri) => Ok(text(iri)),
        None => Err(ApiError::not_found(format!("no namespace '{prefix}'"))),
    }
}

pub async fn namespace_put(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path((id, prefix)): Path<(String, String)>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let iri = std::str::from_utf8(&body)
        .map_err(|_| ApiError::bad_request("the namespace must be UTF-8"))?
        .trim()
        .to_owned();
    if iri.is_empty() {
        return Err(ApiError::bad_request("the namespace is empty"));
    }
    state
        .store()
        .namespaces()
        .set(&prefix, &iri)
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn namespace_delete(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path((id, prefix)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    state
        .store()
        .namespaces()
        .remove(&prefix)
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn graph_store_get(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let state = state.for_repository(&id)?;
    graph_store::get_graph(state, authenticated, raw, headers).await
}

pub async fn graph_store_put(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let state = state.for_repository(&id)?;
    graph_store::put_graph(state, authenticated, raw, headers, body).await
}

pub async fn graph_store_post(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let state = state.for_repository(&id)?;
    graph_store::post_graph(state, authenticated, raw, headers, body).await
}

pub async fn graph_store_delete(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let state = state.for_repository(&id)?;
    graph_store::delete_graph(state, authenticated, raw).await
}

/// `path` as an absolute URL of this server as the request reached it (the `Host` header,
/// or a proxy's `X-Forwarded-Host` and `X-Forwarded-Proto`): RDF4J's client follows a new
/// transaction's `Location` as given and fails on a relative one ("Target host is not
/// specified"). Without a host, the path alone.
fn absolute(state: &AppState, headers: &HeaderMap, path: &str) -> String {
    if let Some(url) = state.public_url() {
        return format!("{}{path}", url.strip_suffix('/').unwrap_or(url));
    }
    let value = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let Some(host) = value("x-forwarded-host").or_else(|| value("host")) else {
        return path.to_owned();
    };
    let scheme = value("x-forwarded-proto").unwrap_or("http");
    format!("{scheme}://{host}{path}")
}

/// The isolation levels a transaction may ask for (RDF4J's `IsolationLevels`) and whether
/// this server's transactions meet each. Each of their reads sees the latest commit with
/// the transaction's own operations applied, one snapshot per read: SNAPSHOT_READ, and so
/// every weaker level. SNAPSHOT (one snapshot for the whole transaction) and SERIALIZABLE
/// (conflicting commits refused) they don't give; holding a revision is v1.6's.
const ISOLATION_LEVELS: [(&str, bool); 6] = [
    ("NONE", true),
    ("READ_UNCOMMITTED", true),
    ("READ_COMMITTED", true),
    ("SNAPSHOT_READ", true),
    ("SNAPSHOT", false),
    ("SERIALIZABLE", false),
];
/// Where a begin names its isolation level: RDF4J's client since 3.3 (a transaction setting,
/// in the form body), and the older parameter (graphdb.js, in the URL), whose value may carry
/// the Sesame namespace.
const ISOLATION_SETTING: &str =
    "transaction-setting__org.eclipse.rdf4j.common.transaction.IsolationLevel";
const ISOLATION_LEGACY: &str = "isolation-level";
const SESAME: &str = "http://www.openrdf.org/schema/sesame#";

/// Refuses a begin that names an isolation level this server's transactions don't meet, or
/// one RDF4J doesn't know, looking in the URL and a form body under either name, as RDF4J's
/// server does. The reason is plain text, which RDF4J's client shows as its exception's
/// message (its Workbench then leaves the level out of its list). A refused level is never
/// given weaker in silence; no level named means the server's own.
fn check_isolation(raw: &RawQuery, headers: &HeaderMap, body: &Bytes) -> Result<(), ApiError> {
    let mut named = pairs(raw)?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    if media_type_matches(content_type, "application/x-www-form-urlencoded") {
        named.extend(
            serde_urlencoded::from_bytes::<Vec<(String, String)>>(body)
                .map_err(|error| ApiError::bad_request_plain_text(error.to_string()))?,
        );
    }
    for (name, value) in named {
        let level = match name.as_str() {
            ISOLATION_SETTING => value.as_str(),
            ISOLATION_LEGACY => value.strip_prefix(SESAME).unwrap_or(value.as_str()),
            _ => continue,
        };
        match ISOLATION_LEVELS.iter().find(|(known, _)| *known == level) {
            Some((_, true)) => {}
            Some((known, false)) => {
                return Err(ApiError::bad_request_plain_text(format!(
                    "isolation level {known} isn't supported: a transaction here reads the \
                     latest commit with its own changes, one snapshot per read (SNAPSHOT_READ); \
                     ask for NONE, READ_UNCOMMITTED, READ_COMMITTED or SNAPSHOT_READ"
                )));
            }
            None => {
                return Err(ApiError::bad_request_plain_text(format!(
                    "unknown isolation level '{value}' in {name}; the levels are NONE, \
                     READ_UNCOMMITTED, READ_COMMITTED, SNAPSHOT_READ, SNAPSHOT and SERIALIZABLE"
                )));
            }
        }
    }
    Ok(())
}

pub async fn transaction_begin(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    raw: RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    check_isolation(&raw, &headers, &body)?;
    let access = guard::view(&state, &identity);
    let txid = state
        .store()
        .sessions()
        .begin(access.origin.as_deref())
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let location = absolute(
        &state,
        &headers,
        &format!("/repositories/{id}/transactions/{txid}"),
    );
    let mut response = StatusCode::CREATED.into_response();
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(&location).map_err(|error| ApiError::internal(error.to_string()))?,
    );
    Ok(response)
}

pub async fn transaction_action(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path((id, txid)): Path<(String, String)>,
    raw: RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    let pairs = pairs(&raw)?;
    let action = param(&pairs, "action")
        .unwrap_or_default()
        .to_ascii_uppercase();
    let store = state.store();
    let sessions = store.sessions();
    let owner = access.origin.as_deref();
    if !sessions.ping(&txid, owner) {
        return Err(ApiError::not_found(format!("no transaction '{txid}'")));
    }
    // A payload past the upload limit is refused before it is read.
    if matches!(action.as_str(), "ADD" | "DELETE" | "UPDATE") {
        state.policy().enforce_rdf_upload_bytes(body.len())?;
    }
    let ops = match action.as_str() {
        "ADD" => Some(vec![StatementOp::Add {
            data: payload(&headers, &body)?,
            contexts: contexts(&pairs)?,
        }]),
        "DELETE" => Some(removals(&pairs, &headers, &body)?),
        "UPDATE" => Some(vec![StatementOp::Update(update(
            &state.policy(),
            &raw,
            &headers,
            &body,
        )?)]),
        _ => None,
    };
    if let Some(ops) = ops {
        return match sessions.add(&txid, owner, ops) {
            Ok(true) => Ok(StatusCode::OK.into_response()),
            Ok(false) => Err(ApiError::not_found(format!("no transaction '{txid}'"))),
            Err(refused) => Err(sparql::map_query_error(&state.policy(), refused.into())),
        };
    }
    match action.as_str() {
        "COMMIT" => {
            let pending = sessions
                .take(&txid, owner)
                .ok_or_else(|| ApiError::not_found(format!("no transaction '{txid}'")))?;
            let headers = commit(&state, pending.ops, &access).await?;
            Ok((StatusCode::OK, headers).into_response())
        }
        "PING" => Ok(text(sessions.idle().as_millis().to_string())),
        // Reads see the transaction's changes (module docs).
        "QUERY" | "GET" | "SIZE" => {
            let pending = sessions
                .pending(&txid, owner)
                .map(|ops| StatementsRequest {
                    session: Some(txid.clone()),
                    ..StatementsRequest::new(ops)
                })
                .ok_or_else(|| ApiError::not_found(format!("no transaction '{txid}'")))?;
            match action.as_str() {
                "QUERY" => {
                    let mut operation = if body.is_empty() {
                        query_from_url(raw.0.as_deref())?
                    } else {
                        query_from_post(raw.0.as_deref(), headers.get(header::CONTENT_TYPE), &body)?
                    };
                    operation.restrict(&access);
                    let accept = accept_header_value(&headers);
                    sparql::execute_query_in(state, operation, accept, Some(pending)).await
                }
                "GET" => statements(state, raw, headers, Some(pending), &access).await,
                _ => count(state, raw, Some(pending), &access).await,
            }
        }
        other => Err(ApiError::bad_request(format!(
            "unknown transaction action '{other}'"
        ))),
    }
}

pub async fn transaction_rollback(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path((id, txid)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    // Authenticated first; the view is the repository's (workspaces are per repository).
    let identity = guard::enforce_update_write(&state, &authenticated).await?;
    let state = state.for_repository(&id)?;
    let access = guard::view(&state, &identity);
    match state
        .store()
        .sessions()
        .rollback(&txid, access.origin.as_deref())
    {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::not_found(format!("no transaction '{txid}'"))),
    }
}

/// A repository configuration's parse error: malformed RDF is the request's (400); anything
/// else as a query's is (memory refused: 503 or 413; the process's limit unread: 500).
fn configuration_error(
    policy: &crate::policy::PolicyConfig,
    error: nrese_store::StoreError,
) -> ApiError {
    match error.is_request_error() {
        true => ApiError::bad_request(format!("repository configuration: {error}")),
        false => sparql::map_query_error(policy, error),
    }
}

#[cfg(test)]
mod tests {
    use nrese_rdf::NamedNode;

    /// A repository configuration that doesn't parse is the request's (400); a refusal
    /// because the process's memory limit couldn't be read is the server's (500), never
    /// blamed on the configuration.
    #[test]
    fn a_configuration_refused_for_an_unread_limit_is_the_servers_error() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        let policy = crate::policy::PolicyConfig::default();
        let unread = nrese_store::StoreError::from(nrese_exec::BudgetExceeded {
            limit: 0,
            requested: 4096,
            used: 0,
            shared: true,
            unread: true,
            for_held: false,
            rows: None,
        });
        let status = |error| {
            super::configuration_error(&policy, error)
                .into_response()
                .status()
        };
        assert_eq!(status(unread), StatusCode::INTERNAL_SERVER_ERROR);
        // What `parse_configuration` returns for configuration RDF that doesn't parse.
        let malformed = nrese_store::parse_payload(
            nrese_store::GraphResultFormat::Turtle,
            None,
            b"<urn:a> <urn:b> .",
            &nrese_exec::Envelope::unlimited(),
        )
        .map(|_| ())
        .expect_err("malformed Turtle");
        assert!(
            matches!(malformed, nrese_store::StoreError::RdfParse(_)),
            "{malformed:?}"
        );
        assert_eq!(status(malformed), StatusCode::BAD_REQUEST);
    }

    use super::*;

    #[test]
    fn terms_as_in_n_triples() {
        assert_eq!(
            term("<http://example.com/a>").unwrap(),
            Term::from(NamedNode::new("http://example.com/a").unwrap())
        );
        assert_eq!(
            term("\"say \\\"hi\\\"\"@en").unwrap(),
            Term::from(Literal::new_language_tagged_literal("say \"hi\"", "en").unwrap())
        );
        assert_eq!(
            term("\"1\"^^<http://www.w3.org/2001/XMLSchema#int>").unwrap(),
            Term::from(Literal::new_typed_literal(
                "1",
                NamedNode::new("http://www.w3.org/2001/XMLSchema#int").unwrap()
            ))
        );
        assert_eq!(
            term("\"caf\\u00E9\"").unwrap(),
            Term::from(Literal::new_simple_literal("café"))
        );
        assert!(matches!(term("_:b1").unwrap(), Term::BlankNode(_)));
        assert!(term("plain").is_err());
        assert!(term("\"open").is_err());
        // A truncated or signed `\u` escape is refused, never read as another character
        // (a DELETE with it would remove a different statement).
        assert!(term("\"\\u12\"").is_err());
        assert!(term("\"\\u+041\"").is_err());
        assert!(term("<http://e/\\U0001F98>").is_err());
    }

    /// A term that isn't one N-Triples term (an unescaped quote inside a literal, a raw line
    /// break, a second term) is refused, never read as a different value: a DELETE pattern
    /// with it would remove other statements. Every row is checked; the failures are
    /// reported together.
    #[test]
    fn malformed_terms_are_refused_not_read_as_others() {
        let mut wrong = Vec::new();
        for text in [
            "\"a\"\"",
            "\"a\"b\"",
            "\"a\" \"b\"",
            "\"a\nb\"",
            "\"a\rb\"@en",
        ] {
            if let Ok(read) = term(text) {
                wrong.push(format!("{text:?} read as {read:?}"));
            }
        }
        // Guards: an escaped quote, surrounding spaces.
        for (text, value) in [("\"a\\\"b\"", "a\"b"), ("  \"a\"  ", "a")] {
            let expected = Term::from(Literal::new_simple_literal(value));
            if term(text).ok().as_ref() != Some(&expected) {
                wrong.push(format!("{text:?}: {:?}", term(text)));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn contexts_with_null() {
        let pairs = vec![
            ("context".to_owned(), "null".to_owned()),
            ("context".to_owned(), "<http://example.com/g>".to_owned()),
        ];
        let graphs = contexts(&pairs).unwrap();
        assert_eq!(graphs.len(), 2);
        assert_eq!(graphs[0], GraphName::DefaultGraph);
    }

    /// Spec: a namespace change stopped at the process's memory limit is the server being
    /// busy (503 with `Retry-After`), an unreadable memory its fault (500). The mapper alone:
    /// by reading, a namespace change runs no long operation that meets the limit.
    #[test]
    fn a_namespace_change_stopped_by_memory_is_busy_or_the_servers_fault() {
        use axum::http::{StatusCode, header};
        use axum::response::IntoResponse;
        let limit =
            super::store_error(nrese_store::StoreError::ProcessMemoryLimit { limit: 1 << 30 })
                .into_response();
        assert_eq!(limit.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(limit.headers().contains_key(header::RETRY_AFTER));
        let unread =
            super::store_error(nrese_store::StoreError::MemoryUnreadable { limit: 1 << 30 })
                .into_response();
        assert_eq!(unread.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
