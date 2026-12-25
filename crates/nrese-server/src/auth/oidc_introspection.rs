use axum::http::HeaderMap;
use reqwest::Url;
use serde::Deserialize;

use crate::auth::grants::{StringOrMany, grants_from_claim_parts};
use crate::auth::{Authenticated, Identity, extract_bearer_token};
use crate::error::ApiError;

/// Defaults for `auth.oidc_introspection.*`, shared with `config::settings`.
pub const DEFAULT_READ_ROLE: &str = "nrese.read";
pub const DEFAULT_ADMIN_ROLE: &str = "nrese.admin";
pub const DEFAULT_TIMEOUT_MILLIS: u64 = 5_000;

#[derive(Debug, Clone)]
pub struct OidcIntrospectionConfig {
    pub introspection_url: Url,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub read_role: String,
    pub admin_role: String,
    pub timeout_millis: u64,
    client: reqwest::Client,
}

impl OidcIntrospectionConfig {
    pub fn new(
        introspection_url: Url,
        client_id: Option<String>,
        client_secret: Option<String>,
        read_role: String,
        admin_role: String,
        timeout_millis: u64,
    ) -> Result<Self, reqwest::Error> {
        // No redirects: the presented token travels in the form body (and the client's
        // credentials in Basic), and a 307/308 would repeat both to wherever it points.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(timeout_millis))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;

        Ok(Self {
            introspection_url,
            client_id,
            client_secret,
            read_role,
            admin_role,
            timeout_millis,
            client,
        })
    }
}

impl PartialEq for OidcIntrospectionConfig {
    fn eq(&self, other: &Self) -> bool {
        self.introspection_url == other.introspection_url
            && self.client_id == other.client_id
            && self.client_secret == other.client_secret
            && self.read_role == other.read_role
            && self.admin_role == other.admin_role
            && self.timeout_millis == other.timeout_millis
    }
}

impl Eq for OidcIntrospectionConfig {}

#[derive(Debug, Deserialize)]
struct IntrospectionResponse {
    active: bool,
    sub: Option<String>,
    username: Option<String>,
    scope: Option<String>,
    scp: Option<StringOrMany>,
    role: Option<String>,
    roles: Option<StringOrMany>,
}

pub async fn authenticate(
    config: &OidcIntrospectionConfig,
    headers: &HeaderMap,
) -> Result<Authenticated, ApiError> {
    let token = extract_bearer_token(headers)?;
    let response = introspect_token(config, token).await?;
    if !response.active {
        return Err(ApiError::unauthorized(
            "introspection endpoint marked bearer token as inactive",
        ));
    }

    let grants = grants_from_claim_parts(
        &config.read_role,
        &config.admin_role,
        response.scope.as_deref(),
        response.scp.as_ref(),
        response.role.as_deref(),
        response.roles.as_ref(),
    );

    let roles = super::grants::role_names_from_claim_parts(
        response.scope.as_deref(),
        response.scp.as_ref(),
        response.role.as_deref(),
        response.roles.as_ref(),
    );
    Ok(Authenticated {
        identity: Identity::from_grants(&grants, roles)
            .with_user(response.sub.as_deref().or(response.username.as_deref())),
        grants,
        // An active token is authenticated; its roles may get rights from the access policy.
        known: true,
        refusal: "bearer token does not grant access to this endpoint",
    })
}

async fn introspect_token(
    config: &OidcIntrospectionConfig,
    token: &str,
) -> Result<IntrospectionResponse, ApiError> {
    let mut request = config
        .client
        .post(config.introspection_url.clone())
        .form(&[("token", token), ("token_type_hint", "access_token")]);

    if let Some(client_id) = &config.client_id {
        request = request.basic_auth(client_id, config.client_secret.as_ref());
    }

    let response = request
        .send()
        .await
        .map_err(|error| ApiError::unauthorized(format!("token introspection failed: {error}")))?;

    if !response.status().is_success() {
        return Err(ApiError::unauthorized(format!(
            "token introspection returned {}",
            response.status()
        )));
    }

    response
        .json::<IntrospectionResponse>()
        .await
        .map_err(|error| ApiError::unauthorized(format!("invalid introspection response: {error}")))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;

    use super::*;

    /// An introspection endpoint that redirects elsewhere doesn't get the presented token
    /// sent there: the client follows no redirect, and the token is refused.
    #[tokio::test]
    async fn a_redirect_does_not_take_the_token_elsewhere() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let elsewhere = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = format!("http://{}/", elsewhere.local_addr().unwrap());
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            let app = axum::Router::new().fallback(move |body: String| {
                let record = Arc::clone(&record);
                async move {
                    record.lock().unwrap().push(body);
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            });
            axum::serve(elsewhere, app).await.unwrap();
        });
        let endpoint = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/introspect",
            endpoint.local_addr().unwrap()
        ))
        .unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let target = target.clone();
                async move {
                    (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, target)]).into_response()
                }
            });
            axum::serve(endpoint, app).await.unwrap();
        });
        let config = OidcIntrospectionConfig::new(
            url,
            Some("nrese".to_owned()),
            Some("client-secret".to_owned()),
            "nrese.read".to_owned(),
            "nrese.admin".to_owned(),
            5_000,
        )
        .unwrap();
        let outcome = introspect_token(&config, "presented-token").await;
        assert!(outcome.is_err());
        assert!(
            seen.lock().unwrap().is_empty(),
            "{:?}",
            seen.lock().unwrap()
        );
    }
}
