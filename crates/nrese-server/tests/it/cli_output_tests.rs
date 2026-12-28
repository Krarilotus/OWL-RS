//! What the one-shot commands write on standard output, run as an operator or a script
//! runs them: with the default logging (no `RUST_LOG`). Their standard output is their
//! result; the log lines (INFO: opening the store) go to standard error.

use std::io::Read;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// An enforcing gate configured to refuse unchecked writes rejects an offline import
/// before opening its RDF file and explains how to opt into unchecked publication.
#[test]
fn shacl_receipt_cli_refuses_an_unchecked_import_before_opening_rdf()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let ontology = dir.path().join("ontology.nt");
    std::fs::write(&ontology, "<urn:preload> <urn:p> <urn:o> .\n")?;
    let output = run(nrese(dir.path(), &data)
        .env("NRESE_SHACL_GATE", "enforce")
        .env("NRESE_GATES_UNDECIDED", "refuse")
        .env("NRESE_ONTOLOGY_PATH", &ontology)
        .arg("load")
        .arg(dir.path().join("absent.nt")))?;
    assert!(!output.status.success());
    for expected in [
        "gates.undecided = mark",
        "NRESE_GATES_UNDECIDED=mark",
        "not validated",
    ] {
        assert!(output.stderr.contains(expected), "{}", output.stderr);
    }
    assert!(!data.exists(), "a refused load opened its configured store");
    Ok(())
}

/// Spec (`docs/ops/backups.md`): a load into a repository's directory comes after the removal of its
/// name is finished: beside a mark of it the command names the mark and makes nothing. Once the mark
/// is gone the load goes through.
#[test]
fn a_load_comes_after_the_removal_of_its_name() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("repositories").join("films");
    let export = dir.path().join("export.nq");
    std::fs::write(&export, "<urn:s> <urn:p> <urn:o> .\n")?;
    std::fs::create_dir(dir.path().join("repositories"))?;
    let load = || {
        run(nrese(dir.path(), &data)
            .args(["load", "--replace"])
            .arg(&export))
    };
    for name in ["~deleted-films", "~removed-films"] {
        let mark = data.with_file_name(name);
        std::fs::write(&mark, "")?;
        let refused = load()?;
        assert!(
            !refused.status.success() && !data.exists(),
            "{name}: loaded"
        );
        assert!(refused.stderr.contains(name), "{}", refused.stderr);
        std::fs::remove_file(&mark)?;
    }
    let loaded = load()?;
    assert!(
        loaded.status.success() && data.exists(),
        "{}",
        loaded.stderr
    );
    Ok(())
}

/// `nrese-server --version` prints the server's name and version, and the source revision
/// the build was given (`NRESE_BUILD_REVISION`, trimmed) when it was given one, and exits.
#[test]
fn version_prints_the_version_and_the_revision_the_build_was_given()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let output = run(nrese(dir.path(), &dir.path().join("data")).arg("--version"))?;
    let expected = match option_env!("NRESE_BUILD_REVISION").map(str::trim) {
        Some(revision) if !revision.is_empty() => {
            format!("nrese-server {} {revision}", env!("CARGO_PKG_VERSION"))
        }
        _ => format!("nrese-server {}", env!("CARGO_PKG_VERSION")),
    };
    println!("--version: {:?}", output.stdout);
    assert_eq!(output.stdout.trim_end(), expected, "{}", output.stderr);
    assert!(output.status.success(), "{}", output.stderr);
    Ok(())
}

/// `--version` takes no other argument: one after it is refused (status 1, its name on
/// standard error) and nothing is printed on standard output.
#[test]
fn version_with_a_further_argument_is_refused() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let output = run(nrese(dir.path(), &dir.path().join("data")).args(["--version", "--bogus"]))?;
    assert_eq!(output.status.code(), Some(1), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(output.stderr.contains("--bogus"), "{}", output.stderr);
    Ok(())
}

/// `--version` whose standard output can't be written (a full device) fails with status 1
/// and an error on standard error, not a panic.
#[cfg(target_os = "linux")]
#[test]
fn version_on_an_unwritable_output_fails_with_an_error() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let full = std::fs::OpenOptions::new().write(true).open("/dev/full")?;
    let output = nrese(dir.path(), &dir.path().join("data"))
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(full)
        .stderr(Stdio::piped())
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("Error: "), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    Ok(())
}

