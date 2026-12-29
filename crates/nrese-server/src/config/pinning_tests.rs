//! Pins the server's configuration behaviour with independent literal expectations: every
//! default (including non-default modes), accepted repository configuration files, legacy
//! keys and choice aliases, boundary values, choice normalisation and error wording, and
//! multi-error evaluation order.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use nrese_reasoner::ReasoningMode;
use nrese_store::{
    DlAnswers, DlConfig, DlConsistency, FederationConfig, GateSeverity, OutsideProfile,
    ProcessMemory, QlConsistency, QlRewritingMode, ShaclGate, StoreConfig, StoreMode,
    UndecidedPolicy,
};

use super::ai_env::parse_ai_config;
use super::auth_env::parse_auth_config;
use super::policy_env::parse_policy_config;
use super::reasoner_env::parse_reasoner_config;
use super::replication_env::parse_replication_config;
use super::settings::{self, Kind, SETTINGS};
use super::source::KeyValueSource;
use super::store_env::parse_store_config;
use super::{DeploymentPosture, ServerConfig};
use crate::ai::{AiConfig, AiProviderConfig, GeminiConfig, OpenRouterConfig};
use crate::auth::AuthConfig;
use crate::auth::peers::AddressRange;
use crate::policy::{
    PolicyConfig, RateLimitConfig, RequestLimits, RequestTimeouts, SparqlParseErrorProfile,
};
use crate::replication::{ReplicationConfig, ReplicationMode};

const GIB: u64 = 1 << 30;
const MIB: usize = 1 << 20;

