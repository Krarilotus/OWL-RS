use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};

use crate::model::{
    BasicAuthConfig, Cli, Command, GenerateConfig, QueryMixConfig, ReferenceConnection,
    ReferenceKind, ServiceConnectionConfig, WriteScalingConfig,
};

pub fn parse_cli(args: Vec<String>) -> Result<Cli> {
    if args.len() < 2 {
        print_usage();
        bail!("missing command");
    }

    let command_name = args[1].as_str();
    let options = collect_options(&args[2..])?;

    match command_name {
        "write-scaling" => Ok(Cli {
            command: Command::WriteScaling(WriteScalingConfig {
                nrese: options
                    .get("--nrese-base-url")
                    .cloned()
                    .map(ServiceConnectionConfig::new),
                reference: optional_reference_connection(&options)?,
                steps: options
                    .get("--steps")
                    .map(|value| {
                        value
                            .split(',')
                            .map(|step| step.trim().parse::<u64>())
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()?
                    .unwrap_or_else(|| vec![10_000, 100_000, 500_000, 1_000_000]),
                chunk_triples: options
                    .get("--chunk-triples")
                    .map(|value| value.parse::<u64>())
                    .transpose()?
                    .unwrap_or(16_000),
                samples: options
                    .get("--samples")
                    .map(|value| value.parse::<usize>())
                    .transpose()?
                    .unwrap_or(5),
                reset: options
                    .get("--reset")
                    .map(|value| parse_bool(value))
                    .transpose()?
                    .unwrap_or(true),
                report_json_path: options.get("--report-json").map(PathBuf::from),
            }),
        }),
        "query-mix" => Ok(Cli {
            command: Command::QueryMix(QueryMixConfig {
                endpoint: options
                    .get("--endpoint")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("query-mix needs --endpoint <URL>"))?,
                queries: options
                    .get("--queries")
                    .map(PathBuf::from)
                    .ok_or_else(|| anyhow::anyhow!("query-mix needs --queries <DIR>"))?,
                label: options
                    .get("--label")
                    .cloned()
                    .unwrap_or_else(|| "endpoint".to_owned()),
                warmup: options
                    .get("--warmup")
                    .map(|value| value.parse::<usize>())
                    .transpose()?
                    .unwrap_or(1),
                runs: options
                    .get("--runs")
                    .map(|value| value.parse::<usize>())
                    .transpose()?
                    .unwrap_or(5),
                shuffle_seed: match options.get("--order").map(String::as_str) {
                    None | Some("fixed") => None,
                    Some("shuffled") => Some(
                        options
                            .get("--seed")
                            .map(|value| value.parse::<u64>())
                            .transpose()?
                            .unwrap_or(1),
                    ),
                    Some(other) => bail!("--order is fixed or shuffled, not {other}"),
                },
                timeout_s: options
                    .get("--timeout-s")
                    .map(|value| value.parse::<u64>())
                    .transpose()?
                    .unwrap_or(300),
                clients: options
                    .get("--clients")
                    .map(|value| value.parse::<usize>())
                    .transpose()?
                    .unwrap_or(0),
                duration_s: options
                    .get("--duration-s")
                    .map(|value| value.parse::<u64>())
                    .transpose()?
                    .unwrap_or(60),
                interactive_ms: options
                    .get("--interactive-ms")
                    .map(|value| value.parse::<f64>())
                    .transpose()?
                    .unwrap_or(10_000.0),
                update_endpoint: options.get("--update-endpoint").cloned(),
                write_interval_ms: options
                    .get("--write-interval-ms")
                    .map(|value| value.parse::<u64>())
                    .transpose()?
                    .unwrap_or(100),
                write_graph: options.get("--write-graph").cloned(),
                report_json_path: options.get("--report-json").map(PathBuf::from),
            }),
        }),
        "generate" => Ok(Cli {
            command: Command::Generate(GenerateConfig {
                triples: options
                    .get("--triples")
                    .map(|value| value.parse::<u64>())
                    .transpose()?
                    .unwrap_or(1_000_000),
                out: options
                    .get("--out")
                    .map(PathBuf::from)
                    .ok_or_else(|| anyhow::anyhow!("generate needs --out <PATH>"))?,
            }),
        }),
        "help" | "--help" | "-h" => {
            print_usage();
            std::process::exit(0);
        }
        _ => bail!("unknown command: {command_name}"),
    }
}

fn collect_options(args: &[String]) -> Result<BTreeMap<String, String>> {
    let mut options = BTreeMap::new();
    let mut i = 0usize;

    while i < args.len() {
        let key = &args[i];
        if !key.starts_with("--") {
            bail!("unexpected token: {key}");
        }
        if i + 1 >= args.len() {
            bail!("missing value for {key}");
        }
        options.insert(key.clone(), args[i + 1].clone());
        i += 2;
    }

    Ok(options)
}

fn parse_bool(value: &str) -> Result<bool> {
    match value {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => bail!("invalid boolean value: {value}"),
    }
}

fn parse_basic_auth_opt(
    options: &BTreeMap<String, String>,
    key: &str,
) -> Result<Option<BasicAuthConfig>> {
    options
        .get(key)
        .map(|value| parse_basic_auth(value))
        .transpose()
}

fn parse_basic_auth(value: &str) -> Result<BasicAuthConfig> {
    let Some((username, password)) = value.split_once(':') else {
        bail!("invalid basic auth value, expected username:password");
    };
    if username.is_empty() || password.is_empty() {
        bail!("invalid basic auth value, expected non-empty username and password");
    }

    Ok(BasicAuthConfig {
        username: username.to_owned(),
        password: password.to_owned(),
    })
}

fn parse_reference_kind_opt(options: &BTreeMap<String, String>) -> Result<Option<ReferenceKind>> {
    options
        .get("--reference-kind")
        .map(|value| ReferenceKind::parse(value).map_err(|error| anyhow!(error)))
        .transpose()
}

/// A reference endpoint needs both a URL and an engine kind; one without the other is an
/// error rather than a guess.
fn optional_reference_connection(
    options: &BTreeMap<String, String>,
) -> Result<Option<ReferenceConnection>> {
    let kind = parse_reference_kind_opt(options)?;
    let Some(base_url) = options.get("--reference-base-url").cloned() else {
        if kind.is_some() {
            bail!("--reference-kind requires --reference-base-url");
        }
        return Ok(None);
    };
    let kind = kind.ok_or_else(|| {
        anyhow!("--reference-base-url requires --reference-kind <fuseki|graphdb|qlever>")
    })?;

    Ok(Some(ReferenceConnection {
        kind,
        connection: ServiceConnectionConfig {
            basic_auth: parse_basic_auth_opt(options, "--reference-basic-auth")?,
            ..ServiceConnectionConfig::new(base_url)
        },
    }))
}

pub fn print_usage() {
    println!(
        "nrese-bench-harness

USAGE:
  cargo run --manifest-path benches/nrese-bench-harness/Cargo.toml -- generate --out <PATH> [--triples <N>]
  cargo run --manifest-path benches/nrese-bench-harness/Cargo.toml -- query-mix --endpoint <URL> --queries <DIR> [--label <NAME>] [--warmup <N>] [--runs <N>] [--order fixed|shuffled [--seed <N>]] [--timeout-s <S>] [--clients <N> --duration-s <S> --interactive-ms <MS> [--update-endpoint <URL> --write-interval-ms <MS> --write-graph <IRI>]] [--report-json <PATH>]
  cargo run --manifest-path benches/nrese-bench-harness/Cargo.toml -- write-scaling [--nrese-base-url <URL>] [--reference-kind <fuseki|graphdb|qlever> --reference-base-url <URL> [--reference-basic-auth <USER:PASSWORD>]] [--steps <triples,...>] [--chunk-triples <N>] [--samples <N>] [--reset <true|false>] [--report-json <PATH>] (at least one target required)
"
    );
}

#[cfg(test)]
mod tests {
    use crate::model::Command;

    use super::parse_cli;

    #[test]
    fn write_scaling_accepts_reference_only_and_both_targets() {
        for both in [false, true] {
            let mut args = vec![
                "bench",
                "write-scaling",
                "--reference-kind",
                "graphdb",
                "--reference-base-url",
                "http://localhost:7200/repositories/bench",
            ];
            if both {
                args.extend(["--nrese-base-url", "http://localhost:8080"]);
            }
            let cli = parse_cli(args.into_iter().map(str::to_owned).collect()).unwrap();
            let Command::WriteScaling(config) = cli.command else {
                panic!("wrong command");
            };
            assert_eq!(config.nrese.is_some(), both);
            assert!(config.reference.is_some());
        }
    }

    #[test]
    fn reference_url_without_kind_is_rejected() {
        let result = parse_cli(vec![
            "bench".to_owned(),
            "write-scaling".to_owned(),
            "--nrese-base-url".to_owned(),
            "http://127.0.0.1:8080".to_owned(),
            "--reference-base-url".to_owned(),
            "http://127.0.0.1:7200/repositories/r".to_owned(),
        ]);
        let error = result.expect_err("kind is required").to_string();
        assert!(error.contains("--reference-kind"), "{error}");
    }

    #[test]
    fn parses_optional_reference_basic_auth() {
        let cli = parse_cli(vec![
            "bench".to_owned(),
            "write-scaling".to_owned(),
            "--nrese-base-url".to_owned(),
            "http://127.0.0.1:8080".to_owned(),
            "--reference-kind".to_owned(),
            "fuseki".to_owned(),
            "--reference-base-url".to_owned(),
            "http://127.0.0.1:3030/ds".to_owned(),
            "--reference-basic-auth".to_owned(),
            "admin:nrese-admin".to_owned(),
        ])
        .expect("cli");

        match cli.command {
            Command::WriteScaling(config) => {
                let reference = config.reference.expect("reference");
                let auth = reference.connection.basic_auth.expect("basic auth");
                assert_eq!(auth.username, "admin");
                assert_eq!(auth.password, "nrese-admin");
            }
            _ => panic!("expected write-scaling command"),
        }
    }
}