/// The longest one command on an empty store may take.
const LIMIT: Duration = Duration::from_secs(120);

/// This build's binary on an on-disk store in `data`, without reasoning, with the default
/// logging, run in `dir` (no `.env` of the checkout).
fn nrese(dir: &Path, data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nrese-server"));
    command
        .current_dir(dir)
        .env_remove("RUST_LOG")
        // Plain log lines in the failure messages.
        .env("NO_COLOR", "1")
        .env("NRESE_STORE_MODE", "on-disk")
        .env("NRESE_DATA_DIR", data)
        .env("NRESE_REASONING_MODE", "disabled");
    command
}

struct Output {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

/// Runs `command` to its end, its standard output and standard error kept apart; killed
/// and an error if it runs longer than [`LIMIT`].
fn run(command: &mut Command) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (sender, received) = mpsc::channel();
    let streams: [Box<dyn Read + Send>; 2] = [
        Box::new(child.stdout.take().expect("piped")),
        Box::new(child.stderr.take().expect("piped")),
    ];
    for (index, mut stream) in streams.into_iter().enumerate() {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes);
            let _ = sender.send((index, String::from_utf8_lossy(&bytes).into_owned()));
        });
    }
    let until = Instant::now() + LIMIT;
    let mut texts = [String::new(), String::new()];
    for _ in 0..texts.len() {
        match received.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok((index, text)) => texts[index] = text,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("still running after {LIMIT:?}").into());
            }
        }
    }
    let status = child.wait()?;
    let [stdout, stderr] = texts;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[test]
fn ql_load_exits_with_its_owl_verdict() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("empty-domain.nt");
    std::fs::write(
        &source,
        "<http://www.w3.org/2002/07/owl#Thing> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://www.w3.org/2002/07/owl#Nothing> .\n",
    )?;
    let output = run(nrese(dir.path(), &dir.path().join("data"))
        .env("NRESE_REASONING_MODE", "owl2-ql")
        .env("NRESE_QL_CONSISTENCY", "on")
        .arg("load")
        .arg(source))?;
    assert!(!output.status.success(), "{}", output.stdout);
    assert!(output.stderr.contains("inconsistent"), "{}", output.stderr);
    Ok(())
}

/// Spec: a replica's one-shot query can read either OWL 2 QL marker produced
/// by its primary. A different ruleset or changed user rules cannot use that marker.
#[test]
fn ql_replica_query_checks_the_retained_primary_marker() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("facts.nt");
    let rules = dir.path().join("rules.n3");
    std::fs::write(&source, "<urn:x> <urn:p> <urn:y> .\n")?;
    let p_to_q = "{ ?x <urn:p> ?y } => { ?x <urn:q> ?y } .\n";
    for (primary, replica) in [("off", "on"), ("on", "off")] {
        let data = dir.path().join(primary);
        std::fs::write(&rules, p_to_q)?;
        let loaded = run(nrese(dir.path(), &data)
            .env("NRESE_REASONING_MODE", "owl2-ql")
            .env("NRESE_REASONING_RULES", &rules)
            .env("NRESE_QL_CONSISTENCY", primary)
            .arg("load")
            .arg(&source))?;
        assert!(loaded.status.success(), "{}", loaded.stderr);
        let query = |mode: &str| {
            run(nrese(dir.path(), &data)
                .env("NRESE_REASONING_MODE", mode)
                .env("NRESE_REASONING_RULES", &rules)
                .env("NRESE_QL_CONSISTENCY", replica)
                .env("NRESE_REPLICATION_MODE", "replica")
                .env("NRESE_REPLICATION_PRIMARY", "http://127.0.0.1:1")
                .args([
                    "query",
                    "--format",
                    "json",
                    "ASK { <urn:x> <urn:q> <urn:y> }",
                ]))
        };
        let accepted = query("owl2-ql")?;
        assert!(accepted.status.success(), "{}", accepted.stderr);
        let result: serde_json::Value = serde_json::from_str(&accepted.stdout)?;
        assert_eq!(result["boolean"], true);
        let other_ruleset = query("owl2-rl")?;
        assert!(!other_ruleset.status.success());
        assert!(
            other_ruleset.stderr.contains("other rules or semantics"),
            "{}",
            other_ruleset.stderr
        );
        std::fs::write(&rules, "{ ?x <urn:p> ?y } => { ?x <urn:r> ?y } .\n")?;
        let changed_rules = query("owl2-ql")?;
        assert!(!changed_rules.status.success());
        assert!(
            changed_rules.stderr.contains("other rules or semantics"),
            "{}",
            changed_rules.stderr
        );
    }
    Ok(())
}

