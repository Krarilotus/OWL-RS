use std::time::Duration;

use anyhow::{Context, Result};

use crate::policy::{
    PolicyConfig, RateLimitConfig, RequestLimits, RequestTimeouts, SparqlParseErrorProfile,
};

use super::auth_env::parse_auth_config;
use super::settings;
use super::source::ConfigSource;

pub(super) fn parse_policy_config(
    source: &dyn ConfigSource,
    machine: nrese_exec::memory::Reading,
) -> Result<PolicyConfig> {
    Ok(PolicyConfig {
        auth: parse_auth_config(source)?,
        limits: RequestLimits {
            max_query_bytes: settings::MAX_QUERY_BYTES.read_bytes(source)?,
            max_query_memory_bytes: settings::MAX_QUERY_MEMORY_BYTES
                .read_memory_limit(source, machine)? as usize,
            max_update_bytes: settings::MAX_UPDATE_BYTES.read_bytes(source)?,
            max_rdf_upload_bytes: settings::MAX_RDF_UPLOAD_BYTES.read_bytes(source)?,
        },
        rate_limits: RateLimitConfig {
            window: Duration::from_secs(settings::RATE_LIMIT_WINDOW_SECS.read_u64(source)?),
            read_requests_per_window: settings::READ_REQUESTS_PER_WINDOW.read_usize(source)?,
            write_requests_per_window: settings::WRITE_REQUESTS_PER_WINDOW.read_usize(source)?,
            admin_requests_per_window: settings::ADMIN_REQUESTS_PER_WINDOW.read_usize(source)?,
        },
        timeouts: RequestTimeouts {
            query: Duration::from_millis(settings::QUERY_TIMEOUT_MS.read_duration_ms(source)?),
            update: Duration::from_millis(settings::UPDATE_TIMEOUT_MS.read_duration_ms(source)?),
            graph_read: Duration::from_millis(
                settings::GRAPH_READ_TIMEOUT_MS.read_duration_ms(source)?,
            ),
            graph_write: Duration::from_millis(
                settings::GRAPH_WRITE_TIMEOUT_MS.read_duration_ms(source)?,
            ),
        },
        sparql_parse_error_profile: parse_sparql_parse_error_profile(
            settings::SPARQL_PARSE_ERROR_PROFILE.raw(source).as_deref(),
        )?,
        expose_operator_ui: settings::ENABLE_OPERATOR_UI.read_bool(source)?,
        expose_metrics: settings::ENABLE_METRICS.read_bool(source)?,
        access: match settings::ACCESS_POLICY.read_optional_trimmed(source) {
            None => None,
            Some(path) => Some(std::sync::Arc::new(
                crate::access::load(std::path::Path::new(&path))
                    .with_context(|| settings::ACCESS_POLICY.env)?,
            )),
        },
        workspace_base: settings::WORKSPACE_BASE
            .read_optional_trimmed(source)
            .unwrap_or_else(|| settings::WORKSPACE_BASE.default_str().to_owned()),
        local_logins: settings::LOCAL_LOGINS.read_bool(source)?,
        trusted_proxies: super::auth_env::parse_ranges(source, settings::AUTH_TRUSTED_PROXIES.env)?,
        import_directory: settings::IMPORT_DIR
            .read_optional_trimmed(source)
            .map(std::path::PathBuf::from),
    })
}

fn parse_sparql_parse_error_profile(value: Option<&str>) -> Result<SparqlParseErrorProfile> {
    match value.unwrap_or(settings::SPARQL_PARSE_ERROR_PROFILE.default_str()) {
        "problem-json" => Ok(SparqlParseErrorProfile::ProblemJson),
        "plain-text" | "fuseki-plain-text" => Ok(SparqlParseErrorProfile::PlainText),
        other => anyhow::bail!("invalid SPARQL parse error profile: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use crate::config::source::KeyValueSource;
    use crate::policy::SparqlParseErrorProfile;

    use super::parse_policy_config;

    #[test]
    fn parses_plain_text_sparql_parse_error_profile() {
        let mut source = KeyValueSource::default();
        source.insert("NRESE_SPARQL_PARSE_ERROR_PROFILE", "plain-text");

        let policy = parse_policy_config(&source, Ok(16 << 30)).expect("policy");

        assert_eq!(
            policy.sparql_parse_error_profile,
            SparqlParseErrorProfile::PlainText
        );
    }
}