/// Every default field of `ServerConfig` — including non-default auth, AI, SHACL and
/// replication modes — pinned by independent literal values rather than `::default()`.
#[test]
fn every_default_is_pinned() {
    let empty = KeyValueSource::default();
    let machine = Ok(16 * GIB);

    let store = parse_store_config(&empty, machine).expect("default store config");
    let expected_store = StoreConfig {
        mode: StoreMode::InMemory,
        data_dir: PathBuf::from("./data"),
        ontology_path: None,
        // 2% of 16 GiB, clamped between 64 MiB and 8 GiB.
        query_cache_bytes: ((16 * GIB) / 50) as usize,
        pinned_queries: Vec::new(),
        shapes_graph: "http://rdf4j.org/schema/rdf4j#SHACLShapeGraph".to_owned(),
        union_default_graph: false,
        geosparql_stated_only: false,
        search_scope: nrese_store::SearchScope::Global,
        reader_corpus_bytes: 256 * MIB,
        reader_corpus_tuning: nrese_store::CorpusTuning {
            walk_slice_words: 1024,
            documents_per_probe: 10,
        },
        total_query_memory_bytes: (8 * GIB) as usize,
        pattern_limits: nrese_sparql::value::PatternLimits {
            text: 256 << 10,
            work: 134_217_728,
        },
        process_memory_bytes: ProcessMemory::Bytes(12 * GIB),
        huge_pages: nrese_store::memory::HugePages::On,
        reasoning_release: false,
        federation: FederationConfig {
            allow: Vec::new(),
            timeout_ms: 30_000,
            max_rows: 1_000_000,
        },
        hide_unnamed_classes: false,
        ql_rewriting: QlRewritingMode::Auto,
        ql_consistency: QlConsistency::Off,
        ql_hub_degree: 256,
        equality_by_representatives: true,
        equality_compact: false,
        equality_canonical_answers: false,
        equality_early_expansion: false,
        support_sets: 16,
        max_triple_term_depth: 128,
        verify_on_open: false,
        map_checkpoints: true,
        checkpoint_after_wal_bytes: 256 * MIB as u64,
        bulk_load_memory_bytes: 4 * GIB,
        compaction_memory_bytes: 0,
        invalid_statements: nrese_store::InvalidStatements::Quarantine,
        quarantine_context_bytes: 256 * MIB as u64,
        quarantine_text_bytes: MIB as u64,
        rules_name_untagged: false,
        format: nrese_store::StoreFormat::Raised,
        wal_archive: false,
        wal_damage: nrese_store::WalDamage::Refuse,
        index_encoding: nrese_store::IndexEncoding::Fast,
        vocabulary: nrese_store::VocabularyEncoding::Plain,
        gates_undecided: UndecidedPolicy::Mark,
        shacl_gate: ShaclGate::Off,
        shacl_reject_results: Some(10),
        dl: DlConfig {
            answers: DlAnswers::CertainWhereComplete,
            consistency: DlConsistency::Inline,
            timeout: Some(Duration::from_secs(30 * 60)),
            memory_bytes: None,
            max_candidates: Some(1_000),
            threads: 0,
            max_nodes: None,
            max_branch_points: None,
            max_merges: None,
            explanation_tests: None,
            lower_bound_timeout: Some(Duration::from_secs(60)),
            max_join: Some(1_048_576),
            max_join_steps: Some(65_536),
            outside_profile: OutsideProfile::Proven,
            model_labels: false,
            // Library-only field (not a server setting).
            treatments: store.dl.treatments,
        },
        replica: false,
    };
    assert_eq!(store, expected_store);

    let reasoner = parse_reasoner_config(&empty).expect("default reasoner");
    assert_eq!(reasoner.mode(), ReasoningMode::Disabled);
    assert!(reasoner.rules.is_none());

    let policy = parse_policy_config(&empty, machine).expect("default policy");
    let expected_policy = PolicyConfig {
        auth: AuthConfig::None,
        limits: RequestLimits {
            max_query_bytes: MIB,
            max_query_memory_bytes: 4 * (GIB as usize),
            max_update_bytes: 16 * MIB,
            max_rdf_upload_bytes: 128 * MIB,
        },
        rate_limits: RateLimitConfig {
            window: Duration::from_secs(60),
            read_requests_per_window: 0,
            write_requests_per_window: 0,
            admin_requests_per_window: 0,
        },
        timeouts: RequestTimeouts {
            query: Duration::from_secs(30),
            update: Duration::from_secs(60),
            graph_read: Duration::from_secs(30),
            graph_write: Duration::from_secs(60),
        },
        sparql_parse_error_profile: SparqlParseErrorProfile::ProblemJson,
        expose_operator_ui: true,
        expose_metrics: true,
        access: None,
        workspace_base: "urn:nrese:".to_owned(),
        local_logins: true,
        trusted_proxies: vec![
            "127.0.0.0/8".parse().expect("IPv4 loopback range"),
            "::1/128".parse().expect("IPv6 loopback range"),
        ],
        import_directory: None,
    };
    assert_eq!(policy, expected_policy);

    let ai = parse_ai_config(&empty).expect("default ai");
    let expected_ai = AiConfig {
        enabled: false,
        provider: AiProviderConfig::Disabled,
        model: "gemini-2.5-flash".to_owned(),
        request_timeout: Duration::from_millis(20_000),
        max_suggestions: 4,
        system_prompt: "You generate concise SPARQL query ideas for an RDF and OWL knowledge \
            graph. Return strict JSON only. Prefer safe read queries. Use prefixes only when \
            you can justify them from the prompt or context. If uncertain, use full IRIs."
            .to_owned(),
    };
    assert_eq!(ai, expected_ai);

    // Non-default AI provider defaults (Gemini and OpenRouter).
    let mut gemini = KeyValueSource::default();
    gemini.insert("NRESE_AI_ENABLED", "true");
    gemini.insert("NRESE_AI_PROVIDER", "gemini");
    gemini.insert("NRESE_AI_GOOGLE_API_KEY", "k");
    assert_eq!(
        parse_ai_config(&gemini).expect("gemini defaults").provider,
        AiProviderConfig::Gemini(GeminiConfig {
            api_key: "k".to_owned(),
            api_base: "https://generativelanguage.googleapis.com".to_owned(),
        })
    );

    let mut openrouter = KeyValueSource::default();
    openrouter.insert("NRESE_AI_ENABLED", "true");
    openrouter.insert("NRESE_AI_PROVIDER", "openrouter");
    openrouter.insert("NRESE_AI_OPENROUTER_API_KEY", "k");
    assert_eq!(
        parse_ai_config(&openrouter)
            .expect("openrouter defaults")
            .provider,
        AiProviderConfig::OpenRouter(OpenRouterConfig {
            api_key: "k".to_owned(),
            api_base: "https://openrouter.ai/api/v1".to_owned(),
            site_url: None,
            app_name: None,
        })
    );

    let replication = parse_replication_config(&empty).expect("default replication");
    let expected_replication = ReplicationConfig {
        mode: ReplicationMode::Off,
        primary: None,
        token: None,
        poll: Duration::from_millis(500),
        batch_bytes: 8 * MIB,
        round_timeout: Some(Duration::from_secs(300)),
        image_timeout: Some(Duration::from_secs(3600)),
    };
    assert_eq!(replication, expected_replication);

    // Non-default SHACL gate severity default when gate is `enforce`.
    let mut shacl = KeyValueSource::default();
    shacl.insert("NRESE_SHACL_GATE", "enforce");
    assert_eq!(
        parse_store_config(&shacl, machine)
            .expect("shacl enforce default")
            .shacl_gate,
        ShaclGate::Enforce(GateSeverity::Violation)
    );

    let server = ServerConfig::from_source(&empty).expect("default server config");
    assert_eq!(
        server.bind_address,
        "127.0.0.1:8080".parse::<SocketAddr>().unwrap()
    );
    assert_eq!(server.public_url, None);
    assert_eq!(server.deployment_posture, DeploymentPosture::OpenWorkbench);

    // Non-default auth modes' own defaults.
    let mut static_auth = KeyValueSource::default();
    static_auth.insert("NRESE_AUTH_MODE", "bearer-static");
    static_auth.insert("NRESE_AUTH_ADMIN_TOKEN", "a");
    match parse_auth_config(&static_auth).expect("bearer-static defaults") {
        AuthConfig::BearerStatic(cfg) => {
            assert_eq!(cfg.read_token, None);
            assert_eq!(cfg.admin_token, "a");
        }
        other => panic!("expected bearer-static, got {other:?}"),
    }

    let mut jwt = KeyValueSource::default();
    jwt.insert("NRESE_AUTH_MODE", "bearer-jwt");
    jwt.insert("NRESE_AUTH_JWT_SECRET", "s");
    match parse_auth_config(&jwt).expect("jwt defaults") {
        AuthConfig::BearerJwt(cfg) => {
            assert_eq!(cfg.read_role, "nrese.read");
            assert_eq!(cfg.admin_role, "nrese.admin");
            assert_eq!(cfg.leeway_seconds, 30);
            assert_eq!(cfg.issuer, None);
            assert_eq!(cfg.audience, None);
        }
        other => panic!("expected bearer-jwt, got {other:?}"),
    }

    let mut mtls = KeyValueSource::default();
    mtls.insert("NRESE_AUTH_MODE", "mtls");
    mtls.insert("NRESE_AUTH_MTLS_ADMIN_SUBJECTS", "CN=a");
    match parse_auth_config(&mtls).expect("mtls defaults") {
        AuthConfig::Mtls(cfg) => {
            assert_eq!(cfg.subject_header, "x-client-cert-subject");
            assert!(cfg.read_subjects.is_empty());
            assert_eq!(
                cfg.trusted_proxies,
                vec![
                    "127.0.0.0/8"
                        .parse::<AddressRange>()
                        .expect("IPv4 loopback range"),
                    "::1/128"
                        .parse::<AddressRange>()
                        .expect("IPv6 loopback range"),
                ]
            );
        }
        other => panic!("expected mtls, got {other:?}"),
    }

    let mut oidc = KeyValueSource::default();
    oidc.insert("NRESE_AUTH_MODE", "oidc-introspection");
    oidc.insert(
        "NRESE_AUTH_OIDC_INTROSPECTION_URL",
        "https://idp/introspect",
    );
    match parse_auth_config(&oidc).expect("oidc defaults") {
        AuthConfig::OidcIntrospection(cfg) => {
            assert_eq!(cfg.read_role, "nrese.read");
            assert_eq!(cfg.admin_role, "nrese.admin");
            assert_eq!(cfg.timeout_millis, 5_000);
            assert_eq!(cfg.client_id, None);
            assert_eq!(cfg.client_secret, None);
        }
        other => panic!("expected oidc, got {other:?}"),
    }
}