/// Spec: printing a query reports its OWL 2 QL answer status when a basis
/// exists, and withholds certification on a store that has never been reasoned.
#[test]
fn ql_print_query_uses_the_stored_basis() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let query = "ASK { <urn:x> a <urn:B> }";
    let cli = |setting| {
        let mut command = nrese(dir.path(), &data);
        command
            .env("NRESE_REASONING_MODE", "owl2-ql")
            .env("NRESE_QL_CONSISTENCY", setting);
        command
    };
    let empty = run(cli("off").args(["print-query", query]))?;
    assert!(empty.status.success(), "{}", empty.stderr);
    assert_eq!(
        empty.stdout.lines().next(),
        Some("# NRESE completeness: not-certified"),
    );
    let source = dir.path().join("facts.nt");
    std::fs::write(
        &source,
        "<urn:A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:B> .\n\
         <urn:x> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <urn:A> .\n",
    )?;
    for (setting, expected) in [("off", "sound-only"), ("on", "complete")] {
        let load = run(cli(setting).args(["load", "--replace"]).arg(&source))?;
        assert!(load.status.success(), "{}", load.stderr);
        let printed = run(cli(setting).args(["print-query", query]))?;
        assert!(printed.status.success(), "{}", printed.stderr);
        let header = printed.stdout.lines().next().unwrap();
        assert!(
            header.starts_with(&format!("# NRESE completeness: {expected}; regime=owl2-ql")),
            "{header}"
        );
        assert_eq!(
            header.contains("consistency-not-assessed"),
            setting == "off"
        );
    }
    Ok(())
}

/// Spec: the printed query uses OWL 2 RL semantics over a non-QL store,
/// including inverse properties that the RDFS closure does not derive.
#[test]
fn ql_print_query_over_rdfs_reports_owl2_rl() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let source = dir.path().join("facts.nt");
    std::fs::write(
        &source,
        "<urn:p> <http://www.w3.org/2002/07/owl#inverseOf> <urn:q> .\n\
         <urn:a> <urn:p> <urn:b> .\n",
    )?;
    let cli = || {
        let mut command = nrese(dir.path(), &data);
        command.env("NRESE_REASONING_MODE", "rdfs");
        command
    };
    let loaded = run(cli().arg("load").arg(source))?;
    assert!(loaded.status.success(), "{}", loaded.stderr);
    let printed = run(cli().args(["print-query", "ASK { <urn:b> <urn:q> <urn:a> }"]))?;
    assert!(printed.status.success(), "{}", printed.stderr);
    let header = printed.stdout.lines().next().unwrap();
    assert!(header.contains("; regime=owl2-rl"), "{header}");
    Ok(())
}

