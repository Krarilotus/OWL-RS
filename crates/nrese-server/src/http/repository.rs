//! The repository a request is for ([ADR-0007](../../../../docs/adr/0007-one-engine-api.md)):
//! the `{id}` of the route's path, or the default repository where the route has none.
//! Handlers take [`Repository`] instead of the server's state, so one handler serves a
//! capability for the default repository (`/dataset/…`) and for every repository
//! (`/api/v1/repositories/{id}/…`, and the graph store of RDF4J's `/repositories/{id}/…`).

use std::collections::HashMap;

use axum::extract::rejection::PathRejection;
use axum::extract::{FromRequestParts, Path};
use axum::http::request::Parts;

use crate::error::ApiError;
use crate::state::AppState;

/// The server's state as the request's repository sees it ([`AppState::for_repository`]).
pub struct Repository(pub AppState);

impl FromRequestParts<AppState> for Repository {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let id = match Path::<HashMap<String, String>>::from_request_parts(parts, state).await {
            // Only parameters read without an `id` mean the default repository: the router
            // gives a route without parameters an empty list, so none at all is a fault here.
            Ok(Path(mut params)) => params.remove("id"),
            Err(PathRejection::MissingPathParams(_)) => {
                return Err(ApiError::internal("the route has no path parameters"));
            }
            Err(rejection) => return Err(ApiError::bad_request(rejection.body_text())),
        };
        match id {
            None => Ok(Self(state.clone())),
            Some(id) => state.for_repository(&id).map(Self),
        }
    }
}
