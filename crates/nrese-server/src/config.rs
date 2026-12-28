use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use crate::ai::AiConfig;
use anyhow::{Context, Result};
use nrese_reasoner::ReasonerConfig;
use nrese_store::StoreConfig;

use crate::policy::PolicyConfig;
use crate::runtime_posture::{DeploymentPosture, validate_configuration};

mod ai_env;
mod auth_env;
mod cli;
#[cfg(test)]
mod defaults_tests;
mod env_names;
mod env_values;
mod file_config;
#[cfg(test)]
mod percent_budget_tests;
#[cfg(test)]
mod pinning_tests;
mod policy_env;
mod reasoner_env;
mod replication_env;
pub mod settings;
mod source;
mod store_env;
pub mod units;

pub use cli::{
    CliCommand, CliConfig, ConvertCommand, LoadCommand, PrintQueryCommand, QueryCommand,
};

use ai_env::parse_ai_config;
use env_names as names;
use file_config::load_file_source;
use policy_env::parse_policy_config;
use reasoner_env::parse_reasoner_config;
use source::{ConfigSource, KeyValueSource, LayeredSource, ProcessEnv};
use store_env::parse_store_config;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub bind_address: SocketAddr,
    /// The externally reachable server URL, including a reverse proxy's path prefix.
    pub public_url: Option<String>,
    pub deployment_posture: DeploymentPosture,
    pub store: StoreConfig,
    pub reasoner: ReasonerConfig,
    pub policy: PolicyConfig,
    pub ai: AiConfig,
    pub replication: crate::replication::ReplicationConfig,
}

impl ServerConfig {
    /// Installs the process's memory limit, once at startup, before opening stores. Refuses
    /// one it can't enforce ([`nrese_store::ProcessMemory::resolve`]): the server doesn't
    /// start with a limit it would ignore.
    pub fn install_process_memory_policy(&self) -> Result<()> {
        let limit = self.store.process_memory_bytes.resolve().map_err(|error| {
            anyhow::anyhow!(
                "budgets.process_memory ({}) can't be installed: {error}",
                settings::PROCESS_MEMORY_BYTES.env
            )
        })?;
        nrese_exec::memory::set_process_limit(limit);
        Ok(())
    }

    /// Sets the process's index encoding, vocabulary, huge pages and reasoning release from
    /// the configuration, once at startup, before opening stores: no store opened later (the
    /// system store, a draft check's) changes them (D16-489). Refuses to start if a store
    /// opened earlier set other values.
    pub fn install_process_settings(&self) -> Result<()> {
        let configured = nrese_store::ProcessSettings::of(&self.store);
        let in_effect = nrese_store::apply_process_settings(&self.store);
        anyhow::ensure!(
            in_effect == configured,
            "a store opened before the configuration was installed set the process's settings \
             ({in_effect:?}, configured {configured:?})"
        );
        Ok(())
    }

