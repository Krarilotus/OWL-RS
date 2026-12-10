use std::collections::BTreeSet;

use anyhow::{Context, Result};

use crate::auth::{
    AuthConfig, JwtBearerConfig, MtlsConfig, OidcIntrospectionConfig, StaticBearerConfig,
};

use super::settings;
use super::source::ConfigSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConfiguredAuthMode {
    None,
    BearerStatic,
    BearerJwt,
    Mtls,
    OidcIntrospection,
}

pub(super) fn parse_auth_config(source: &dyn ConfigSource) -> Result<AuthConfig> {
    match parse_auth_mode(settings::AUTH_MODE.raw(source).as_deref())? {
        ConfiguredAuthMode::None => Ok(AuthConfig::None),
        ConfiguredAuthMode::BearerStatic => Ok(AuthConfig::BearerStatic(StaticBearerConfig {
            read_token: settings::AUTH_READ_TOKEN.raw(source),
            admin_token: settings::AUTH_ADMIN_TOKEN.raw(source).with_context(|| {
                format!(
                    "{} is required in bearer-static mode",
                    settings::AUTH_ADMIN_TOKEN.env
                )
            })?,
        })),
        ConfiguredAuthMode::BearerJwt => Ok(AuthConfig::BearerJwt(JwtBearerConfig {
            shared_secret: settings::AUTH_JWT_SECRET.raw(source).with_context(|| {
                format!(
                    "{} is required in bearer-jwt mode",
                    settings::AUTH_JWT_SECRET.env
                )
            })?,
            issuer: settings::AUTH_JWT_ISSUER.raw(source),
            audience: settings::AUTH_JWT_AUDIENCE.raw(source),
            read_role: settings::AUTH_JWT_READ_ROLE.read_text(source),
            admin_role: settings::AUTH_JWT_ADMIN_ROLE.read_text(source),
            leeway_seconds: settings::AUTH_JWT_LEEWAY_SECS.read_u64(source)?,
        })),
        ConfiguredAuthMode::Mtls => Ok(AuthConfig::Mtls(MtlsConfig {
            subject_header: settings::AUTH_MTLS_SUBJECT_HEADER.read_text(source),
            read_subjects: settings::AUTH_MTLS_READ_SUBJECTS
                .read_list(source)
                .into_iter()
                .collect(),
            admin_subjects: {
                let admin_subjects: BTreeSet<String> = settings::AUTH_MTLS_ADMIN_SUBJECTS
                    .read_list(source)
                    .into_iter()
                    .collect();
                if admin_subjects.is_empty() {
                    anyhow::bail!(
                        "{} is required in mtls mode",
                        settings::AUTH_MTLS_ADMIN_SUBJECTS.env
                    );
                }
                admin_subjects
            },
            trusted_proxies: parse_ranges(source, settings::AUTH_MTLS_TRUSTED_PROXIES.env)?,
        })),
        ConfiguredAuthMode::OidcIntrospection => Ok(AuthConfig::OidcIntrospection(
            OidcIntrospectionConfig::new(
                settings::AUTH_OIDC_INTROSPECTION_URL
                    .raw(source)
                    .with_context(|| {
                        format!(
                            "{} is required in oidc-introspection mode",
                            settings::AUTH_OIDC_INTROSPECTION_URL.env
                        )
                    })?
                    .parse()
                    .with_context(|| {
                        format!(
                            "failed to parse {}",
                            settings::AUTH_OIDC_INTROSPECTION_URL.env
                        )
                    })?,
                settings::AUTH_OIDC_CLIENT_ID.raw(source),
                settings::AUTH_OIDC_CLIENT_SECRET.raw(source),
                settings::AUTH_OIDC_READ_ROLE.read_text(source),
                settings::AUTH_OIDC_ADMIN_ROLE.read_text(source),
                settings::AUTH_OIDC_TIMEOUT_MS.read_u64(source)?,
            )
            .context("failed to construct oidc introspection client")?,
        )),
    }
}

pub(super) fn parse_auth_mode(input: Option<&str>) -> Result<ConfiguredAuthMode> {
    match input
        .unwrap_or(settings::AUTH_MODE.default_str())
        .to_ascii_lowercase()
        .as_str()
    {
        "none" => Ok(ConfiguredAuthMode::None),
        "bearer-static" | "bearer_static" => Ok(ConfiguredAuthMode::BearerStatic),
        "bearer-jwt" | "bearer_jwt" => Ok(ConfiguredAuthMode::BearerJwt),
        "mtls" => Ok(ConfiguredAuthMode::Mtls),
        "oidc-introspection" | "oidc_introspection" => Ok(ConfiguredAuthMode::OidcIntrospection),
        other => anyhow::bail!("unsupported auth mode: {other}"),
    }
}

