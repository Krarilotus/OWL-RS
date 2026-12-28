//! One gated write path (review v2 §3, L1): every public write goes through the mutation
//! pipeline, and a front-end other than SPARQL writes through its extension point
//! ([`DeltaPlanner`]) with the same gates.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nrese_engine::Transaction;
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Triple};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    DEFAULT_SHAPES_GRAPH, DeltaPlanner, GateSeverity, MutationCommand, MutationCommitReport,
    MutationError, MutationKind, MutationPipeline, MutationTicket, ReadScope, Requester, ShaclGate,
    StoreConfig, StoreError, StoreService, UpdateContext, WriteScope,
};

const EX: &str = "http://example.com/";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

/// A property graph's `CREATE (a:Label)-[:rel {since}]->(b)`, as a front-end other than
/// SPARQL would plan it (the RDF 1.2 reifier mapping): the node's label, the edge, its
/// reifier and the edge's property.
#[derive(Debug)]
struct CreateEdge {
    from: &'static str,
    label: &'static str,
    rel: &'static str,
    to: &'static str,
    since: i64,
}

impl DeltaPlanner for CreateEdge {
    fn name(&self) -> &str {
        "create-edge"
    }

    fn plan(
        &self,
        tx: &mut Transaction<'_>,
        _requester: &Requester,
        context: &UpdateContext<'_>,
    ) -> Result<(), StoreError> {
        assert!(!context.cancellation().is_cancelled());
        let (from, rel, to) = (ex(self.from), ex(self.rel), ex(self.to));
        let reifier = ex(&format!("{}-{}-{}", self.from, self.rel, self.to));
        let reifies =
            NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
        let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
        let edge = Triple::new(from.clone(), rel.clone(), to.clone());
        for quad in [
            Quad::new(
                from.clone(),
                rdf_type,
                ex(self.label),
                GraphName::DefaultGraph,
            ),
            Quad::new(from, rel, to, GraphName::DefaultGraph),
            Quad::new(reifier.clone(), reifies, edge, GraphName::DefaultGraph),
            Quad::new(
                reifier,
                ex("since"),
                Literal::from(self.since),
                GraphName::DefaultGraph,
            ),
        ] {
            tx.insert(quad.as_ref());
        }
        Ok(())
    }
}

fn create(from: &'static str, label: &'static str, to: &'static str) -> MutationCommand {
    MutationCommand::Delta(Arc::new(CreateEdge {
        from,
        label,
        rel: "knows",
        to,
        since: 2020,
    }))
}

fn holds(pipeline: &MutationPipeline, pattern: &str) -> bool {
    let answer = pipeline
        .store()
        .execute_query_str(&format!("PREFIX ex: <{EX}> ASK {{ {pattern} }}"))
        .expect("ask");
    String::from_utf8(answer.payload).unwrap().contains("true")
}

/// A front-end's write is gated as a SPARQL update is: committed with its inferences
/// maintained, refused outside its requester's write scope, rejected when it makes the
/// data inconsistent or breaks a shape, and not committed once cancelled. Nothing of a
/// refused write is visible.
#[test]
fn front_end_writes_go_through_every_gate() {
    let store = StoreService::new(StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let pipeline = MutationPipeline::new(
        Arc::new(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Rl,
        ))),
    );
    pipeline
        .execute_update_str(&format!(
            "PREFIX ex: <{EX}> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             PREFIX owl: <http://www.w3.org/2002/07/owl#> PREFIX sh: <http://www.w3.org/ns/shacl#>
             INSERT DATA {{ ex:Person rdfs:subClassOf ex:Agent . ex:Person owl:disjointWith ex:Robot .
                 GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ ex:Shape a sh:NodeShape ;
                     sh:targetClass ex:Thing ; sh:property [ sh:path ex:name ; sh:minCount 1 ] }} }}"
        ))
        .expect("schema and shapes");

    // Committed, with its inferences: alice is an agent.
    let owner = Requester::all();
    let report = pipeline
        .apply(
            create("alice", "Person", "bob"),
            &owner,
            &MutationTicket::new(),
        )
        .expect("committed");
    assert!(matches!(report, MutationCommitReport::Applied { revision } if revision > 0));
    assert!(holds(&pipeline, "ex:alice a ex:Agent"));
    assert!(holds(
        &pipeline,
        "?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( ex:alice ex:knows ex:bob )>> ; ex:since 2020"
    ));

    // Outside the requester's write scope: refused, as the front-end's kind.
    let public_only = Requester::new(
        ReadScope::All,
        WriteScope::Graphs(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                prefixes: vec!["urn:g:public".to_owned()],
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        })),
    );
    let refused = pipeline.apply(
        create("carol", "Person", "bob"),
        &public_only,
        &MutationTicket::new(),
    );
    assert!(
        matches!(
            refused,
            Err(MutationError::Store {
                kind: MutationKind::Delta,
                source: StoreError::Forbidden(_)
            })
        ),
        "{refused:?}"
    );
    assert!(!holds(&pipeline, "ex:carol ?p ?o"));

    // Inconsistent under the reasoning: rejected.
    let robot = pipeline.apply(
        create("alice", "Robot", "dave"),
        &owner,
        &MutationTicket::new(),
    );
    assert!(
        matches!(robot, Err(MutationError::Rejected(_))),
        "{robot:?}"
    );
    assert!(!holds(&pipeline, "ex:alice ex:knows ex:dave"));

    // A shape broken: a thing without a name.
    let shape = pipeline.apply(
        create("erin", "Thing", "bob"),
        &owner,
        &MutationTicket::new(),
    );
    assert!(
        matches!(shape, Err(MutationError::Rejected(_))),
        "{shape:?}"
    );
    assert!(!holds(&pipeline, "ex:erin ?p ?o"));

    // Cancelled before the commit: nothing committed.
    let ticket = MutationTicket::new();
    ticket.cancel();
    let cancelled = pipeline.apply(create("frank", "Person", "bob"), &owner, &ticket);
    assert!(
        matches!(cancelled, Err(MutationError::Cancelled)),
        "{cancelled:?}"
    );
    assert!(!holds(&pipeline, "ex:frank ?p ?o"));
}