    /// The effective settings, one `key = value` per line, for `check-config`. Credentials
    /// are never printed: authentication and AI show their mode and provider only.
    pub fn summary(&self) -> String {
        let limits = &self.policy.limits;
        let timeouts = &self.policy.timeouts;
        let rates = &self.policy.rate_limits;
        let store = &self.store;
        // 0 switches a memory budget off.
        let size = |bytes: usize| match bytes {
            0 => "unlimited".to_owned(),
            bytes => units::format_size(bytes as u64),
        };
        let lines = [
            ("server.bind_address", self.bind_address.to_string()),
            (
                "server.public_url",
                self.public_url
                    .clone()
                    .unwrap_or_else(|| "(none)".to_owned()),
            ),
            (
                "server.deployment_posture",
                self.deployment_posture.as_str().to_owned(),
            ),
            ("store.mode", format!("{:?}", store.mode)),
            (
                "replication.mode",
                self.replication.mode.as_str().to_owned(),
            ),
            ("store.data_dir", store.data_dir.display().to_string()),
            ("store.verify_on_open", store.verify_on_open.to_string()),
            ("store.map_checkpoints", store.map_checkpoints.to_string()),
            ("store.wal_archive", store.wal_archive.to_string()),
            ("store.wal_damage", store.wal_damage.as_str().to_owned()),
            (
                "store.index_encoding",
                store.index_encoding.as_str().to_owned(),
            ),
            ("store.vocabulary", store.vocabulary.as_str().to_owned()),
            (
                "store.invalid_statements",
                store.invalid_statements.name().to_owned(),
            ),
            (
                "store.quarantine_context_bytes",
                // 0 keeps none.
                units::format_size(store.quarantine_context_bytes),
            ),
            (
                "store.quarantine_text_bytes",
                units::format_size(store.quarantine_text_bytes),
            ),
            (
                "store.ontology_path",
                store
                    .ontology_path
                    .as_ref()
                    .map_or("(none)".to_owned(), |p| p.display().to_string()),
            ),
            (
                "store.default_graph",
                if store.union_default_graph {
                    "union"
                } else {
                    "default"
                }
                .to_owned(),
            ),
            (
                "federation.allow",
                if store.federation.enabled() {
                    store.federation.allow.join(", ")
                } else {
                    "(none: SERVICE is off)".to_owned()
                },
            ),
            ("shacl.shapes_graph", store.shapes_graph.clone()),
            ("gates.undecided", store.gates_undecided.as_str().to_owned()),
            ("shacl.gate", format!("{:?}", store.shacl_gate)),
            ("reasoner.mode", self.reasoner.mode().as_str().to_owned()),
            (
                "reasoner.rules",
                self.reasoner
                    .rules
                    .as_ref()
                    .map_or_else(|| "(none)".to_owned(), |rules| rules.name().to_owned()),
            ),
            (
                "reasoner.unnamed_classes",
                if store.hide_unnamed_classes {
                    "skip"
                } else {
                    "derive"
                }
                .to_owned(),
            ),
            (
                "reasoner.ql_rewriting",
                store.ql_rewriting.name().to_owned(),
            ),
            ("reasoner.ql_hub_degree", store.ql_hub_degree.to_string()),
            ("reasoner.support_sets", store.support_sets.to_string()),
            (
                "rdf.max_triple_term_depth",
                store.max_triple_term_depth.to_string(),
            ),
            (
                "reasoner.semantics",
                store
                    .reasoning_semantics(&self.reasoner)
                    .unwrap_or_else(|| "(none)".to_owned()),
            ),
            ("policy.auth.mode", self.policy.auth.mode_name().to_owned()),
            ("budgets.query_memory", size(limits.max_query_memory_bytes)),
            (
                "budgets.total_query_memory",
                size(store.total_query_memory_bytes),
            ),
            (
                "budgets.bulk_load_memory",
                size(store.bulk_load_memory_bytes as usize),
            ),
            (
                "budgets.compaction_memory",
                size(store.compaction_memory_bytes as usize),
            ),
            ("budgets.query_timeout", format!("{:?}", timeouts.query)),
            ("budgets.update_timeout", format!("{:?}", timeouts.update)),
            (
                "budgets.graph_read_timeout",
                format!("{:?}", timeouts.graph_read),
            ),
            (
                "budgets.graph_write_timeout",
                format!("{:?}", timeouts.graph_write),
            ),
            ("budgets.query_text", size(limits.max_query_bytes)),
            ("budgets.pattern_text", size(store.pattern_limits.text)),
            (
                "budgets.pattern_work",
                store.pattern_limits.work.to_string(),
            ),
            ("budgets.update_size", size(limits.max_update_bytes)),
            ("budgets.upload_size", size(limits.max_rdf_upload_bytes)),
            ("budgets.result_cache", size(store.query_cache_bytes)),
            ("policy.rate_limits.window", format!("{:?}", rates.window)),
            (
                "policy.rate_limits.read_requests_per_window",
                rates.read_requests_per_window.to_string(),
            ),
            (
                "policy.rate_limits.write_requests_per_window",
                rates.write_requests_per_window.to_string(),
            ),
            (
                "policy.rate_limits.admin_requests_per_window",
                rates.admin_requests_per_window.to_string(),
            ),
            ("ai.enabled", self.ai.enabled.to_string()),
            ("ai.provider", self.ai.provider.provider_name().to_owned()),
            ("ai.model", self.ai.model.clone()),
        ];
        lines
            .iter()
            .map(|(key, value)| format!("{key} = {value}\n"))
            .collect()
    }