/// Spec (`nrese_sparql::ql::print`'s module doc: "Where several axioms each give a reason for
/// one choice …, the reason given is … the same in every load order"): two functional
/// properties, each making equality inexpressible, loaded in either order into a store of
/// their own, give `print-query` the same reasons on standard error.
#[test]
fn print_query_reasons_are_the_same_in_every_load_order() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let functional = |p: &str| {
        format!(
            "<{p}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/2002/07/owl#ObjectProperty> .\n\
             <{p}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/2002/07/owl#FunctionalProperty> .\n"
        )
    };
    let (f, g) = (functional("urn:ex:f"), functional("urn:ex:g"));
    let mut reasons = Vec::new();
    for (name, text) in [("fg", format!("{f}{g}")), ("gf", format!("{g}{f}"))] {
        let source = dir.path().join(format!("{name}.nt"));
        std::fs::write(&source, text)?;
        let data = dir.path().join(name);
        let cli = || {
            let mut command = nrese(dir.path(), &data);
            command.env("NRESE_REASONING_MODE", "rdfs");
            command
        };
        let loaded = run(cli().arg("load").arg(&source))?;
        assert!(loaded.status.success(), "{}", loaded.stderr);
        let printed = run(cli().args(["print-query", "ASK { <urn:ex:a> <urn:ex:f> ?o }"]))?;
        assert_eq!(printed.status.code(), Some(2), "{name}: {}", printed.stdout);
        // The reasons follow their heading; the log lines before it name the store's path.
        let told: Vec<String> = (printed.stderr.lines())
            .skip_while(|line| !line.starts_with("not expressible"))
            .map(str::to_owned)
            .collect();
        assert!(!told.is_empty(), "{name}: {}", printed.stderr);
        reasons.push(told);
    }
    assert_eq!(reasons[0], reasons[1]);
    Ok(())
}

/// Spec: the Owl 2 QL startup setting takes its value from the file,
/// then the environment, then the command line, and rejects invalid input.
#[test]
fn ql_consistency_startup_setting_precedence() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("clash.nt");
    std::fs::write(
        &source,
        "<http://www.w3.org/2002/07/owl#Thing> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://www.w3.org/2002/07/owl#Nothing> .\n",
    )?;
    let config = dir.path().join("server.toml");
    std::fs::write(&config, "[reasoner]\nql_consistency = \"on\"\n")?;
    for (name, env, overrides, succeeds, message) in [
        ("file", None, None, false, "inconsistent"),
        ("env", Some("off"), None, true, "not-assessed"),
        (
            "cli",
            Some("off"),
            Some("reasoner.ql_consistency=on"),
            false,
            "inconsistent",
        ),
        (
            "invalid",
            None,
            Some("reasoner.ql_consistency=sometimes"),
            false,
            "sometimes",
        ),
    ] {
        let mut command = nrese(dir.path(), &dir.path().join(name));
        command
            .env("NRESE_REASONING_MODE", "owl2-ql")
            .env_remove("NRESE_QL_CONSISTENCY")
            .arg("load")
            .arg("--config")
            .arg(&config);
        if let Some(value) = env {
            command.env("NRESE_QL_CONSISTENCY", value);
        }
        if let Some(value) = overrides {
            command.args(["--set", value]);
        }
        if succeeds {
            command.env("NRESE_TEST_REQUIRE_SKIPPED_QL", "1");
        }
        let output = run(command.arg(&source))?;
        assert_eq!(
            output.status.success(),
            succeeds,
            "{name}: {}",
            output.stderr
        );
        let text = if succeeds {
            output.stdout
        } else {
            output.stderr
        };
        assert!(text.contains(message), "{name}: {text}");
    }
    Ok(())
}

#[cfg(feature = "fault-points")]
#[test]
fn published_answer_followup_cli_reports_quarantine_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("mixed.nt");
    let upload = "<urn:a> <urn:p> \"one\" .\nthis is not a statement\n_:b <urn:p> \"two\" .\n";
    std::fs::write(&file, upload)?;
    let mut command = nrese(dir.path(), &dir.path().join("data"));
    command
        .env("NRESE_TEST_FAIL_QUARANTINE_COMMIT", "1")
        .arg("load")
        .arg(&file);
    eprintln!("{command:?}\nUpload:\n{upload}");
    let output = run(&mut command)?;
    eprintln!("{}\n{}", output.status, output.stderr);
    let detail = "Error: the load completed at published revision 1. Its quarantine record couldn't be kept: simulated failure. Don't load it again.";
    assert!(
        output.stderr.lines().any(|line| line == detail),
        "{}",
        output.stderr
    );
    assert!(!output.status.success(), "{}", output.status);
    Ok(())
}