/// Every `.rs` file under `dir`, its path relative to `root`.
fn sources(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(root, &path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push((name, std::fs::read_to_string(&path).unwrap()));
        }
    }
}

/// Program selection, assessment and replica entailment share one setting decision.
#[test]
fn checkout_ql_setting_has_one_decider() {
    let crates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    for krate in ["nrese-store", "nrese-server"] {
        let root = crates.join(krate);
        let mut files = Vec::new();
        sources(&root, &root.join("src"), &mut files);
        for (file, source) in files {
            let allowed: &[&str] = match (krate, file.as_str()) {
                ("nrese-store", "src/config.rs") => &[
                    "pub ql_consistency: QlConsistency,",
                    "ql_consistency: QlConsistency::Off,",
                    "self.ql_consistency = setting;",
                    "if self.ql_consistency == QlConsistency::Off",
                ],
                ("nrese-store", "src/lib.rs") => &["mod ql_consistency;"],
                ("nrese-store", "src/service.rs") => {
                    &["#[path = \"ql_consistency/process_memory_tests.rs\"]"]
                }
                ("nrese-server", "src/config/pinning_tests.rs") => {
                    &["ql_consistency: QlConsistency::Off,"]
                }
                ("nrese-server", "src/config/settings.rs") => &["\"reasoner.ql_consistency\","],
                ("nrese-server", "src/config/store_env.rs") => {
                    &["ql_consistency: settings::QL_CONSISTENCY.read_choice("]
                }
                _ => &[],
            };
            let mentions: Vec<_> = source
                .lines()
                .map(str::trim)
                .filter(|line| {
                    !line.starts_with("//")
                        && line
                            .replace("crate::ql_consistency", "")
                            .replace("ql_consistency::", "")
                            .split(|c: char| !c.is_alphanumeric() && c != '_')
                            .any(|token| token == "ql_consistency")
                })
                .collect();
            assert_eq!(
                mentions, allowed,
                "{krate}/{file}: setting reads belong in StoreConfig"
            );
            // The decider lives in the config; the program it compiles is the same under
            // either setting, so the config itself needs no decision.
            if krate == "nrese-store" && file == "src/config.rs" {
                assert!(
                    source.contains("fn ql_assessment_mode("),
                    "{file} must hold the decider"
                );
            }
            if krate == "nrese-store"
                && matches!(file.as_str(), "src/service.rs" | "src/entailment.rs")
            {
                assert!(
                    source.contains(".ql_assessment_mode("),
                    "{file} must use the decider"
                );
            }
        }
    }
}