    pub fn from_env() -> Result<Self> {
        Self::load(None)
    }

    pub fn load(config_path: Option<&Path>) -> Result<Self> {
        Self::load_with(config_path, &[])
    }

    /// The configuration from the file, the environment and `overrides` (the command
    /// line's `--set key=value`), each over the one before ([`settings`]).
    pub fn load_with(config_path: Option<&Path>, overrides: &[(String, String)]) -> Result<Self> {
        Self::load_from(config_path, ProcessEnv, overrides)
    }

    /// [`Self::load_with`] with `env` as the environment.
    fn load_from(
        config_path: Option<&Path>,
        env: impl ConfigSource,
        overrides: &[(String, String)],
    ) -> Result<Self> {
        let file_source = match resolve_config_path(config_path, &env) {
            Some(path) => load_file_source(&path)?,
            None => KeyValueSource::default(),
        };
        let source = LayeredSource::new(
            LayeredSource::new(file_source, env),
            settings::from_overrides(overrides)?,
        );
        Self::from_source(&source)
    }

    /// The configuration from the file at `path` and `overrides` alone, whatever the
    /// process environment holds.
    #[cfg(test)]
    fn load_isolated(path: &Path, overrides: &[(String, String)]) -> Result<Self> {
        Self::load_from(Some(path), KeyValueSource::default(), overrides)
    }

    fn from_source(source: &dyn ConfigSource) -> Result<Self> {
        let bind_address_raw = settings::BIND_ADDR.read_text(source);
        let bind_address = bind_address_raw
            .parse()
            .context("failed to parse bind address")?;
        let deployment_posture = parse_deployment_posture(source)?;
        // Resolve all memory shares against one reading of the process's capacity.
        let machine = units::machine_memory_bytes();
        let mut store = parse_store_config(source, machine)?;
        let reasoner = parse_reasoner_config(source)?;
        let policy = parse_policy_config(source, machine)?;
        let ai = parse_ai_config(source)?;
        let replication = replication_env::parse_replication_config(source)?;
        store.replica = replication.mode == crate::replication::ReplicationMode::Replica;
        if replication.mode != crate::replication::ReplicationMode::Off
            && store.mode != nrese_store::StoreMode::OnDisk
        {
            anyhow::bail!("replication needs an on-disk store (store.mode = \"on-disk\")");
        }

        validate_configuration(deployment_posture, store.mode, &policy)
            .map_err(anyhow::Error::msg)?;

        Ok(Self {
            bind_address,
            public_url: settings::PUBLIC_URL
                .raw(source)
                .map(parse_public_url)
                .transpose()?,
            deployment_posture,
            store,
            reasoner,
            policy,
            ai,
            replication,
        })
    }
}

/// Validates the external base before it can enter logs or response headers.
fn parse_public_url(value: String) -> Result<String> {
    let invalid = "server.public_url must be an absolute HTTP(S) base URL without userinfo, controls, query or fragment";
    let url = reqwest::Url::parse(&value).map_err(|_| anyhow::anyhow!(invalid))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && !value.chars().any(char::is_control)
            && url.query().is_none()
            && url.fragment().is_none(),
        invalid
    );
    Ok(url.to_string())
}

