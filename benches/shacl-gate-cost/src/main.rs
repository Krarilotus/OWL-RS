use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, rulesets::Ruleset};
use nrese_store::{
    BulkLoadRequest, CancellationToken, DEFAULT_SHAPES_GRAPH, GateSeverity, GraphTarget,
    MutationCommand, MutationCommitReport, MutationPipeline, MutationTicket, ReadScope, Requester,
    ShaclGate, ShaclValidationRequest, SparqlUpdateRequest, StoreConfig, StoreService,
};
use serde_json::json;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const TARGETS: usize = 100_000;
const SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";
const SHAPE: &str = r#"
    PREFIX sh: <http://www.w3.org/ns/shacl#>
    <urn:trace:S> a sh:NodeShape ;
        sh:targetSubjectsOf <urn:trace:tag> ;
        sh:property [ sh:path <urn:trace:name> ; sh:minCount 1 ] .
"#;

fn store(class: usize) -> MutationPipeline {
    let dir = tempfile::tempdir().expect("temporary data");
    let data = dir.path().join("data.nt");
    let shapes = dir.path().join("shapes.ttl");
    {
        let mut file = BufWriter::new(File::create(&data).expect("fixture file"));
        for i in 1..class {
            writeln!(file, "<urn:trace:c0> <{SAME_AS}> <urn:trace:c{i}> .").unwrap();
        }
        for i in 0..TARGETS {
            writeln!(file, "<urn:trace:x{i}> <urn:trace:tag> <urn:trace:yes> .").unwrap();
            writeln!(file, r#"<urn:trace:x{i}> <urn:trace:name> "ok" ."#).unwrap();
        }
        file.flush().unwrap();
    }
    std::fs::write(&shapes, SHAPE).expect("shape file");

    // SHACL_GATE_COST_STORE=DIR: an on-disk store in DIR with the union default graph, as the
    // server ran in the HTTP measurement; the caller owns DIR. Unset: in memory.
    let base = match std::env::var_os("SHACL_GATE_COST_STORE") {
        Some(dir) => StoreConfig {
            union_default_graph: true,
            ..StoreConfig::on_disk(dir)
        },
        None => StoreConfig::in_memory(),
    };
    let store = Arc::new(
        StoreService::new(StoreConfig {
            equality_by_representatives: true,
            equality_compact: true,
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            ..base
        })
        .expect("store"),
    );
    let reasoner = Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
        ReasoningMode::Owl2Rl,
    )));
    for (path, graph, expected) in [
        (
            data,
            GraphTarget::DefaultGraph,
            2 * TARGETS + class.saturating_sub(1),
        ),
        (
            shapes,
            GraphTarget::NamedGraph(DEFAULT_SHAPES_GRAPH.into()),
            5,
        ),
    ] {
        let load = store
            .bulk_load(&BulkLoadRequest {
                files: vec![path],
                replace: false,
                graph,
                invalid: None,
            })
            .expect("load fixture");
        assert!(
            load.published && load.quarantined == 0 && load.inserted == expected as u64,
            "{load:?}"
        );
    }
    store
        .rematerialise(Ruleset::Owl2Rl)
        .expect("materialise fixture");
    MutationPipeline::new(store, reasoner)
}

fn full(pipeline: &MutationPipeline, class: usize) {
    let validation = pipeline
        .store()
        .validate_shacl(
            &ReadScope::All,
            &ShaclValidationRequest::default(),
            &CancellationToken::default(),
        )
        .expect("Full validation");
    assert!(
        validation.applicable && validation.report.conforms(),
        "class={class}: unexpected Full result {validation:?}"
    );
}

/// The generated data is conforming. The writes leave the target statements and all their
/// names intact, so Full introduces no findings on any transition.
fn write(pipeline: &MutationPipeline, statement: &str) -> (u128, u128) {
    let before = pipeline.store().current_revision();
    let requester = Requester::all();
    let ticket = MutationTicket::new();
    let command = MutationCommand::Update(SparqlUpdateRequest::new(format!(
        "INSERT DATA {{ {statement} }}"
    )));
    let started = Instant::now();
    let result = pipeline.apply(command, &requester, &ticket);
    let commit_ns = started.elapsed().as_nanos();
    let gate = nrese_store::bench_gate_sample();
    let (gate_ns, findings) =
        gate.unwrap_or_else(|| panic!("missing gate report for {statement}: {result:?}"));
    assert!(
        findings.is_empty(),
        "gate differs from expected Full for {statement}: {findings}"
    );
    assert!(
        matches!(&result, Ok(MutationCommitReport::Applied { revision }) if *revision > before),
        "expected a committed write for {statement}: {result:?}"
    );
    (commit_ns, gate_ns)
}

struct Perf {
    control: File,
    ack: BufReader<File>,
}

impl Perf {
    fn open(dir: &Path) -> Self {
        Self {
            control: OpenOptions::new()
                .write(true)
                .open(dir.join("control"))
                .unwrap(),
            ack: BufReader::new(File::open(dir.join("ack")).unwrap()),
        }
    }

    fn command(&mut self, command: &str) {
        writeln!(self.control, "{command}").unwrap();
        let mut response = String::new();
        self.ack.read_line(&mut response).unwrap();
        // perf's acknowledgement can arrive with a NUL byte beside it ("\0ack").
        assert_eq!(
            response.trim_matches(|c: char| c == '\0' || c.is_whitespace()),
            "ack"
        );
    }
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert!(
        (4..=5).contains(&args.len()),
        "usage: shacl-gate-cost SIDE CLASS CONTROLS MEMBERS [PERF_DIR]"
    );
    let [side, class, controls, members, ..] = args.as_slice() else {
        unreachable!()
    };
    let class: usize = class.parse().expect("class size");
    let controls: usize = controls.parse().expect("control writes");
    let members: usize = members.parse().expect("member writes");
    assert!(matches!(class, 0 | 50_000 | 150_000) && controls > 0);
    let mut perf = args.get(4).map(|dir| Perf::open(Path::new(dir)));
    assert!(perf.is_none() || members == 0);

    let started = Instant::now();
    let pipeline = store(class);
    full(&pipeline, class);
    eprintln!(
        "{}",
        json!({"class": class, "setup_seconds": started.elapsed().as_secs_f64()})
    );
    write(
        &pipeline,
        "<urn:trace:note> <urn:trace:noted> <urn:trace:a0> .",
    );
    for (kind, writes) in [("control", controls), ("member", members)] {
        for i in 1..=writes {
            let statement = if kind == "control" {
                format!("<urn:trace:note> <urn:trace:noted> <urn:trace:a{i}> .")
            } else {
                format!(r#"<urn:trace:c7> <urn:trace:name> "w{i}" ."#)
            };
            if let Some(perf) = &mut perf {
                perf.command("enable");
            }
            let (commit_ns, gate_ns) = write(&pipeline, &statement);
            if let Some(perf) = &mut perf {
                perf.command("disable");
            }
            println!(
                "{}",
                json!({
                    "side": side, "class": class, "kind": kind, "write": i,
                    "commit_ns": commit_ns, "gate_ns": gate_ns, "outcome": "admitted",
                })
            );
            if side == "line" && kind == "member" && commit_ns >= 120_000_000_000 {
                full(&pipeline, class);
                eprintln!("line member write took at least two minutes; stopping the comparison");
                std::process::exit(42);
            }
        }
    }
    full(&pipeline, class);
}