#[cfg(feature = "fault-points")]
#[test]
fn quarantine_failure_without_publication_says_load_again() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("invalid.nt");
    std::fs::write(&file, "this is not a statement\n")?;
    let mut command = nrese(dir.path(), &dir.path().join("data"));
    command
        .env("NRESE_TEST_FAIL_QUARANTINE_COMMIT", "1")
        .arg("load")
        .arg(&file);
    let output = run(&mut command)?;
    let detail = "Error: the load published nothing. The quarantine record couldn't be kept: simulated failure. It's safe to load it again once the cause is resolved.";
    assert_eq!(
        output
            .stderr
            .lines()
            .filter(|line| line.contains("simulated failure"))
            .collect::<Vec<_>>(),
        [detail],
        "{}",
        output.stderr
    );
    assert!(!output.status.success(), "{}", output.status);
    Ok(())
}

/// The load whose file the store kept in the quarantine of the data directory `data`, the
/// only file there; a run's `stderr` is shown if there isn't exactly one.
#[cfg(feature = "fault-points")]
fn kept_load(data: &std::path::Path, stderr: &str) -> std::io::Result<String> {
    let kept = std::fs::read_dir(data.join("quarantine"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    let loads = kept
        .iter()
        .filter_map(|name| name.strip_prefix("load-")?.strip_suffix(".jsonl"))
        .collect::<Vec<_>>();
    let [load] = loads[..] else {
        panic!("{kept:?}\n{stderr}");
    };
    Ok(load.to_owned())
}

/// A load that published nothing, whose quarantine file was placed but couldn't be made
/// durable or taken back: the error names the load and says when loading it again is safe.
#[cfg(feature = "fault-points")]
#[test]
fn kept_quarantine_without_publication_says_when_to_load_again()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("invalid.nt");
    std::fs::write(&file, "this is not a statement\n")?;
    let data = dir.path().join("data");
    let mut command = nrese(dir.path(), &data);
    command
        .env("NRESE_TEST_FAIL_QUARANTINE_REMOVAL", "1")
        .arg("load")
        .arg(&file);
    let output = run(&mut command)?;
    let load = kept_load(&data, &output.stderr)?;
    let lines = output
        .stderr
        .lines()
        .filter(|line| line.starts_with("Error:"))
        .collect::<Vec<_>>();
    let [line] = lines[..] else {
        panic!("{}", output.stderr);
    };
    assert_eq!(
        line,
        format!(
            "Error: the load published nothing. The quarantine record couldn't be kept: the quarantine's directory sync failed (a test's). This load's quarantine may have been kept as quarantine/load-{load}.jsonl in the server's data directory. If that file is there, don't load it again. If it isn't, loading it again is safe. If the server restarts before you load it again, check again."
        )
    );
    assert!(!output.status.success(), "{}", output.status);
    Ok(())
}

/// A load that published, whose quarantine file was placed but not made durable: the error
/// names the load whose records stay listed, the one whose file the store kept.
#[cfg(feature = "fault-points")]
#[test]
fn published_load_names_its_kept_quarantine() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("mixed.nt");
    std::fs::write(
        &file,
        "<urn:a> <urn:p> \"one\" .\nthis is not a statement\n",
    )?;
    let data = dir.path().join("data");
    let mut command = nrese(dir.path(), &data);
    command
        .env("NRESE_TEST_FAIL_QUARANTINE_SYNC", "1")
        .arg("load")
        .arg(&file);
    let output = run(&mut command)?;
    let load = kept_load(&data, &output.stderr)?;
    let detail = format!(
        "Error: the load completed at published revision 1. Its quarantine record couldn't be kept: the quarantine's directory sync failed (a test's). This load's records are listed under load ID {load}, but a power loss may lose them. Don't load it again."
    );
    assert!(
        output.stderr.lines().any(|line| line == detail),
        "{}",
        output.stderr
    );
    assert!(!output.status.success(), "{}", output.status);
    Ok(())
}

