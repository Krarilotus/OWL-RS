use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use nrese_store::{GateSeverity, ShaclGate, StoreConfig, StoreMode, UndecidedPolicy};

use super::env_names as names;
use super::settings;
use super::source::ConfigSource;

pub(super) fn parse_store_config(
    source: &dyn ConfigSource,
    machine: nrese_exec::memory::Reading,
) -> Result<StoreConfig> {
    let defaults = StoreConfig::default();
    let equality = settings::REASONING_EQUALITY
        .read_choice(source, &[(true, false), (true, true), (false, false)])?;
    Ok(StoreConfig {
        mode: parse_store_mode(settings::STORE_MODE.raw(source).as_deref())?,
        data_dir: PathBuf::from(settings::DATA_DIR.read_text(source)),
        ontology_path: settings::ONTOLOGY_PATH.raw(source).map(PathBuf::from),
        query_cache_bytes: parse_cache_bytes(
            source.get(names::QUERY_CACHE_BYTES).as_deref(),
            machine,
        )?,
        pinned_queries: source
            .get(names::PINNED_QUERIES)
            .map(|list| {
                list.split(';')
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default(),
        shapes_graph: settings::SHACL_SHAPES_GRAPH.read_text(source),
        union_default_graph: settings::DEFAULT_GRAPH.read_choice(source, &[false, true])?,
        geosparql_stated_only: settings::GEOSPARQL_RELATIONS.read_choice(source, &[false, true])?,
        search_scope: settings::SEARCH_SCOPE.read_choice(
            source,
            &[
                nrese_store::SearchScope::Global,
                nrese_store::SearchScope::Reader,
            ],
        )?,
        reader_corpus_bytes: settings::READER_CORPUS_BYTES.read_bytes(source)?,
        reader_corpus_tuning: nrese_store::CorpusTuning {
            walk_slice_words: settings::READER_WALK_SLICE.read_bounded_usize(source)?,
            documents_per_probe: settings::READER_DOCUMENTS_PER_PROBE.read_bounded_u64(source)?,
        },
        total_query_memory_bytes: parse_total_query_memory(
            source.get(names::MAX_TOTAL_QUERY_MEMORY_BYTES).as_deref(),
            machine,
        )?,
        huge_pages: match choice(source, names::HUGE_PAGES, &["off", "on", "bulk"])? {
            Some(0) => nrese_store::memory::HugePages::Off,
            Some(1) => nrese_store::memory::HugePages::On,
            Some(_) => nrese_store::memory::HugePages::Bulk,
            None => defaults.huge_pages,
        },
        reasoning_release: match choice(source, names::REASONING_RELEASE, &["off", "on"])? {
            Some(on) => on == 1,
            None => defaults.reasoning_release,
        },
        process_memory_bytes: nrese_store::ProcessMemory::Bytes(parse_process_memory(
            source.get(names::PROCESS_MEMORY_BYTES).as_deref(),
            machine,
        )?),
        federation: parse_federation(source)?,
        hide_unnamed_classes: settings::REASONING_UNNAMED_CLASSES
            .read_choice(source, &[false, true])?,
        ql_rewriting: settings::REASONING_QL_REWRITING.read_choice(
            source,
            &[
                nrese_store::QlRewritingMode::Auto,
                nrese_store::QlRewritingMode::On,
                nrese_store::QlRewritingMode::Off,
            ],
        )?,
        ql_consistency: settings::QL_CONSISTENCY.read_choice(
            source,
            &[
                nrese_store::QlConsistency::Off,
                nrese_store::QlConsistency::On,
            ],
        )?,
        ql_hub_degree: settings::QL_HUB_DEGREE.read_usize(source)?,
        equality_by_representatives: equality.0,
        equality_compact: equality.1,
        equality_canonical_answers: settings::REASONING_EQUALITY_ANSWERS
            .read_choice(source, &[false, true])?,
        equality_early_expansion: settings::REASONING_EQUALITY_EXPANSION
            .read_choice(source, &[false, true])?,
        support_sets: settings::REASONING_SUPPORT_SETS.read_usize(source)?,
        max_triple_term_depth: settings::MAX_TRIPLE_TERM_DEPTH.read_usize(source)?,
        verify_on_open: settings::VERIFY_ON_OPEN.read_bool(source)?,
        map_checkpoints: settings::MAP_CHECKPOINTS.read_bool(source)?,
        checkpoint_after_wal_bytes: settings::CHECKPOINT_AFTER_WAL_BYTES.read_bytes_u64(source)?,
        wal_archive: settings::WAL_ARCHIVE.read_bool(source)?,
        wal_damage: settings::WAL_DAMAGE.read_choice(
            source,
            &[
                nrese_store::WalDamage::Refuse,
                nrese_store::WalDamage::KeepPrefix,
            ],
        )?,
        index_encoding: match settings::INDEX_ENCODING.raw(source) {
            None => defaults.index_encoding,
            Some(name) => {
                nrese_store::IndexEncoding::from_name(name.trim()).with_context(|| {
                    format!(
                        "{} must be 'fast' or 'compact', not '{name}'",
                        settings::INDEX_ENCODING.env
                    )
                })?
            }
        },
        vocabulary: match settings::VOCABULARY.raw(source) {
            None => defaults.vocabulary,
            Some(name) => {
                nrese_store::VocabularyEncoding::from_name(name.trim()).with_context(|| {
                    format!(
                        "{} must be 'plain' or 'fsst', not '{name}'",
                        settings::VOCABULARY.env
                    )
                })?
            }
        },
        bulk_load_memory_bytes: parse_bulk_load_memory(
            source.get(names::BULK_LOAD_MEMORY).as_deref(),
            machine,
        )?,
        compaction_memory_bytes: super::env_values::parse_limit(
            source,
            names::COMPACTION_MEMORY,
            None,
            |text| super::units::parse_memory_limit(text, machine, names::COMPACTION_MEMORY),
        )?
        .unwrap_or(0),
        invalid_statements: settings::INVALID_STATEMENTS.read_choice(
            source,
            &[
                nrese_store::InvalidStatements::Quarantine,
                nrese_store::InvalidStatements::Strict,
            ],
        )?,
        gates_undecided: settings::GATES_UNDECIDED
            .read_choice(source, &[UndecidedPolicy::Mark, UndecidedPolicy::Refuse])?,
        shacl_gate: parse_shacl_gate(source)?,
        shacl_reject_results: settings::SHACL_REJECT_RESULTS.read_usize_limit(source)?,
        dl: parse_dl(source)?,
        // The role is `replication.mode`'s, set at the open (`main.rs`).
        replica: false,
    })
}

/// The `owl2-dl` mode's settings (`dl.*`).
fn parse_dl(source: &dyn ConfigSource) -> Result<nrese_store::DlConfig> {
    use nrese_store::{DlAnswers, DlConsistency, OutsideProfile};
    let defaults = nrese_store::DlConfig::default();
    Ok(nrese_store::DlConfig {
        answers: settings::DL_ANSWERS.read_choice(
            source,
            &[
                DlAnswers::CertainWhereComplete,
                DlAnswers::Sound,
                DlAnswers::Exact,
            ],
        )?,
        consistency: settings::DL_CONSISTENCY
            .read_choice(source, &[DlConsistency::Inline, DlConsistency::Off])?,
        timeout: settings::DL_TIMEOUT_MS.read_duration_limit(source)?,
        memory_bytes: settings::DL_MEMORY.read_bytes_limit(source)?,
        max_candidates: settings::DL_MAX_CANDIDATES.read_usize_limit(source)?,
        threads: settings::DL_THREADS.read_usize(source)?,
        max_nodes: settings::DL_MAX_NODES.read_usize_limit(source)?,
        max_branch_points: settings::DL_MAX_BRANCH_POINTS.read_u64_limit(source)?,
        max_merges: settings::DL_MAX_MERGES.read_u64_limit(source)?,
        explanation_tests: settings::DL_EXPLANATION_TESTS.read_usize_limit(source)?,
        lower_bound_timeout: settings::DL_LOWER_BOUND_TIMEOUT_MS.read_duration_limit(source)?,
        max_join: settings::DL_MAX_JOIN.read_usize_limit(source)?,
        max_join_steps: settings::DL_MAX_JOIN_STEPS.read_usize_limit(source)?,
        outside_profile: settings::DL_OUTSIDE_PROFILE
            .read_choice(source, &[OutsideProfile::Proven, OutsideProfile::DlPart])?,
        model_labels: settings::DL_MODEL_LABELS.read_bool(source)?,
        // The library's setting only: the server keeps its defaults.
        treatments: defaults.treatments,
    })
}

/// The result cache's budget: a size, or a share of the memory the server may use (`5%`).
/// By default 2% of it, at least 64 MiB and at most 8 GiB: on a 64 GB machine 1.3 GB, so
/// results of hundreds of megabytes are kept, as QLever's default cache keeps them.
/// A cache, not a limit: where the memory its share is of wasn't read, the floor.
fn parse_cache_bytes(input: Option<&str>, machine: nrese_store::memory::Reading) -> Result<usize> {
    const MAX_DEFAULT: u64 = 8 << 30;
    let floor = nrese_store::DEFAULT_QUERY_CACHE_BYTES as u64;
    let bytes = match input {
        Some(text) => super::units::parse_memory(text, machine)
            .with_context(|| format!("failed to parse {}", names::QUERY_CACHE_BYTES))?
            .unwrap_or(floor),
        None => machine.map_or(floor, |memory| (memory / 50).clamp(floor, MAX_DEFAULT)),
    };
    Ok(bytes as usize)
}

/// The SHACL commit gate: `off` (the default), `report`, or `enforce` at a severity
/// (`violation`, the default, `warning` or `info`).
fn parse_shacl_gate(source: &dyn ConfigSource) -> Result<ShaclGate> {
    let severity = settings::SHACL_GATE_SEVERITY.read_choice(
        source,
        &[
            GateSeverity::Violation,
            GateSeverity::Warning,
            GateSeverity::Info,
        ],
    )?;
    settings::SHACL_GATE.read_choice(
        source,
        &[
            ShaclGate::Off,
            ShaclGate::Report,
            ShaclGate::Enforce(severity),
        ],
    )
}

/// The index of the value of `name` among `choices` (case-insensitive); `None` if unset.
fn choice(source: &dyn ConfigSource, name: &str, choices: &[&str]) -> Result<Option<usize>> {
    let Some(value) = source.get(name) else {
        return Ok(None);
    };
    let value = value.trim().to_ascii_lowercase();
    match choices.iter().position(|c| *c == value) {
        Some(at) => Ok(Some(at)),
        None => bail!(
            "unsupported value '{value}' in {name} (expected {})",
            choices
                .iter()
                .map(|c| format!("'{c}'"))
                .collect::<Vec<_>>()
                .join(" or ")
        ),
    }
}

/// `SERVICE` endpoints: comma-separated IRIs or prefixes, `*` for any; none by default.
fn parse_federation(source: &dyn ConfigSource) -> Result<nrese_store::FederationConfig> {
    let allow = settings::FEDERATION_ALLOW.read_list(source);
    for entry in &allow {
        if entry != "*" && !(entry.starts_with("http://") || entry.starts_with("https://")) {
            bail!(
                "{}: '{entry}' is neither an http(s) endpoint (or prefix) nor '*'",
                settings::FEDERATION_ALLOW.env
            );
        }
    }
    Ok(nrese_store::FederationConfig {
        allow,
        timeout_ms: settings::FEDERATION_TIMEOUT_MS.read_duration_ms(source)?,
        max_rows: settings::FEDERATION_MAX_ROWS.read_usize_trimmed(source)?,
    })
}

/// The share of the machine's memory that all running queries may hold by default.
pub const DEFAULT_TOTAL_QUERY_MEMORY: &str = "50%";

/// The share of the machine's (or the container's) memory the process may hold before
/// long operations stop, by default.
pub const DEFAULT_PROCESS_MEMORY: &str = "75%";

fn parse_process_memory(input: Option<&str>, machine: nrese_store::memory::Reading) -> Result<u64> {
    let text = input.unwrap_or(DEFAULT_PROCESS_MEMORY);
    super::units::parse_memory_limit(text, machine, names::PROCESS_MEMORY_BYTES)
}

/// What a bulk load's quads may take before they are spilled to disk: a size or a share of
/// the memory the server may use, `0` for no limit.
pub const DEFAULT_BULK_LOAD_MEMORY: &str = "25%";

fn parse_bulk_load_memory(
    input: Option<&str>,
    machine: nrese_store::memory::Reading,
) -> Result<u64> {
    let text = input.unwrap_or(DEFAULT_BULK_LOAD_MEMORY);
    super::units::parse_memory_limit(text, machine, names::BULK_LOAD_MEMORY)
}

fn parse_total_query_memory(
    input: Option<&str>,
    machine: nrese_store::memory::Reading,
) -> Result<usize> {
    let text = input.unwrap_or(DEFAULT_TOTAL_QUERY_MEMORY);
    let bytes =
        super::units::parse_memory_limit(text, machine, names::MAX_TOTAL_QUERY_MEMORY_BYTES)?;
    Ok(bytes as usize)
}

/// Unknown values are a startup error rather than a silent switch to another storage mode.
fn parse_store_mode(input: Option<&str>) -> Result<StoreMode> {
    let value = input.unwrap_or(settings::STORE_MODE.default_str());
    match value.to_ascii_lowercase().as_str() {
        "inmemory" | "in-memory" | "memory" => Ok(StoreMode::InMemory),
        "ondisk" | "on-disk" | "disk" | "durable" => Ok(StoreMode::OnDisk),
        unknown => bail!(
            "unsupported value '{unknown}' in {} (expected 'in-memory' or 'on-disk')",
            settings::STORE_MODE.env
        ),
    }
}

#[cfg(test)]
mod tests {
    use nrese_store::{DlAnswers, DlConfig, DlConsistency, StoreMode};

    use super::super::source::KeyValueSource;
    use super::{parse_dl, parse_store_config, parse_store_mode, settings};

    /// Spec: docs/ops/config-reference.md, `reasoner.support_sets` (env
    /// `NRESE_REASONING_SUPPORT_SETS`, default 16): the store keeps the value given, the
    /// largest included (no statement has that many sets: the cap is off).
    #[test]
    fn the_support_sets_setting_reaches_the_store() {
        let cap = |value: Option<&str>| {
            let mut source = KeyValueSource::default();
            if let Some(value) = value {
                source.insert(settings::REASONING_SUPPORT_SETS.env, value);
            }
            parse_store_config(&source, Ok(16 << 30))
                .unwrap()
                .support_sets
        };
        assert_eq!(cap(None), 16);
        assert_eq!(cap(Some("4")), 4);
        assert_eq!(cap(Some(usize::MAX.to_string().as_str())), usize::MAX);
    }

    /// Spec: docs/ops/config-reference.md, `store.reader_corpus_bytes` (default 256 MiB, a
    /// size), `store.reader_walk_slice` (default 1024, at least 1) and
    /// `store.reader_documents_per_probe` (default 10, at least 1): each reaches the store; a
    /// zero where at least 1 is asked is refused, naming its setting. New settings: their
    /// test was written with them.
    #[test]
    fn the_reader_corpus_settings_reach_the_store() {
        let parse = |pairs: &[(&str, &str)]| {
            let mut source = KeyValueSource::default();
            for &(name, value) in pairs {
                source.insert(name, value);
            }
            parse_store_config(&source, Ok(16 << 30))
        };
        let defaults = parse(&[]).unwrap();
        assert_eq!(defaults.reader_corpus_bytes, 256 << 20);
        assert_eq!(
            defaults.reader_corpus_tuning,
            nrese_store::CorpusTuning {
                walk_slice_words: 1024,
                documents_per_probe: 10
            }
        );
        let set = parse(&[
            (settings::READER_CORPUS_BYTES.env, "1GiB"),
            (settings::READER_WALK_SLICE.env, "256"),
            (settings::READER_DOCUMENTS_PER_PROBE.env, "4"),
        ])
        .unwrap();
        assert_eq!(set.reader_corpus_bytes, 1 << 30);
        assert_eq!(
            set.reader_corpus_tuning,
            nrese_store::CorpusTuning {
                walk_slice_words: 256,
                documents_per_probe: 4
            }
        );
        for name in [
            settings::READER_WALK_SLICE.env,
            settings::READER_DOCUMENTS_PER_PROBE.env,
        ] {
            let refused = parse(&[(name, "0")]).map(|_| ()).unwrap_err();
            assert!(refused.to_string().contains(name), "{name}: {refused}");
        }
    }

    #[test]
    fn dl_settings_parse_and_unknown_values_are_errors() {
        let source = KeyValueSource::default();
        assert_eq!(parse_dl(&source).unwrap(), DlConfig::default());
        let mut source = KeyValueSource::default();
        source.insert(settings::DL_ANSWERS.env, "exact");
        source.insert(settings::DL_CONSISTENCY.env, "off");
        source.insert(settings::DL_TIMEOUT_MS.env, "90s");
        source.insert(settings::DL_MEMORY.env, "1GiB");
        source.insert(settings::DL_MAX_CANDIDATES.env, "50");
        source.insert(settings::DL_THREADS.env, "2");
        source.insert(settings::DL_OUTSIDE_PROFILE.env, "dl-part");
        let dl = parse_dl(&source).unwrap();
        assert_eq!(dl.answers, DlAnswers::Exact);
        assert_eq!(dl.consistency, DlConsistency::Off);
        assert_eq!(dl.outside_profile, nrese_store::OutsideProfile::DlPart);
        assert_eq!(dl.timeout, Some(std::time::Duration::from_secs(90)));
        assert_eq!(dl.memory_bytes, Some(1 << 30));
        assert_eq!((dl.max_candidates, dl.threads), (Some(50), 2));
        let mut source = KeyValueSource::default();
        source.insert(settings::DL_ANSWERS.env, "complete");
        assert!(parse_dl(&source).is_err());
    }

    /// Only `0` and `unlimited` mean no budget: a positive budget below one millisecond or
    /// one byte is refused, naming its setting, not read as none; so is one past the range.
    /// Every row is checked; the failures are reported together.
    #[test]
    fn a_dl_budget_below_one_unit_or_past_the_range_is_refused() {
        let mut wrong = Vec::new();
        for (name, value) in [
            (settings::DL_TIMEOUT_MS.env, "0.1ms"),
            (settings::DL_TIMEOUT_MS.env, "0.4"),
            (settings::DL_LOWER_BOUND_TIMEOUT_MS.env, "0.1ms"),
            (settings::DL_MEMORY.env, "0.4"),
            (settings::DL_MEMORY.env, "0.4B"),
            (settings::DL_MEMORY.env, "17179869184GiB"),
            (settings::DL_TIMEOUT_MS.env, "5124095576030432h"),
        ] {
            let mut source = KeyValueSource::default();
            source.insert(name, value);
            match parse_dl(&source) {
                Ok(dl) => wrong.push(format!(
                    "{name}={value}: timeout {:?}, lower-bound timeout {:?}, memory {:?}",
                    dl.timeout, dl.lower_bound_timeout, dl.memory_bytes
                )),
                Err(error) if !format!("{error:#}").contains(name) => {
                    wrong.push(format!("{name}={value}: {error:#} doesn't name it"));
                }
                Err(_) => {}
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Through the DL configuration: a positive budget too small for a float (`0.000…1`) is
    /// refused naming its setting, never loaded as no budget. Every
    /// row is checked.
    #[test]
    fn a_dl_budget_too_small_for_a_float_is_refused() {
        let tiny = format!("0.{}1", "0".repeat(400));
        let mut wrong = Vec::new();
        for (name, value) in [
            (settings::DL_TIMEOUT_MS.env, format!("{tiny}ms")),
            (settings::DL_LOWER_BOUND_TIMEOUT_MS.env, format!("{tiny}ms")),
            (settings::DL_MEMORY.env, format!("{tiny}B")),
        ] {
            let mut source = KeyValueSource::default();
            source.insert(name, &value);
            match parse_dl(&source) {
                Ok(dl) => wrong.push(format!(
                    "{name}: loaded, timeout {:?}, lower-bound timeout {:?}, memory {:?}",
                    dl.timeout, dl.lower_bound_timeout, dl.memory_bytes
                )),
                Err(error) if !format!("{error:#}").contains(name) => {
                    wrong.push(format!("{name}: {error:#} doesn't name it"));
                }
                Err(_) => {}
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn every_dl_budget_takes_a_value_zero_or_unlimited() {
        use std::time::Duration;
        let budgets = [
            settings::DL_TIMEOUT_MS.env,
            settings::DL_MEMORY.env,
            settings::DL_MAX_CANDIDATES.env,
            settings::DL_MAX_NODES.env,
            settings::DL_MAX_BRANCH_POINTS.env,
            settings::DL_MAX_MERGES.env,
            settings::DL_EXPLANATION_TESTS.env,
            settings::DL_LOWER_BOUND_TIMEOUT_MS.env,
            settings::DL_MAX_JOIN.env,
            settings::DL_MAX_JOIN_STEPS.env,
        ];
        let set = |value: &str| {
            let mut source = KeyValueSource::default();
            for name in budgets {
                source.insert(name, value);
            }
            parse_dl(&source).unwrap()
        };
        for none in ["0", "unlimited", "Unlimited"] {
            let dl = set(none);
            assert_eq!(dl.timeout, None, "{none}");
            assert_eq!(dl.lower_bound_timeout, None);
            assert_eq!((dl.memory_bytes, dl.max_candidates), (None, None));
            assert_eq!(
                (dl.max_nodes, dl.max_join, dl.max_join_steps),
                (None, None, None)
            );
            assert_eq!((dl.max_branch_points, dl.max_merges), (None, None));
            assert_eq!(dl.explanation_tests, None);
        }
        let dl = set("7");
        assert_eq!(dl.timeout, Some(Duration::from_millis(7)));
        assert_eq!((dl.memory_bytes, dl.max_nodes), (Some(7), Some(7)));
        assert_eq!((dl.max_branch_points, dl.max_merges), (Some(7), Some(7)));
        // The defaults: the server's time, the candidates, the route thresholds; no
        // memory of a run's own and no deterministic budget.
        let defaults = DlConfig::default();
        assert_eq!(defaults.timeout, Some(Duration::from_secs(30 * 60)));
        assert_eq!(defaults.max_candidates, Some(1_000));
        assert_eq!(defaults.memory_bytes, None);
        assert_eq!(
            (defaults.max_nodes, defaults.max_branch_points),
            (None, None)
        );
        assert_eq!(
            (defaults.max_merges, defaults.explanation_tests),
            (None, None)
        );
    }

    #[test]
    fn store_mode_parser_accepts_aliases() {
        assert_eq!(
            parse_store_mode(Some("memory")).unwrap(),
            StoreMode::InMemory
        );
        assert_eq!(
            parse_store_mode(Some("in-memory")).unwrap(),
            StoreMode::InMemory
        );
        assert_eq!(
            parse_store_mode(Some("on-disk")).unwrap(),
            StoreMode::OnDisk
        );
    }
}