/// Extracts `ENV KEY=VALUE` pairs from a Dockerfile, handling trailing `\` continuations.
fn parse_dockerfile_env(dockerfile: &str) -> Vec<(String, String)> {
    let mut logical_lines = Vec::new();
    let mut current = String::new();
    for raw in dockerfile.lines() {
        let trimmed = raw.trim();
        if current.is_empty() && (trimmed.is_empty() || trimmed.starts_with('#')) {
            continue;
        }
        if let Some(prefix) = trimmed.strip_suffix('\\') {
            current.push_str(prefix.trim_end());
            current.push(' ');
        } else {
            current.push_str(trimmed);
            logical_lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        logical_lines.push(current);
    }
    let mut pairs = Vec::new();
    for line in logical_lines {
        let Some(rest) = line.strip_prefix("ENV ") else {
            continue;
        };
        for token in rest.split_whitespace() {
            if let Some((key, val)) = token.split_once('=') {
                pairs.push((
                    key.to_owned(),
                    val.trim_matches('"').trim_matches('\'').to_owned(),
                ));
            }
        }
    }
    pairs
}

/// The example configuration files in the repository parse cleanly and keep their exact
/// effective values; each file is read directly from the repository tree.
#[test]
fn checkout_repository_example_configs_are_accepted() {
    // Minimal TOML example in docs/ops/config-reference.md.
    let reference = include_str!("../../../../docs/ops/config-reference.md");
    let section = reference
        .split("## Minimal example")
        .nth(1)
        .expect("minimal example section");
    let toml_block = section
        .split("```toml")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("minimal example toml fence");
    let table: toml::Table = toml::from_str(toml_block).expect("valid minimal example toml");
    let source = settings::from_file(&table).expect("minimal example accepted by settings");
    let config = ServerConfig::from_source(&source).expect("minimal example loads");
    assert_eq!(
        config.deployment_posture,
        DeploymentPosture::InternalAuthenticated
    );
    assert_eq!(config.reasoner.mode(), ReasoningMode::Owl2Rl);
    assert!(config.ai.enabled);
    assert_eq!(config.ai.request_timeout, Duration::from_millis(15_000));
    assert_eq!(config.ai.max_suggestions, 3);

    // .env.example
    let env_example = include_str!("../../../../.env.example");
    let mut env_source = KeyValueSource::default();
    for line in env_example.lines().filter(|l| !l.trim().is_empty()) {
        let (k, v) = line.split_once('=').expect("KEY=VALUE in .env.example");
        env_source.insert(k.trim(), v.trim());
    }
    let env_cfg = ServerConfig::from_source(&env_source).expect(".env.example loads");
    assert_eq!(env_cfg.store.mode, StoreMode::InMemory);
    assert_eq!(env_cfg.reasoner.mode(), ReasoningMode::Owl2Rl);
    assert!(!env_cfg.ai.enabled);

    // Dockerfile ENV instructions, parsed directly from the tracked Dockerfile.
    let dockerfile = include_str!("../../../../Dockerfile");
    let docker_pairs = parse_dockerfile_env(dockerfile);
    assert!(
        docker_pairs.len() >= 3,
        "expected Dockerfile ENV pairs, found {docker_pairs:?}"
    );
    let mut docker = KeyValueSource::default();
    for (k, v) in &docker_pairs {
        docker.insert(k.clone(), v.clone());
    }
    let docker_cfg = ServerConfig::from_source(&docker).expect("Dockerfile ENV loads");
    assert_eq!(
        docker_cfg.bind_address,
        "0.0.0.0:8080".parse::<SocketAddr>().unwrap()
    );
    assert_eq!(docker_cfg.store.mode, StoreMode::OnDisk);
    assert_eq!(
        docker_cfg.store.data_dir,
        PathBuf::from("/var/lib/nrese/data")
    );
}

/// Every older file key, choice alias, fallback env variable and list separator stays accepted.
#[test]
fn older_keys_and_aliases_stay_accepted() {
    let legacy_toml = r#"
[server]
bind_addr = "127.0.0.1:8081"

[store]
query_cache_bytes = "128MiB"

[policy.limits]
max_query_bytes = "2MiB"
max_query_memory_bytes = "2GiB"
max_update_bytes = "8MiB"
max_rdf_upload_bytes = "64MiB"

[policy.timeouts]
query_ms = 15000
update_ms = 45000
graph_read_ms = 12000
graph_write_ms = 24000
"#;
    let table: toml::Table = toml::from_str(legacy_toml).expect("legacy toml");
    let source = settings::from_file(&table).expect("legacy keys accepted");
    let cfg = ServerConfig::from_source(&source).expect("legacy config loads");
    assert_eq!(cfg.bind_address, "127.0.0.1:8081".parse().unwrap());
    assert_eq!(cfg.store.query_cache_bytes, 128 * MIB);
    assert_eq!(cfg.policy.limits.max_query_bytes, 2 * MIB);
    assert_eq!(cfg.policy.limits.max_query_memory_bytes, 2 * (GIB as usize));
    assert_eq!(cfg.policy.limits.max_update_bytes, 8 * MIB);
    assert_eq!(cfg.policy.limits.max_rdf_upload_bytes, 64 * MIB);
    assert_eq!(cfg.policy.timeouts.query, Duration::from_millis(15_000));
    assert_eq!(cfg.policy.timeouts.update, Duration::from_millis(45_000));
    assert_eq!(
        cfg.policy.timeouts.graph_read,
        Duration::from_millis(12_000)
    );
    assert_eq!(
        cfg.policy.timeouts.graph_write,
        Duration::from_millis(24_000)
    );

    // Choice aliases and semicolon-delimited trusted proxies.
    for (env, alias) in [
        ("NRESE_STORE_MODE", "inmemory"),
        ("NRESE_STORE_MODE", "memory"),
        ("NRESE_STORE_MODE", "ondisk"),
        ("NRESE_STORE_MODE", "disk"),
        ("NRESE_STORE_MODE", "durable"),
        ("NRESE_REASONING_MODE", "none"),
        ("NRESE_REASONING_MODE", "off"),
        ("NRESE_REASONING_MODE", "owl2rl"),
        ("NRESE_REASONING_MODE", "owl2ql"),
        ("NRESE_REASONING_MODE", "owl2dl"),
        ("NRESE_SPARQL_PARSE_ERROR_PROFILE", "fuseki-plain-text"),
        ("NRESE_AUTH_TRUSTED_PROXIES", "127.0.0.1;10.0.0.0/8"),
    ] {
        let mut src = KeyValueSource::default();
        src.insert(env, alias);
        ServerConfig::from_source(&src)
            .unwrap_or_else(|e| panic!("{env}={alias} should stay accepted: {e:#}"));
    }

    for (mode_alias, extra_env, extra_val) in [
        ("bearer_static", "NRESE_AUTH_ADMIN_TOKEN", "a"),
        ("bearer_jwt", "NRESE_AUTH_JWT_SECRET", "s"),
        (
            "oidc_introspection",
            "NRESE_AUTH_OIDC_INTROSPECTION_URL",
            "https://idp/introspect",
        ),
    ] {
        let mut src = KeyValueSource::default();
        src.insert("NRESE_AUTH_MODE", mode_alias);
        src.insert(extra_env, extra_val);
        ServerConfig::from_source(&src)
            .unwrap_or_else(|e| panic!("auth.mode={mode_alias} should stay accepted: {e:#}"));
    }
}

/// Deliberate normalisation contract: every choice setting trims leading and trailing
/// whitespace and compares without regard to case, so padded or mixed-case values that
/// some hand-written parsers previously refused are now accepted everywhere, and nothing
/// accepted before is refused.
#[test]
fn padded_and_mixed_case_choice_values_are_accepted() {
    let dir = tempfile::tempdir().expect("temp dir");
    let rules = dir.path().join("rules.n3");
    std::fs::write(&rules, "{ ?x <urn:p> ?y } => { ?y <urn:p> ?x } .").expect("rules");

    for setting in SETTINGS {
        let Kind::Choice(values) = setting.kind else {
            continue;
        };
        for value in values {
            for variant in [
                format!("  {value}  "),
                value.to_ascii_uppercase(),
                format!("  {}  ", value.to_ascii_uppercase()),
            ] {
                let mut source = KeyValueSource::default();
                source.insert(setting.env, variant.clone());
                match (setting.key, *value) {
                    ("reasoner.mode", "custom") => {
                        source.insert(settings::REASONING_RULES.env, rules.display().to_string());
                    }
                    ("server.deployment_posture", "internal-authenticated") => {
                        source.insert(settings::AUTH_MODE.env, "bearer-static");
                        source.insert(settings::AUTH_ADMIN_TOKEN.env, "a");
                    }
                    ("server.deployment_posture", "replacement-grade") => {
                        source.insert(settings::AUTH_MODE.env, "bearer-static");
                        source.insert(settings::AUTH_ADMIN_TOKEN.env, "a");
                        source.insert(settings::STORE_MODE.env, "on-disk");
                    }
                    ("auth.mode", "bearer-static") => {
                        source.insert(settings::AUTH_ADMIN_TOKEN.env, "a");
                    }
                    ("auth.mode", "bearer-jwt") => {
                        source.insert(settings::AUTH_JWT_SECRET.env, "s");
                    }
                    ("auth.mode", "mtls") => {
                        source.insert(settings::AUTH_MTLS_ADMIN_SUBJECTS.env, "CN=a");
                    }
                    ("auth.mode", "oidc-introspection") => {
                        source.insert(
                            settings::AUTH_OIDC_INTROSPECTION_URL.env,
                            "https://idp/introspect",
                        );
                    }
                    ("replication.mode", "primary") => {
                        source.insert(settings::STORE_MODE.env, "on-disk");
                    }
                    ("replication.mode", "replica") => {
                        source.insert(settings::STORE_MODE.env, "on-disk");
                        source.insert(settings::REPLICATION_PRIMARY.env, "https://primary:8080");
                    }
                    ("ai.provider", "gemini") => {
                        source.insert(settings::AI_GOOGLE_API_KEY.env, "k");
                    }
                    ("ai.provider", "openrouter") => {
                        source.insert(settings::AI_OPENROUTER_API_KEY.env, "k");
                    }
                    _ => {}
                }
                ServerConfig::from_source(&source).unwrap_or_else(|e| {
                    panic!(
                        "{} should accept normalised choice {variant:?}: {e:#}",
                        setting.key
                    )
                });
            }
        }
    }
}

/// Every choice setting reports an unsupported value in one uniform format:
/// `unsupported value '<value>' in <NAME> (expected 'a', 'b' or 'c')`, with `<value>`
/// trimmed and lower-cased.
#[test]
fn every_choice_setting_uses_one_unsupported_value_format() {
    let expected: &[(&str, &str)] = &[
        (
            "NRESE_DEPLOYMENT_POSTURE",
            "unsupported value 'badval' in NRESE_DEPLOYMENT_POSTURE (expected 'open-workbench', 'read-only-demo', 'internal-authenticated' or 'replacement-grade')",
        ),
        (
            "NRESE_STORE_MODE",
            "unsupported value 'badval' in NRESE_STORE_MODE (expected 'in-memory' or 'on-disk')",
        ),
        (
            "NRESE_DEFAULT_GRAPH",
            "unsupported value 'badval' in NRESE_DEFAULT_GRAPH (expected 'default' or 'union')",
        ),
        (
            "NRESE_GEOSPARQL_RELATIONS",
            "unsupported value 'badval' in NRESE_GEOSPARQL_RELATIONS (expected 'computed' or 'stated')",
        ),
        (
            "NRESE_SEARCH_SCOPE",
            "unsupported value 'badval' in NRESE_SEARCH_SCOPE (expected 'global' or 'reader')",
        ),
        (
            "NRESE_WAL_DAMAGE",
            "unsupported value 'badval' in NRESE_WAL_DAMAGE (expected 'refuse' or 'keep-prefix')",
        ),
        (
            "NRESE_INDEX_ENCODING",
            "unsupported value 'badval' in NRESE_INDEX_ENCODING (expected 'fast' or 'compact')",
        ),
        (
            "NRESE_VOCABULARY",
            "unsupported value 'badval' in NRESE_VOCABULARY (expected 'plain' or 'fsst')",
        ),
        (
            "NRESE_INVALID_STATEMENTS",
            "unsupported value 'badval' in NRESE_INVALID_STATEMENTS (expected 'quarantine' or 'strict')",
        ),
        (
            "NRESE_GATES_UNDECIDED",
            "unsupported value 'badval' in NRESE_GATES_UNDECIDED (expected 'mark' or 'refuse')",
        ),
        (
            "NRESE_SHACL_GATE",
            "unsupported value 'badval' in NRESE_SHACL_GATE (expected 'off', 'report' or 'enforce')",
        ),
        (
            "NRESE_SHACL_GATE_SEVERITY",
            "unsupported value 'badval' in NRESE_SHACL_GATE_SEVERITY (expected 'violation', 'warning' or 'info')",
        ),
        (
            "NRESE_REASONING_MODE",
            "unsupported value 'badval' in NRESE_REASONING_MODE (expected 'disabled', 'rdfs', 'rdfs-full', 'rdfs-plus', 'owl-horst', 'owl2-ql', 'owl2-rl', 'owl2-dl' or 'custom')",
        ),
        (
            "NRESE_REASONING_EQUALITY",
            "unsupported value 'badval' in NRESE_REASONING_EQUALITY (expected 'representatives', 'compact' or 'replicate')",
        ),
        (
            "NRESE_REASONING_EQUALITY_ANSWERS",
            "unsupported value 'badval' in NRESE_REASONING_EQUALITY_ANSWERS (expected 'strict' or 'canonical')",
        ),
        (
            "NRESE_REASONING_EQUALITY_EXPANSION",
            "unsupported value 'badval' in NRESE_REASONING_EQUALITY_EXPANSION (expected 'late' or 'early')",
        ),
        (
            "NRESE_REASONING_UNNAMED_CLASSES",
            "unsupported value 'badval' in NRESE_REASONING_UNNAMED_CLASSES (expected 'derive' or 'skip')",
        ),
        (
            "NRESE_REASONING_QL_REWRITING",
            "unsupported value 'badval' in NRESE_REASONING_QL_REWRITING (expected 'auto', 'on' or 'off')",
        ),
        (
            "NRESE_QL_CONSISTENCY",
            "unsupported value 'badval' in NRESE_QL_CONSISTENCY (expected 'off' or 'on')",
        ),
        (
            "NRESE_DL_ANSWERS",
            "unsupported value 'badval' in NRESE_DL_ANSWERS (expected 'certain-where-complete', 'sound' or 'exact')",
        ),
        (
            "NRESE_DL_CONSISTENCY",
            "unsupported value 'badval' in NRESE_DL_CONSISTENCY (expected 'inline' or 'off')",
        ),
        (
            "NRESE_DL_OUTSIDE_PROFILE",
            "unsupported value 'badval' in NRESE_DL_OUTSIDE_PROFILE (expected 'proven' or 'dl-part')",
        ),
        (
            "NRESE_REPLICATION_MODE",
            "unsupported value 'badval' in NRESE_REPLICATION_MODE (expected 'off', 'primary' or 'replica')",
        ),
        (
            "NRESE_HUGE_PAGES",
            "unsupported value 'badval' in NRESE_HUGE_PAGES (expected 'off', 'on' or 'bulk')",
        ),
        (
            "NRESE_REASONING_RELEASE",
            "unsupported value 'badval' in NRESE_REASONING_RELEASE (expected 'off' or 'on')",
        ),
        (
            "NRESE_SPARQL_PARSE_ERROR_PROFILE",
            "unsupported value 'badval' in NRESE_SPARQL_PARSE_ERROR_PROFILE (expected 'problem-json', 'plain-text' or 'fuseki-plain-text')",
        ),
        (
            "NRESE_AUTH_MODE",
            "unsupported value 'badval' in NRESE_AUTH_MODE (expected 'none', 'bearer-static', 'bearer-jwt', 'mtls' or 'oidc-introspection')",
        ),
        (
            "NRESE_AI_PROVIDER",
            "unsupported value 'badval' in NRESE_AI_PROVIDER (expected 'disabled', 'gemini' or 'openrouter')",
        ),
    ];

    let total_choices = SETTINGS
        .iter()
        .filter(|s| matches!(s.kind, Kind::Choice(_)))
        .count();
    assert_eq!(
        expected.len(),
        total_choices,
        "table must cover every Kind::Choice setting in SETTINGS"
    );

    for &(env, want) in expected {
        let mut source = KeyValueSource::default();
        source.insert(env, "  BadVal  ");
        let err = ServerConfig::from_source(&source)
            .expect_err(env)
            .to_string();
        assert_eq!(err, want, "error wording mismatch for {env}");
    }

    // Removed reasoner keeps its dedicated guidance message.
    let mut removed = KeyValueSource::default();
    removed.insert("NRESE_REASONING_MODE", "rules-mvp");
    let err = ServerConfig::from_source(&removed).unwrap_err().to_string();
    assert!(err.contains("rules-mvp reasoner was removed"), "{err}");
}

/// When two settings are invalid at once, the first error reported follows the base parser's
/// evaluation order.
#[test]
fn two_invalid_settings_keep_base_error_order() {
    let cases: &[(&[(&str, &str)], &str)] = &[
        (
            &[
                ("NRESE_DL_OUTSIDE_PROFILE", "bogus"),
                ("NRESE_DL_TIMEOUT_MS", "bogus"),
            ],
            "NRESE_DL_OUTSIDE_PROFILE",
        ),
        (
            &[
                ("NRESE_DL_ANSWERS", "bogus"),
                ("NRESE_DL_OUTSIDE_PROFILE", "bogus"),
            ],
            "NRESE_DL_ANSWERS",
        ),
        (
            &[
                ("NRESE_DL_CONSISTENCY", "bogus"),
                ("NRESE_DL_OUTSIDE_PROFILE", "bogus"),
            ],
            "NRESE_DL_CONSISTENCY",
        ),
        (
            &[
                ("NRESE_AI_TIMEOUT_MS", "bogus"),
                ("NRESE_AI_PROVIDER", "bogus"),
            ],
            "NRESE_AI_TIMEOUT_MS",
        ),
        (
            &[
                ("NRESE_SHACL_GATE_SEVERITY", "bogus"),
                ("NRESE_SHACL_GATE", "bogus"),
            ],
            "NRESE_SHACL_GATE_SEVERITY",
        ),
        (
            &[
                ("NRESE_REASONING_EQUALITY", "bogus"),
                ("NRESE_STORE_MODE", "bogus"),
            ],
            "NRESE_REASONING_EQUALITY",
        ),
    ];
    for &(pairs, expected_first) in cases {
        let mut source = KeyValueSource::default();
        for &(k, v) in pairs {
            source.insert(k, v);
        }
        let err = format!("{:#}", ServerConfig::from_source(&source).unwrap_err());
        assert!(
            err.contains(expected_first),
            "for {pairs:?}, expected {expected_first} first, got: {err}"
        );
    }
}

/// Exact boundary behaviour (1 under / at / 1 over) for every bounded integer setting in
/// both `ServerConfig::from_source` and `StoreConfig::validate`.
#[test]
fn bounded_integer_edges_are_pinned() {
    let parse_with = |env: &str, value: &str| {
        let mut src = KeyValueSource::default();
        src.insert(env, value);
        ServerConfig::from_source(&src)
    };

    // Enforced at config parse time (min 1).
    for env in [
        "NRESE_READER_WALK_SLICE",
        "NRESE_READER_DOCUMENTS_PER_PROBE",
    ] {
        assert!(parse_with(env, "0").is_err(), "{env}=0 must fail parse");
        assert!(parse_with(env, "1").is_ok(), "{env}=1 must pass parse");
        assert!(parse_with(env, "2").is_ok(), "{env}=2 must pass parse");
    }

    // Accepted by ServerConfig::from_source today, enforced by StoreConfig::validate().
    let hub_1 = parse_with("NRESE_QL_HUB_DEGREE", "1").expect("from_source accepts 1");
    assert!(hub_1.store.validate().is_err(), "validate refuses hub=1");
    let hub_2 = parse_with("NRESE_QL_HUB_DEGREE", "2").expect("from_source accepts 2");
    assert!(hub_2.store.validate().is_ok(), "validate accepts hub=2");
    let hub_3 = parse_with("NRESE_QL_HUB_DEGREE", "3").expect("from_source accepts 3");
    assert!(hub_3.store.validate().is_ok(), "validate accepts hub=3");

    let sup_0 = parse_with("NRESE_REASONING_SUPPORT_SETS", "0").expect("from_source accepts 0");
    assert!(
        sup_0.store.validate().is_err(),
        "validate refuses support_sets=0"
    );
    let sup_1 = parse_with("NRESE_REASONING_SUPPORT_SETS", "1").expect("from_source accepts 1");
    assert!(
        sup_1.store.validate().is_ok(),
        "validate accepts support_sets=1"
    );
    let sup_2 = parse_with("NRESE_REASONING_SUPPORT_SETS", "2").expect("from_source accepts 2");
    assert!(
        sup_2.store.validate().is_ok(),
        "validate accepts support_sets=2"
    );

    let depth_127 = parse_with("NRESE_MAX_TRIPLE_TERM_DEPTH", "127").expect("127");
    assert!(depth_127.store.validate().is_ok(), "validate accepts 127");
    let depth_128 = parse_with("NRESE_MAX_TRIPLE_TERM_DEPTH", "128").expect("128");
    assert!(depth_128.store.validate().is_ok(), "validate accepts 128");
    let depth_129 =
        parse_with("NRESE_MAX_TRIPLE_TERM_DEPTH", "129").expect("from_source accepts 129");
    assert!(depth_129.store.validate().is_err(), "validate refuses 129");
}