fn parse_deployment_posture(source: &dyn ConfigSource) -> Result<DeploymentPosture> {
    if settings::DEPLOYMENT_POSTURE
        .raw(source)
        .is_none_or(|value| value.trim().is_empty())
    {
        return Ok(DeploymentPosture::OpenWorkbench);
    }
    settings::DEPLOYMENT_POSTURE.read_choice_with_aliases(
        source,
        &[
            DeploymentPosture::OpenWorkbench,
            DeploymentPosture::ReadOnlyDemo,
            DeploymentPosture::InternalAuthenticated,
            DeploymentPosture::ReplacementGrade,
        ],
        &[
            ("open_workbench", DeploymentPosture::OpenWorkbench),
            ("development", DeploymentPosture::OpenWorkbench),
            ("dev", DeploymentPosture::OpenWorkbench),
            ("read_only_demo", DeploymentPosture::ReadOnlyDemo),
            ("readonlydemo", DeploymentPosture::ReadOnlyDemo),
            ("demo", DeploymentPosture::ReadOnlyDemo),
            (
                "internal_authenticated",
                DeploymentPosture::InternalAuthenticated,
            ),
            ("internal", DeploymentPosture::InternalAuthenticated),
            ("replacement_grade", DeploymentPosture::ReplacementGrade),
            ("replacement", DeploymentPosture::ReplacementGrade),
        ],
    )
}