/// Spec (docs/ops/server-setup.md, the command `load`: with reasoning on, it derives the
/// inferences again after the files' statements are committed): so it does where the load is
/// published and its quarantine record couldn't be kept, which it then reports. Where the
/// rebuild fails too, it reports both.
#[cfg(feature = "fault-points")]
#[test]
fn a_published_load_without_its_quarantine_record_has_its_inferences()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("mixed.nt");
    std::fs::write(
        &file,
        "<urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> .\n\
         <urn:a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <urn:C> .\n\
         this is not a statement\n",
    )?;
    let load = |data: &Path, memory: Option<&str>| {
        let mut command = nrese(dir.path(), data);
        command
            .env("NRESE_REASONING_MODE", "rdfs")
            .env("NRESE_TEST_FAIL_QUARANTINE_COMMIT", "1")
            .arg("load")
            .arg(&file);
        if let Some(memory) = memory {
            command.env("NRESE_PROCESS_MEMORY_BYTES", memory);
        }
        run(&mut command)
    };
    let unkept = "Error: the load completed at published revision 1. Its quarantine record couldn't be kept: simulated failure. Don't load it again.";

    let data = dir.path().join("data");
    let output = load(&data, None)?;
    let store = nrese_store::StoreService::new(nrese_store::StoreConfig::on_disk(&data))?;
    let answer = store.execute_query_str("ASK { <urn:a> a <urn:D> }")?;
    let answer = String::from_utf8(answer.payload)?;
    assert!(answer.contains("true"), "{answer}\n{}", output.stderr);
    assert!(!output.status.success(), "{}", output.status);
    let told = output.stderr.lines().find(|l| l.starts_with("Error:"));
    assert_eq!(told, Some(unkept), "{}", output.stderr);

    // Without a readable process memory no limit can stop the rebuild.
    if nrese_exec::memory::READS_MEMORY {
        let output = load(&dir.path().join("limited"), Some("1MiB"))?;
        assert!(!output.status.success(), "{}", output.status);
        for expected in [unkept, "The rebuild of the inferences didn't complete"] {
            assert!(output.stderr.contains(expected), "{}", output.stderr);
        }
    }
    Ok(())
}

/// The files below `dir`, with their contents.
fn contents(
    dir: &Path,
) -> std::io::Result<std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>> {
    let (mut files, mut dirs) = (std::collections::BTreeMap::new(), vec![dir.to_owned()]);
    while let Some(next) = dirs.pop() {
        for entry in std::fs::read_dir(next)? {
            let path = entry?.path();
            match path.is_dir() {
                true => dirs.push(path),
                false => drop(files.insert(path.clone(), std::fs::read(&path)?)),
            }
        }
    }
    Ok(files)
}

