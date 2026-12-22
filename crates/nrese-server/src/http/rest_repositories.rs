//! GraphDB's repository calls, as GraphDB's clients send them to set up a repository:
//!
//! | Path | What |
//! |---|---|
//! | `GET /rest/repositories` | every repository of the catalogue, as JSON (the list RDF4J's `GET /repositories` gives) |
//! | `GET /rest/repositories/{id}` | one of them; 404 for any other id |
//! | `POST /rest/repositories` | a repository created from the configuration in the multipart part `config` |
//!
//! Nothing else of that API is served: another method on these paths, or another `/rest/`
//! path, is 404. A creation takes no location and no file from the request (no `location`,
//! no ruleset file, the part's filename unread), reads its `config` part within
//! [`CONFIG_BOUND`] and no other part, is an administrator's, and is guarded against
//! requests a browser marks as coming from another site ([`super::cross_site`]).

use axum::Json;
use axum::extract::multipart::{MultipartError, MultipartRejection};
use axum::extract::{Multipart, Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use nrese_store::GraphResultFormat;
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::http::guard;
use crate::http::media::{header_value_str, media_type_matches};
use crate::http::rdf_payload::parse_graph_content_format;
use crate::http::repository_list::{Entry, entries};
use crate::repositories::CatalogError;
use crate::repository_config::{RulesetFile, from_config, repository_id};
use crate::state::AppState;

/// What a `config` part may hold: a repository configuration is kilobytes.
pub(crate) const CONFIG_BOUND: usize = 1 << 20;
/// What a creation's whole body may hold: its `config` part and the multipart framing.
pub(crate) const BODY_BOUND: usize = CONFIG_BOUND + 64 * 1024;
/// GraphDB's header naming another server's repository.
const LOCATION_HEADER: &str = "x-graphdb-repository-location";

/// A repository as GraphDB's list writes it. `readable` and `writable` describe the
/// repository, not the requester's rights; `type` is this server's own name.
fn object(state: &AppState, headers: &HeaderMap, entry: Entry) -> Value {
    let uri = super::rdf4j::absolute(state, headers, &format!("/repositories/{}", entry.id));
    json!({
        "id": entry.id,
        "title": entry.title,
        "uri": uri,
        "type": "nrese",
        "sesameType": "nrese",
        "location": "",
        "readable": entry.readable,
        "writable": entry.writable,
        "local": true,
    })
}

/// `GET /rest/repositories`.
pub async fn list(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<Value>>, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    let objects = entries(&state)
        .into_iter()
        .map(|entry| object(&state, &headers, entry))
        .collect();
    Ok(Json(objects))
}

/// `GET /rest/repositories/{id}`.
pub async fn get(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    guard::enforce_query_read(&state, &authenticated).await?;
    let entry = entries(&state)
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| ApiError::not_found(format!("no repository '{id}'")))?;
    Ok(Json(object(&state, &headers, entry)))
}

/// `POST /rest/repositories`: 201 with the repository's `Location`; 409 only where an open
/// repository has exactly its id, 503 for any other id taken (the server's state, which
/// time or an operator resolves, never read as created).
pub async fn create(
    authenticated: crate::auth::Authenticated,
    State(state): State<AppState>,
    raw: RawQuery,
    headers: HeaderMap,
    multipart: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    guard::enforce_admin_write(&state, &authenticated).await?;
    let located = super::rdf4j::pairs(&raw)?
        .iter()
        .any(|(name, _)| name == "location");
    if located || headers.contains_key(LOCATION_HEADER) {
        return Err(ApiError::bad_request(
            "a repository is created on this server only: no location",
        ));
    }
    if !media_type_matches(
        header_value_str(headers.get(header::CONTENT_TYPE)),
        "multipart/form-data",
    ) {
        return Err(ApiError::unsupported_media_type(
            "the configuration is sent as multipart/form-data, in a part named config",
        ));
    }
    let mut multipart =
        multipart.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;
    let (format, config) = config_part(&mut multipart).await?;
    let quads = state
        .repositories()
        .parse_configuration(format, &config)
        .map_err(|error| super::rdf4j::configuration_error(&state.policy(), error))?;
    let id = repository_id(&quads)
        .ok_or_else(|| ApiError::bad_request("the configuration names no rep:repositoryID"))?
        .to_owned();
    let settings = from_config(&id, &quads, RulesetFile::Refuse).map_err(ApiError::bad_request)?;
    let location = HeaderValue::from_str(&format!("/rest/repositories/{id}"))
        .map_err(|_| ApiError::bad_request(format!("'{id}' can't name a repository")))?;
    let catalog = state.clone();
    let created = tokio::task::spawn_blocking(move || catalog.repositories().create(&id, settings))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    match created {
        Ok(()) => Ok((StatusCode::CREATED, [(header::LOCATION, location)]).into_response()),
        Err(CatalogError::Exists(message)) => Err(ApiError::conflict(message)),
        Err(CatalogError::Conflict(message)) => Err(ApiError::unavailable(message)),
        Err(error) => Err(error.into()),
    }
}

/// The one `config` part of a creation, read within [`CONFIG_BOUND`], and the RDF format it
/// is in: Turtle untyped or as `application/octet-stream` (what a form's file upload sends),
/// else its type's. Any other part, or a second `config`, is refused at its headers, its
/// content unread.
async fn config_part(multipart: &mut Multipart) -> Result<(GraphResultFormat, Vec<u8>), ApiError> {
    let mut config = None;
    while let Some(mut field) = multipart.next_field().await.map_err(multipart_error)? {
        match field.name() {
            Some("config") if config.is_none() => {}
            Some("config") => return Err(ApiError::bad_request("a second config part")),
            other => {
                return Err(ApiError::bad_request(format!(
                    "a part named '{}': a creation reads one part, config",
                    other.unwrap_or_default()
                )));
            }
        }
        let format = match field.content_type() {
            None => GraphResultFormat::Turtle,
            Some(typed) if media_type_matches(Some(typed), "application/octet-stream") => {
                GraphResultFormat::Turtle
            }
            typed => parse_graph_content_format(typed)?,
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
            if bytes.len() + chunk.len() > CONFIG_BOUND {
                return Err(ApiError::payload_too_large(format!(
                    "the config part is larger than {CONFIG_BOUND} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        config = Some((format, bytes));
    }
    config.ok_or_else(|| ApiError::bad_request("no part named config"))
}

/// A multipart body that can't be read: past the route's body limit 413, else 400.
fn multipart_error(error: MultipartError) -> ApiError {
    match error.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::payload_too_large(error.body_text()),
        _ => ApiError::bad_request(error.body_text()),
    }
}

/// What the method routers of these paths answer to any other method: what any other
/// `/rest/` path answers.
pub async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}