fn resolve_config_path(
    explicit_path: Option<&Path>,
    env_source: &dyn ConfigSource,
) -> Option<PathBuf> {
    explicit_path
        .map(Path::to_path_buf)
        .or_else(|| env_source.get(names::CONFIG_PATH).map(PathBuf::from))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use nrese_reasoner::ReasoningMode;
    use tempfile::tempdir;

    use super::source::KeyValueSource;
    use super::{CliConfig, DeploymentPosture, ServerConfig, env_names as names};

    /// An environment of `values` alone (the process environment untouched).
    fn env(values: &[(&str, &str)]) -> KeyValueSource {
        let mut source = KeyValueSource::default();
        for (key, value) in values {
            source.insert(*key, *value);
        }
        source
    }

    /// Spec (docs/ops/http-api.md, docs/design/shacl.md, docs/ops/config-reference.md):
    /// the SHACL refusal limit takes a count or an unlimited value from the file or env.
    #[test]
    fn shacl_refusal_limit_accepts_counts_zero_and_unlimited() {
        for (value, toml_value, expected) in [
            ("3", "3", Some(3)),
            ("0", "0", None),
            ("unlimited", "\"unlimited\"", None),
        ] {
            let document = format!("[shacl]\nreject_results = {toml_value}")
                .parse::<toml::Table>()
                .expect("setting");
            let file = super::settings::from_file(&document).expect("recognised setting");
            let environment = env(&[("NRESE_SHACL_REJECT_RESULTS", value)]);
            for source in [&file, &environment] {
                let config = ServerConfig::from_source(source).expect("server config");
                assert_eq!(config.store.shacl_reject_results, expected, "{value}");
            }
        }
    }

    /// Spec: docs/ops/config-reference.md, `store.quarantine_context_bytes` and
    /// `store.quarantine_text_bytes`: a size, `0` for none, from the file or the environment;
    /// `check-config` shows the value in effect.
    #[test]
    fn the_quarantines_bounds_are_read_and_shown_as_set() {
        for (value, bytes, shown) in [
            ("0", 0, "0 B"),
            ("1MiB", 1 << 20, "1 MiB"),
            ("4GiB", 4 << 30, "4 GiB"),
        ] {
            // The other one stays at its default.
            for (key, name, expected) in [
                (
                    "quarantine_context_bytes",
                    "NRESE_QUARANTINE_CONTEXT_BYTES",
                    (bytes, 1 << 20),
                ),
                (
                    "quarantine_text_bytes",
                    "NRESE_QUARANTINE_TEXT_BYTES",
                    (256 << 20, bytes),
                ),
            ] {
                let document = format!("[store]\n{key} = \"{value}\"")
                    .parse::<toml::Table>()
                    .expect("setting");
                let file = super::settings::from_file(&document).expect("recognised setting");
                let environment = env(&[(name, value)]);
                for source in [&file, &environment] {
                    let config = ServerConfig::from_source(source).expect("server config");
                    let store = &config.store;
                    let set = (store.quarantine_context_bytes, store.quarantine_text_bytes);
                    assert_eq!(set, expected, "{key} {value}");
                    let summary = config.summary();
                    let line = format!("store.{key} = {shown}");
                    assert!(summary.lines().any(|shown| shown == line), "{summary}");
                }
            }
        }
    }

    #[test]
    fn server_config_loads_from_file() {
        let temp_dir = tempdir().expect("temp dir");
        let path = temp_dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[server]
bind_address = "0.0.0.0:9191"
deployment_posture = "open-workbench"

[store]
mode = "in-memory"
data_dir = "./runtime-data"

[reasoner]
mode = "owl2-rl"

[ai]
enabled = true
provider = "gemini"
model = "gemini-2.5-flash"

[ai.gemini]
api_key = "test-key"

[policy.exposure]
metrics = false

[policy]
sparql_parse_error_profile = "plain-text"

[auth]
mode = "none"
"#,
        )
        .expect("config file");

        let config = ServerConfig::load_from(Some(&path), env(&[]), &[]).expect("server config");

        assert_eq!(config.bind_address.to_string(), "0.0.0.0:9191");
        assert_eq!(config.deployment_posture, DeploymentPosture::OpenWorkbench);
        assert_eq!(config.store.data_dir.to_string_lossy(), "./runtime-data");
        assert!(!config.policy.expose_metrics);
        assert_eq!(
            config.policy.sparql_parse_error_profile,
            crate::policy::SparqlParseErrorProfile::PlainText
        );
        assert!(config.ai.enabled);
    }

    #[test]
    fn env_overrides_file_values() {
        let environment = env(&[
            (super::settings::BIND_ADDR.env, "127.0.0.1:9898"),
            (super::settings::REASONING_MODE.env, "disabled"),
        ]);
        let temp_dir = tempdir().expect("temp dir");
        let path = temp_dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[server]
bind_address = "0.0.0.0:9191"
deployment_posture = "open-workbench"

[reasoner]
mode = "owl2-rl"

[auth]
mode = "none"
"#,
        )
        .expect("config file");

        let config = ServerConfig::load_from(Some(&path), environment, &[]).expect("server config");

        assert_eq!(config.bind_address.to_string(), "127.0.0.1:9898");
        assert_eq!(config.reasoner.mode(), ReasoningMode::Disabled);
    }

    #[test]
    fn config_path_can_be_selected_from_env() {
        let temp_dir = tempdir().expect("temp dir");
        let path = temp_dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[server]
bind_address = "127.0.0.1:9393"
deployment_posture = "open-workbench"

[auth]
mode = "none"
"#,
        )
        .expect("config file");
        let environment = env(&[(names::CONFIG_PATH, path.to_string_lossy().as_ref())]);

        let config = ServerConfig::load_from(None, environment, &[]).expect("server config");

        assert_eq!(config.bind_address.to_string(), "127.0.0.1:9393");
    }

    #[test]
    fn cli_parser_rejects_unknown_flags() {
        assert!(CliConfig::from_args(["nrese-server".into(), "--verbose".into()]).is_err());
    }

    #[test]
    fn deployment_posture_rejects_unauthenticated_internal_mode() {
        let environment = env(&[
            (
                super::settings::DEPLOYMENT_POSTURE.env,
                "internal-authenticated",
            ),
            (super::settings::AUTH_MODE.env, "none"),
        ]);

        assert!(ServerConfig::from_source(&environment).is_err());
    }
}