/// Spec (docs/ops/http-api.md, `GET /api/v1/repositories`: stored settings of the default
/// repository that fail their checks stop the server's start; docs/ops/server-setup.md,
/// `check-config` fails when the configuration is invalid): with a word that names no choice
/// in its `repository.json`, every command that takes these settings refuses, names the file,
/// the word and the repair, and leaves the data directory as it was.
#[test]
fn stored_settings_with_an_unknown_word_are_refused_before_anything_is_touched()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let file = dir.path().join("one.nt");
    std::fs::write(&file, "<urn:a> <urn:p> <urn:b> .\n")?;
    let loaded = run(nrese(dir.path(), &data).arg("load").arg(&file))?;
    assert!(loaded.status.success(), "{}", loaded.stderr);
    let load = ["load", file.to_str().ok_or("a path that is no text")?];
    let commands: [&[&str]; 4] = [&["check-config"], &["query", "ASK {}"], &load, &[]];
    let mut wrong = Vec::new();
    for (setting, word) in [
        ("search_scope", "readers"),
        ("ql_rewriting", "onn"),
        ("outside_profile", "dl-parts"),
    ] {
        let settings = serde_json::json!({ setting: word });
        std::fs::write(data.join("repository.json"), settings.to_string())?;
        let before = contents(&data)?;
        for command in commands {
            // Another reasoning than the store's: a command that went on would derive.
            let output = run(nrese(dir.path(), &data)
                .env("NRESE_REASONING_MODE", "rdfs")
                .env("NRESE_BIND_ADDR", "127.0.0.1:0")
                .args(command))?;
            let named = [
                setting,
                word,
                "repository.json",
                "Repair or remove the file",
            ]
            .iter()
            .all(|part| output.stderr.contains(part));
            let untouched = contents(&data)? == before;
            if output.status.success() || !named || !untouched {
                wrong.push(format!(
                    "{setting}, {command:?}: {}, named {named}, untouched {untouched}\n{}",
                    output.status, output.stderr
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// A load whose rebuild of the inferences meets the process's memory limit, with only errors
/// logged: the error names the revision the load published and says not to load it again, and
/// the store holds the data at that revision. A load that published nothing claims no revision.
#[test]
fn a_load_whose_rebuild_fails_names_its_revision() -> Result<(), Box<dyn std::error::Error>> {
    if !nrese_exec::memory::READS_MEMORY {
        // No process limit can be enforced on this target: nothing to stop.
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let stored = "<urn:a> <urn:p> <urn:b> .\n";
    for (name, content, expected) in [
        (
            "new.nt",
            format!("{stored}_:c <urn:p> <urn:b> .\n"),
            "Error: the load completed at published revision 1. Don't load it again. The rebuild of the inferences didn't complete",
        ),
        (
            "known.nt",
            stored.to_owned(),
            "Error: reasoning after the bulk load failed",
        ),
    ] {
        let file = dir.path().join(name);
        std::fs::write(&file, content)?;
        let output = run(nrese(dir.path(), &data)
            .env("RUST_LOG", "error")
            .env("NRESE_REASONING_MODE", "rdfs")
            .env("NRESE_PROCESS_MEMORY_BYTES", "1MiB")
            .arg("load")
            .arg(&file))?;
        assert_eq!(output.status.code(), Some(1), "{name}: {}", output.stderr);
        assert!(
            output.stderr.contains("at the process's memory limit"),
            "{name}: the rebuild wasn't stopped at the limit: {}",
            output.stderr
        );
        let told = output
            .stderr
            .lines()
            .find(|line| line.starts_with("Error:"));
        assert_eq!(told, Some(expected), "{name}: {}", output.stderr);
        let store = nrese_store::StoreService::new(nrese_store::StoreConfig::on_disk(&data))?;
        assert_eq!(store.current_revision(), 1, "{name}");
        assert_eq!(store.stats()?.quad_count, 2, "{name}");
    }
    Ok(())
}

/// Spec (docs/design/owl2-dl.md, `dl.answers`): with `dl.answers = exact`, `query` refuses what
/// the server refuses: an answer OWL 2 DL doesn't certify, here one the rules derive from an
/// annotation property's domain. Nothing is printed on standard output.
#[test]
fn query_refuses_an_answer_that_isnt_exact_under_owl2_dl() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("annotations.ttl");
    std::fs::write(
        &source,
        "@prefix : <http://example.com/> .
         @prefix owl: <http://www.w3.org/2002/07/owl#> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         :note a owl:AnnotationProperty ; rdfs:domain :C .
         :C a owl:Class . :x a owl:NamedIndividual ; :note :v . :v a owl:NamedIndividual .\n",
    )?;
    let data = dir.path().join("data");
    let command = |answers: &str| {
        let mut command = nrese(dir.path(), &data);
        command
            .env("NRESE_REASONING_MODE", "owl2-dl")
            .env("NRESE_DL_ANSWERS", answers);
        command
    };
    let loaded = run(command("exact").arg("load").arg(&source))?;
    assert!(loaded.status.success(), "{}", loaded.stderr);
    let ask = "ASK { <http://example.com/x> a <http://example.com/C> }";
    let refused = run(command("exact").args(["query", "--format", "json", ask]))?;
    assert!(!refused.status.success(), "answered: {}", refused.stdout);
    assert!(refused.stdout.is_empty(), "{}", refused.stdout);
    assert!(
        refused.stderr.contains("proven complete"),
        "{}",
        refused.stderr
    );
    let sound = run(command("sound").args(["query", "--format", "json", "ASK {}"]))?;
    assert!(sound.status.success(), "{}", sound.stderr);
    Ok(())
}

/// `query --format json`: standard output is one SPARQL 1.1 JSON results document (`ASK {}`
/// is true), nothing before or after it; the INFO lines are on standard error.
#[test]
fn query_json_output_is_the_results_document_alone() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let output =
        run(nrese(dir.path(), &dir.path().join("data"))
            .args(["query", "--format", "json", "ASK {}"]))?;
    assert!(
        output.status.success(),
        "{}:\n{}\n{}",
        output.status,
        output.stdout,
        output.stderr
    );
    let document: serde_json::Value = serde_json::from_str(&output.stdout).map_err(|error| {
        format!(
            "standard output is not one JSON document ({error}):\n{}",
            output.stdout
        )
    })?;
    assert_eq!(
        document["boolean"],
        serde_json::Value::Bool(true),
        "{document}"
    );
    // Still logged, elsewhere.
    assert!(output.stderr.contains("INFO"), "{}", output.stderr);
    Ok(())
}

/// `print-query` against the configured store: standard output starts with its
/// completeness comment, then the query (its documented output).
#[test]
fn print_query_output_starts_with_its_completeness_comment()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let output = run(nrese(dir.path(), &dir.path().join("data"))
        .args(["print-query", "SELECT ?s WHERE { ?s a <urn:C> }"]))?;
    assert!(
        output.status.success(),
        "{}:\n{}\n{}",
        output.status,
        output.stdout,
        output.stderr
    );
    assert!(
        output.stdout.starts_with("# NRESE completeness: "),
        "{}",
        output.stdout
    );
    Ok(())
}

/// An annotation property's domain, disjoint with its subject's class: the OWL 2 RL rules
/// clash (prp-dom on the annotation), while OWL 2 DL gives the axiom no meaning there.
const ANNOTATION_CLASH: &str = "<http://example.com/note> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/2002/07/owl#AnnotationProperty> .
<http://example.com/note> <http://www.w3.org/2000/01/rdf-schema#domain> <http://example.com/C> .
<http://example.com/C> <http://www.w3.org/2002/07/owl#disjointWith> <http://example.com/D> .
<http://example.com/x> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.com/D> .
<http://example.com/x> <http://example.com/note> \"v\" .
";

/// Under `owl2-dl`, `load` of [`ANNOTATION_CLASH`] into a fresh on-disk store fails, and
/// says what is known: the rules' clash, which this release doesn't decide, not an
/// inconsistency.
#[test]
fn load_of_a_clash_owl2_dl_reads_differently_fails_as_undecided()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("annotation-clash.nt");
    std::fs::write(&file, ANNOTATION_CLASH)?;
    let output = run(nrese(dir.path(), &dir.path().join("data"))
        .env("NRESE_REASONING_MODE", "owl2-dl")
        .arg("load")
        .arg(&file))?;
    assert!(
        !output.status.success()
            && output
                .stderr
                .contains("annotation-property axioms or a punned name")
            && !output.stderr.contains("inconsistent under"),
        "{}:\n{}\n{}",
        output.status,
        output.stdout,
        output.stderr
    );
    Ok(())
}

/// Pins the current `--help` output and exit status byte-for-byte before config refactors.
#[test]
fn help_output_is_pinned() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let output = run(Command::new(env!("CARGO_BIN_EXE_nrese-server"))
        .current_dir(dir.path())
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .arg("--help"))?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, "");
    assert_eq!(output.stderr, "Error: unsupported argument: \"--help\"\n");
    Ok(())
}

/// Spec (docs/limits.md, SHACL): a load can store shapes that don't compile, and
/// `nrese-server load` warns of them; of shapes that compile it says nothing.
#[test]
fn a_load_warns_of_shapes_that_dont_compile() -> Result<(), Box<dyn std::error::Error>> {
    for (path, warned) in [("<urn:p>", false), ("\"bad\"", true)] {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("shapes.ttl");
        let shape = "<urn:S> a <http://www.w3.org/ns/shacl#PropertyShape>";
        let path = format!("<http://www.w3.org/ns/shacl#path> {path}");
        std::fs::write(&source, format!("{shape} ; {path} .\n"))?;
        let loaded = run(nrese(dir.path(), &dir.path().join("data"))
            .args(["load", "--graph", nrese_store::DEFAULT_SHAPES_GRAPH])
            .arg(&source))?;
        assert!(loaded.status.success(), "{}", loaded.stderr);
        let warning = "warning: the stored shapes don't compile: shape <urn:S>";
        let told = loaded.stderr.contains(warning);
        assert_eq!(told, warned, "{path}: {}", loaded.stderr);
    }
    Ok(())
}