/// `text` without its test modules, `#[cfg(test)] mod x { … }` at the margin.
fn product(text: &str) -> String {
    let mut lines = text.lines().peekable();
    let mut kept = String::new();
    while let Some(line) = lines.next() {
        let module = |line: &&str| line.starts_with("mod ") && line.ends_with('{');
        if line == "#[cfg(test)]" && lines.peek().is_some_and(module) {
            lines.by_ref().find(|line| *line == "}");
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

/// The product builds a write path with `MutationPipeline::open`, which brings the inferences
/// in line first. `MutationPipeline::new`, which doesn't, is called only by the catalogue's
/// change of a repository's rules, twice: after the new inferences, or the old ones again,
/// were made.
#[test]
fn checkout_only_a_change_of_rules_builds_a_pipeline_without_settling_the_inferences() {
    let crates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut calls = Vec::new();
    for krate in ["nrese-store", "nrese-server"] {
        let root = crates.join(krate);
        let mut files = Vec::new();
        sources(&root, &root.join("src"), &mut files);
        for (name, text) in files {
            let tests = name.ends_with("tests.rs") || name.contains("/tests/");
            let count = product(&text).matches("MutationPipeline::new(").count();
            if !tests && count > 0 {
                calls.push((format!("{krate}/{name}"), count));
            }
        }
    }
    assert_eq!(calls, [("nrese-store/src/catalog.rs".to_owned(), 2)]);
}

/// The signature line of the function around line `at` of `lines`.
fn enclosing_fn<'a>(lines: &[&'a str], at: usize) -> &'a str {
    lines[..=at]
        .iter()
        .rev()
        .map(|line| line.trim_start())
        .find(|line| {
            let line = line
                .strip_prefix("pub(crate) ")
                .or_else(|| line.strip_prefix("pub(super) "))
                .or_else(|| line.strip_prefix("pub "))
                .unwrap_or(line);
            line.starts_with("fn ") || line.starts_with("async fn ")
        })
        .unwrap_or("")
}

/// No public method of the store or the server commits a transaction outside the
/// mutation pipeline (the review's L1): an engine commit outside `mutation/pipeline.rs`
/// is in a function private to its crate, and the store's ungated writes for its own
/// system graphs and scratch stores (`*_ungated`) are called only where listed. Bulk
/// loads, rematerialisation and a replica's log commit through operations of their own
/// (`bulk_load`, `rematerialise`, `apply_replication_log`), not transactions.
#[test]
fn checkout_no_public_method_commits_outside_the_pipeline() {
    let crates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in ["nrese-store", "nrese-server"] {
        let root = crates.join(krate);
        let mut found = Vec::new();
        sources(&root, &root.join("src"), &mut found);
        files.extend(
            found
                .into_iter()
                .map(|(name, text)| (format!("{krate}/{name}"), text)),
        );
    }
    assert!(files.len() > 50, "{} files", files.len());
    let mut commits = 0;
    for (name, text) in &files {
        let lines: Vec<&str> = text.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if code.contains(".commit()") {
                commits += 1;
                let signature = enclosing_fn(&lines, at);
                assert!(
                    name == "nrese-store/src/mutation/pipeline.rs"
                        || !signature.starts_with("pub fn")
                            && !signature.starts_with("pub async fn"),
                    "{name}:{}: a public function commits past the pipeline: {signature}",
                    at + 1
                );
            }
        }
        let past = writes_past_the_gates(name, text);
        assert!(past.is_empty(), "{}", past.join("\n"));
    }
    // The pipeline's two commits, the store's own write and its ontology preload at least.
    assert!(commits >= 4, "{commits} commits found");
}

/// The lines of source `name`, holding `text`, that write past the gates where `name` may
/// not: a call of an ungated write (`*_ungated`) outside the listed callers, or of the
/// service's private writers past the gates (`*_past_gates`) outside the system store and
/// the unit tests' shim.
fn writes_past_the_gates(name: &str, text: &str) -> Vec<String> {
    const UNGATED_CALLERS: &[&str] = &[
        "nrese-store/src/service.rs",
        "nrese-store/src/access/control.rs",
        "nrese-store/src/access/queries.rs",
        "nrese-store/src/draft_check.rs",
        // Unit tests.
        "nrese-store/src/dl/classification.rs",
        "nrese-store/src/dl/bounds_memory_tests.rs",
        "nrese-store/src/dl/lower_tests.rs",
        // A premise written under a process-memory limit its own gated write would meet.
        "nrese-store/src/entailment_memory_tests.rs",
        // Data no pipeline commit wrote: U1's first build is a read's (its lock tests).
        "nrese-store/src/dl/bounds_lock_tests.rs",
        // ... and a prior state written without a commit, so that U1 gives up on a read, as
        // the lock tests' first build does, before a commit gives a SHACL property content.
        "nrese-store/src/dl/bounds_shapes_tests.rs",
        // ... and its cold build beside the query-ontology cache (N1).
        "nrese-store/src/dl/query_tests.rs",
        // ... and the U1 a cold read keeps, before any commit (dictionary lifecycle V1, item 5).
        "nrese-store/src/dl/source_tests.rs",
        "nrese-store/src/query_executor_tests.rs",
        // Shapes written without the gate, to follow the shapes count through each writer.
        "nrese-store/src/shacl_gate_state_tests.rs",
        // Shapes stored without the gate, so that a gate under `refuse` starts from them.
        "nrese-store/src/shacl_obligations_tests.rs",
        // An access state from before ids, as an upgraded store holds it (SYN-64).
        "nrese-store/src/access/tests/identity.rs",
    ];
    let lines: Vec<&str> = text.lines().collect();
    // The service's unit-test shim: the line before the function's is `#[cfg(test)]`.
    let in_test_shim = |at: usize| {
        let signature = enclosing_fn(&lines, at);
        let start = lines[..=at]
            .iter()
            .rposition(|line| line.trim_start() == signature)
            .unwrap_or(0);
        signature == "pub(crate) fn update_ungated("
            && start > 0
            && lines[start - 1].trim() == "#[cfg(test)]"
    };
    let mut found = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let code = line.split("//").next().unwrap_or("");
        if code.contains("fn ") {
            continue;
        }
        if code.contains("_ungated(") && !UNGATED_CALLERS.contains(&name) {
            found.push(format!(
                "{name}:{}: an ungated write outside the store's own: {}",
                at + 1,
                line.trim()
            ));
        }
        let past_gates_caller = name == "nrese-store/src/service/system_store.rs"
            || name == "nrese-store/src/service.rs" && in_test_shim(at);
        if code.contains("_past_gates(") && !past_gates_caller {
            found.push(format!(
                "{name}:{}: a write past the gates outside the system store: {}",
                at + 1,
                line.trim()
            ));
        }
    }
    found
}