/// Addresses or ranges (comma- or semicolon-separated) from `name`; loopback by default.
pub(crate) fn parse_ranges(
    source: &dyn ConfigSource,
    name: &str,
) -> Result<Vec<crate::auth::peers::AddressRange>> {
    match source.get(name) {
        None => Ok(crate::auth::peers::AddressRange::loopback()),
        Some(list) => list
            .split([',', ';'])
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| entry.parse().map_err(anyhow::Error::msg))
            .collect::<anyhow::Result<Vec<_>>>()
            .with_context(|| name.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::auth::{AuthConfig, MtlsConfig, OidcIntrospectionConfig, StaticBearerConfig};
    use crate::config::source::KeyValueSource;

    use super::parse_auth_config;

    /// The settings `values` as the parser reads them (the process environment untouched).
    fn source(values: &[(&str, &str)]) -> KeyValueSource {
        let mut source = KeyValueSource::default();
        for (key, value) in values {
            source.insert(*key, *value);
        }
        source
    }

    /// Each mode without the setting it can't work without is refused, naming that setting.
    #[test]
    fn required_auth_settings() {
        for (mode, setting) in [
            ("bearer-static", "NRESE_AUTH_ADMIN_TOKEN"),
            ("bearer-jwt", "NRESE_AUTH_JWT_SECRET"),
            ("mtls", "NRESE_AUTH_MTLS_ADMIN_SUBJECTS"),
            ("oidc-introspection", "NRESE_AUTH_OIDC_INTROSPECTION_URL"),
        ] {
            let error = parse_auth_config(&source(&[("NRESE_AUTH_MODE", mode)]))
                .expect_err(mode)
                .to_string();
            assert_eq!(error, format!("{setting} is required in {mode} mode"));
        }
    }

    #[test]
    fn bearer_static_config_parses_explicit_tokens() {
        let source = source(&[
            ("NRESE_AUTH_MODE", "bearer-static"),
            ("NRESE_AUTH_READ_TOKEN", "reader"),
            ("NRESE_AUTH_ADMIN_TOKEN", "admin"),
        ]);

        assert_eq!(
            parse_auth_config(&source).expect("auth config"),
            AuthConfig::BearerStatic(StaticBearerConfig {
                read_token: Some("reader".to_owned()),
                admin_token: "admin".to_owned(),
            })
        );
    }

    #[test]
    fn mtls_config_parses_subject_mapping() {
        let source = source(&[
            ("NRESE_AUTH_MODE", "mtls"),
            ("NRESE_AUTH_MTLS_SUBJECT_HEADER", "x-ssl-client-s-dn"),
            (
                "NRESE_AUTH_MTLS_READ_SUBJECTS",
                "CN=reader-1,O=Test;CN=reader-2,O=Test",
            ),
            (
                "NRESE_AUTH_MTLS_ADMIN_SUBJECTS",
                "CN=admin-1,O=Test;CN=admin-2,O=Test",
            ),
        ]);

        assert_eq!(
            parse_auth_config(&source).expect("auth config"),
            AuthConfig::Mtls(MtlsConfig {
                subject_header: "x-ssl-client-s-dn".to_owned(),
                read_subjects: BTreeSet::from([
                    "CN=reader-1,O=Test".to_owned(),
                    "CN=reader-2,O=Test".to_owned()
                ]),
                admin_subjects: BTreeSet::from([
                    "CN=admin-1,O=Test".to_owned(),
                    "CN=admin-2,O=Test".to_owned()
                ]),
                trusted_proxies: crate::auth::peers::AddressRange::loopback(),
            })
        );
    }

    #[test]
    fn oidc_introspection_parses_explicit_config() {
        let source = source(&[
            ("NRESE_AUTH_MODE", "oidc-introspection"),
            (
                "NRESE_AUTH_OIDC_INTROSPECTION_URL",
                "http://127.0.0.1:43123/introspect",
            ),
            ("NRESE_AUTH_OIDC_CLIENT_ID", "nrese-client"),
            ("NRESE_AUTH_OIDC_CLIENT_SECRET", "secret"),
            ("NRESE_AUTH_OIDC_READ_ROLE", "nrese.read"),
            ("NRESE_AUTH_OIDC_ADMIN_ROLE", "nrese.admin"),
            ("NRESE_AUTH_OIDC_TIMEOUT_MS", "7000"),
        ]);

        assert_eq!(
            parse_auth_config(&source).expect("auth config"),
            AuthConfig::OidcIntrospection(
                OidcIntrospectionConfig::new(
                    "http://127.0.0.1:43123/introspect".parse().expect("url"),
                    Some("nrese-client".to_owned()),
                    Some("secret".to_owned()),
                    "nrese.read".to_owned(),
                    "nrese.admin".to_owned(),
                    7000,
                )
                .expect("oidc config"),
            )
        );
    }
}
