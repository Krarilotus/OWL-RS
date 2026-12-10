//! Pins the server's configuration behaviour (every default, accepted configuration files,
//! legacy keys and choice aliases, and exact boundary values) so structural refactors keep
//! every user-observable input and default byte-for-byte unchanged.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use nrese_reasoner::ReasoningMode;
use nrese_store::{
    DlAnswers, DlConfig, DlConsistency, FederationConfig, OutsideProfile, ProcessMemory,
    QlConsistency, QlRewritingMode, ShaclGate, StoreConfig, StoreMode, UndecidedPolicy,
};

use super::ai_env::parse_ai_config;
use super::auth_env::parse_auth_config;
use super::policy_env::parse_policy_config;
use super::reasoner_env::parse_reasoner_config;
use super::replication_env::parse_replication_config;
use super::settings;
use super::source::KeyValueSource;
use super::store_env::parse_store_config;
use super::{DeploymentPosture, ServerConfig};
use crate::ai::AiConfig;
use crate::auth::AuthConfig;
use crate::policy::{PolicyConfig, SparqlParseErrorProfile};
use crate::replication::ReplicationConfig;

const GIB: u64 = 1 << 30;
const MIB: usize = 1 << 20;

/// Every default field of `ServerConfig` under a known 16 GiB host reading.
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
            treatments: nrese_store::DlConfig::default().treatments,
        },
        replica: false,
    };
    assert_eq!(store, expected_store);

    let reasoner = parse_reasoner_config(&empty).expect("default reasoner");
    assert_eq!(reasoner.mode(), ReasoningMode::Disabled);
    assert!(reasoner.rules.is_none());

    let policy = parse_policy_config(&empty, machine).expect("default policy");
    assert_eq!(policy, PolicyConfig::default());
    assert_eq!(policy.auth, AuthConfig::None);
    assert_eq!(policy.limits.max_query_bytes, MIB);
    assert_eq!(policy.limits.max_query_memory_bytes, 4 * (GIB as usize));
    assert_eq!(policy.limits.max_update_bytes, 16 * MIB);
    assert_eq!(policy.limits.max_rdf_upload_bytes, 128 * MIB);
    assert_eq!(policy.rate_limits.window, Duration::from_secs(60));
    assert_eq!(policy.rate_limits.read_requests_per_window, 0);
    assert_eq!(policy.rate_limits.write_requests_per_window, 0);
    assert_eq!(policy.rate_limits.admin_requests_per_window, 0);
    assert_eq!(policy.timeouts.query, Duration::from_secs(30));
    assert_eq!(policy.timeouts.update, Duration::from_secs(60));
    assert_eq!(policy.timeouts.graph_read, Duration::from_secs(30));
    assert_eq!(policy.timeouts.graph_write, Duration::from_secs(60));
    assert_eq!(
        policy.sparql_parse_error_profile,
        SparqlParseErrorProfile::ProblemJson
    );
    assert!(policy.expose_operator_ui);
    assert!(policy.expose_metrics);
    assert!(policy.access.is_none());
    assert_eq!(policy.workspace_base, "urn:nrese:");
    assert!(policy.local_logins);
    assert_eq!(
        policy.trusted_proxies,
        crate::auth::peers::AddressRange::loopback()
    );
    assert!(policy.import_directory.is_none());

    let ai = parse_ai_config(&empty).expect("default ai");
    assert_eq!(ai, AiConfig::default());

    let replication = parse_replication_config(&empty).expect("default replication");
    assert_eq!(replication, ReplicationConfig::default());

    let server = ServerConfig::from_source(&empty).expect("default server config");
    assert_eq!(
        server.bind_address,
        "127.0.0.1:8080".parse::<SocketAddr>().unwrap()
    );
    assert_eq!(server.public_url, None);
    assert_eq!(server.deployment_posture, DeploymentPosture::OpenWorkbench);

    // Non-default auth modes' own defaults.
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
                crate::auth::peers::AddressRange::loopback()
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

/// The example configuration files in the repository parse cleanly and keep their exact
/// effective values.
#[test]
fn repository_example_configs_are_accepted() {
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

    // Dockerfile ENV defaults
    let mut docker = KeyValueSource::default();
    docker.insert("NRESE_BIND_ADDR", "0.0.0.0:8080");
    docker.insert("NRESE_STORE_MODE", "on-disk");
    docker.insert("NRESE_DATA_DIR", "/var/lib/nrese/data");
    let docker_cfg = ServerConfig::from_source(&docker).expect("Dockerfile env loads");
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