/// The store's private writers past the gates (`*_past_gates`) are called by the system
/// store alone, and by the unit tests' shim in the service: the check finds a call anywhere
/// else, in the service's other functions too.
#[test]
fn a_write_past_the_gates_outside_the_system_store_is_found() {
    let elsewhere =
        "fn write_elsewhere(store: &StoreService) {\n    store.update_past_gates(&request);\n}\n";
    let other_function =
        "    fn write_elsewhere(&self) {\n        self.update_past_gates(request)\n    }\n";
    for (name, text) in [
        ("nrese-store/src/service/elsewhere.rs", elsewhere),
        ("nrese-store/src/service.rs", other_function),
    ] {
        assert_eq!(writes_past_the_gates(name, text).len(), 1, "{name}");
    }
    let wrapper = "    pub(crate) fn update_ungated(&self) {\n        self.0.update_past_gates(request)\n    }\n";
    let shim = "    #[cfg(test)]\n    pub(crate) fn update_ungated(\n        &self,\n    ) {\n        self.update_past_gates(request)\n    }\n";
    for (name, text) in [
        ("nrese-store/src/service/system_store.rs", wrapper),
        ("nrese-store/src/service.rs", shim),
    ] {
        assert_eq!(
            writes_past_the_gates(name, text),
            Vec::<String>::new(),
            "{name}"
        );
    }
}

/// Which statements and inferences a read sees is decided in one place, `scopes/`
/// (docs/ARCHITECTURE.md §2.1): a rule repeated elsewhere is a route that can answer a reader
/// from graphs another route withholds. This counts three spellings per file, against the uses
/// known to choose a status, a refusal or a way to compute, whose list only gets shorter. It
/// supports a review and doesn't replace one: a use swapped for another in the same file, or an
/// accessor of another name, gets past it.
#[test]
fn what_a_read_sees_is_decided_in_scopes_alone() {
    const LEFT: [(&str, &str, usize); 5] = [
        (".inference_scope", "src/service.rs", 7),
        // The access rules, which say it.
        (".inferred_by_support", "src/access/mod.rs", 1),
        (".inferred_by_support", "src/dl/query/mod.rs", 3),
        (".inferred_by_support", "src/service.rs", 2),
        // How a view of the store's closure is computed.
        (".inferred_by_support", "src/support.rs", 1),
    ];
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    sources(&root, &root.join("src"), &mut files);
    assert!(files.len() > 50, "{} files", files.len());
    let mut wrong = Vec::new();
    for (name, text) in &files {
        if name.starts_with("src/scopes/") || name.ends_with("_tests.rs") {
            continue;
        }
        for asked in [".inference_scope", ".inferred_by_support", "Reading::of("] {
            let ends = |rest: &str| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_');
            let found = text
                .lines()
                .map(|line| line.split("//").next().unwrap_or(""))
                .flat_map(|code| {
                    code.match_indices(asked)
                        .filter(|(at, _)| asked.ends_with('(') || ends(&code[at + asked.len()..]))
                })
                .count();
            let left = LEFT
                .iter()
                .find(|(what, file, _)| *what == asked && file == name)
                .map_or(0, |(.., number)| *number);
            if found != left {
                wrong.push(format!("{name}: {asked} {found} times, {left} listed"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
