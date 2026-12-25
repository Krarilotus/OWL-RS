use std::collections::BTreeSet;

use axum::http::HeaderMap;
use subtle::ConstantTimeEq;

use crate::auth::{AccessGrant, Authenticated, Identity, extract_bearer_token};
use crate::error::ApiError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticBearerConfig {
    pub read_token: Option<String>,
    pub admin_token: String,
}

pub fn authenticate(
    config: &StaticBearerConfig,
    headers: &HeaderMap,
) -> Result<Authenticated, ApiError> {
    let token = extract_bearer_token(headers)?;
    let grants = grants_for_token(config, token);
    let mut roles = BTreeSet::new();
    if grants.contains(&AccessGrant::Read) {
        roles.insert("reader".to_owned());
    }
    Ok(Authenticated {
        identity: Identity::from_grants(&grants, roles),
        // A token the configuration doesn't list is unknown, whatever a policy names.
        known: !grants.is_empty(),
        grants,
        refusal: "bearer token does not grant access to this endpoint",
    })
}

fn grants_for_token(config: &StaticBearerConfig, token: &str) -> BTreeSet<AccessGrant> {
    let mut grants = BTreeSet::new();
    if token_matches(&config.admin_token, token) {
        grants.insert(AccessGrant::Admin);
    }
    if config
        .read_token
        .as_deref()
        .is_some_and(|read_token| token_matches(read_token, token))
    {
        grants.insert(AccessGrant::Read);
    }
    grants
}

/// Compares in constant time, so the time taken doesn't tell how much of a guess is right.
/// Tokens of different lengths may return early: `subtle` treats the length as public.
fn token_matches(configured: &str, presented: &str) -> bool {
    configured.as_bytes().ct_eq(presented.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{StaticBearerConfig, grants_for_token};
    use crate::auth::AccessGrant;

    #[test]
    fn admin_token_maps_to_admin_grant() {
        let config = StaticBearerConfig {
            read_token: Some("reader".to_owned()),
            admin_token: "admin".to_owned(),
        };

        assert_eq!(
            grants_for_token(&config, "admin"),
            BTreeSet::from([AccessGrant::Admin])
        );
    }

    /// Only the exact configured token grants its access: a token that differs in its last byte,
    /// a prefix, a longer token with the right prefix and the empty token grant nothing, and with
    /// no read token configured no token grants Read.
    #[test]
    fn only_the_exact_configured_token_grants_access() {
        let config = StaticBearerConfig {
            read_token: Some("read-token-0123".to_owned()),
            admin_token: "admin-token-4567".to_owned(),
        };
        let admin = BTreeSet::from([AccessGrant::Admin]);
        let read = BTreeSet::from([AccessGrant::Read]);
        let none = BTreeSet::new();
        let cases = [
            ("admin-token-4567", &admin),
            ("read-token-0123", &read),
            ("admin-token-4568", &none),
            ("read-token-0124", &none),
            ("admin-token-456", &none),
            ("read-token-012", &none),
            ("admin-token-45678", &none),
            ("read-token-01234", &none),
            ("", &none),
        ];
        for (token, expected) in cases {
            assert_eq!(
                &grants_for_token(&config, token),
                expected,
                "token {token:?}"
            );
        }

        let without_read = StaticBearerConfig {
            read_token: None,
            admin_token: "admin-token-4567".to_owned(),
        };
        assert_eq!(grants_for_token(&without_read, "read-token-0123"), none);
        assert_eq!(grants_for_token(&without_read, ""), none);
        assert_eq!(grants_for_token(&without_read, "admin-token-4567"), admin);
    }
}
