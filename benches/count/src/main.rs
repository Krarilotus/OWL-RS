//! One case of the instruction counts (benches/count/README.md): `nrese-count CASE CALLS` loads
//! the case's data into a store in memory, makes CALLS calls, checks what they answered, and
//! prints the answer in one line. The counts are of the whole process; the work of a call is the
//! difference between two numbers of calls, so what every process does alike cancels.
//!
//! Every case goes through the store's public calls, as the server's handlers do.
#![forbid(unsafe_code)]

mod inputs;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::process::ExitCode;
use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{MutationPipeline, ReadScope, StoreConfig, StoreService};
use serde_json::Value;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str =
    "usage: nrese-count commit|request|rebuild|classify-horn|classify-tableau CALLS";

type Outcome<T> = Result<T, String>;

/// A store in memory, written through the mutation pipeline.
struct Opened {
    store: Arc<StoreService>,
    pipeline: MutationPipeline,
}

impl Opened {
    /// A store reasoning in `mode`, holding `triples` (N-Triples lines, each checked to be there),
    /// without a result cache: a repeated request is answered again, not remembered.
    fn new(mode: ReasoningMode, triples: &[String]) -> Outcome<Self> {
        let config = StoreConfig {
            query_cache_bytes: 0,
            ..StoreConfig::in_memory()
        };
        let store = Arc::new(StoreService::new(config).map_err(|e| format!("store: {e}"))?);
        let reasoner = Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode)));
        let opened = Self {
            pipeline: MutationPipeline::new(Arc::clone(&store), reasoner),
            store,
        };
        opened.update(&format!("INSERT DATA {{ {} }}", triples.join("\n")))?;
        if mode == ReasoningMode::Disabled {
            let answer = opened.query("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")?;
            let held = answer["results"]["bindings"][0]["n"]["value"]
                .as_str()
                .map(str::to_owned);
            let given = triples.iter().collect::<HashSet<_>>().len().to_string();
            if held.as_ref() != Some(&given) {
                return Err(format!("{given} statements given, {held:?} held"));
            }
        }
        Ok(opened)
    }

    /// Commits `text`; the revision it published.
    fn update(&self, text: &str) -> Outcome<u64> {
        let report = self.pipeline.execute_update_str(text);
        report
            .map(|r| r.revision)
            .map_err(|e| format!("update: {e}"))
    }

    /// The JSON answer to `text`, unread.
    fn payload(&self, text: &str) -> Outcome<Vec<u8>> {
        let answer = self.store.execute_query_str(text);
        answer.map(|a| a.payload).map_err(|e| format!("query: {e}"))
    }

    fn query(&self, text: &str) -> Outcome<Value> {
        serde_json::from_slice(&self.payload(text)?).map_err(|e| format!("answer: {e}"))
    }

    /// Whether `subject` is in class `class`, inferred or not.
    fn is_in(&self, subject: &str, class: usize) -> Outcome<bool> {
        let ask = format!(
            "ASK {{ {} a {} }}",
            inputs::iri(subject),
            inputs::class(class)
        );
        Ok(self.query(&ask)?["boolean"] == true)
    }
}

/// A chain of 20 classes with 200 members in its lowest, under OWL 2 RL. Each call is two commits:
/// a member's type moves to another subject, its 19 inferred types with it, and back.
const CHAIN: usize = 20;

fn commit(calls: u64) -> Outcome<String> {
    let typed = |x: &str| format!("{} a {}", inputs::iri(x), inputs::class(0));
    let swap = |out: &str, into: &str| {
        format!(
            "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
            typed(out),
            typed(into)
        )
    };
    commit_with(&swap("x0", "z"), &swap("z", "x0"), calls)
}

fn commit_with(there: &str, back: &str, calls: u64) -> Outcome<String> {
    let opened = Opened::new(ReasoningMode::Owl2Rl, &inputs::chain(CHAIN, 200))?;
    let moved = |to_z: bool| -> Outcome<()> {
        match (
            opened.is_in("x0", CHAIN - 1)?,
            opened.is_in("z", CHAIN - 1)?,
        ) {
            (x0, z) if x0 != to_z && z == to_z => Ok(()),
            (x0, z) => Err(format!("moved {to_z}: x0 in the top class {x0}, z {z}")),
        }
    };
    let mut last = opened.update(there)?;
    moved(true)?;
    for text in std::iter::once(back).chain((0..calls).flat_map(|_| [there, back])) {
        let revision = opened.update(text)?;
        if revision <= last {
            return Err(format!("a commit published nothing after revision {last}"));
        }
        last = revision;
    }
    moved(false)?;
    Ok(format!("commits={}", 2 * calls))
}

/// A query of three patterns over a ring of 300 nodes, asked as a client's request is: parsed,
/// planned, run, its status assessed, its 300 rows written as JSON.
fn request(calls: u64) -> Outcome<String> {
    request_over(300, calls)
}

fn request_over(nodes: usize, calls: u64) -> Outcome<String> {
    let opened = Opened::new(ReasoningMode::Disabled, &inputs::ring(nodes))?;
    let knows = inputs::iri("knows");
    let text = format!("SELECT * WHERE {{ ?a {knows} ?b . ?b {knows} ?c . ?c {knows} ?a }}");
    let first = opened.payload(&text)?;
    check_rows(&first, nodes)?;
    let mut last = Vec::new();
    for _ in 0..calls {
        last = opened.payload(&text)?;
        if last.len() != first.len() {
            return Err(format!("{} bytes, then {}", first.len(), last.len()));
        }
    }
    check_rows(&last, nodes)?;
    Ok(format!("rows={}", nodes))
}

/// Whether `payload` holds exactly the triangles of the ring of `nodes`, each row once.
fn check_rows(payload: &[u8], nodes: usize) -> Outcome<()> {
    let answer: Value = serde_json::from_slice(payload).map_err(|e| format!("answer: {e}"))?;
    let rows = answer["results"]["bindings"]
        .as_array()
        .ok_or("an answer without rows")?;
    let term = |row: &Value, name: &str| {
        let value = row[name]["value"].as_str().unwrap_or_default();
        format!("<{value}>")
    };
    let mut found: Vec<[String; 3]> = rows
        .iter()
        .map(|row| ["a", "b", "c"].map(|name| term(row, name)))
        .collect();
    found.sort();
    match found == inputs::triangles(nodes) {
        true => Ok(()),
        false => Err(format!("{} rows, not the ring's triangles", found.len())),
    }
}

/// The inferences of a chain of 32 classes with 64 members, replaced by a full OWL 2 RL closure at
/// each call, as after a bulk load.
fn rebuild(calls: u64) -> Outcome<String> {
    let opened = Opened::new(ReasoningMode::Owl2Rl, &inputs::chain(32, 64))?;
    let program = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl)
        .materialised_program()
        .ok_or("OWL 2 RL without rules")?;
    let mut inferred = None;
    for _ in 0..calls {
        let report = opened
            .store
            .rematerialise(&program)
            .map_err(|e| format!("rebuild: {e}"))?;
        // Each class's superclasses but its direct one (31 * 30 / 2), each member's types but its
        // own (64 * 31); the rules add statements about the schema itself.
        if report.inferred < 465 + 1984 || inferred.is_some_and(|n| n != report.inferred) {
            return Err(format!(
                "{} inferred, before that {inferred:?}",
                report.inferred
            ));
        }
        inferred = Some(report.inferred);
    }
    Ok(format!("inferred={inferred:?}"))
}

/// What a classification must answer: its engine and its number of subsumptions.
type Expected = (&'static str, usize);
const HORN: Expected = ("context-core", 284_399);
const TABLEAU: Expected = ("tableau", 2);

/// The store's classification of `triples`. The store keeps it for the revision, so a process makes
/// one call or none.
fn classify(triples: &[String], expected: Expected, calls: u64) -> Outcome<String> {
    let opened = Opened::new(ReasoningMode::Disabled, triples)?;
    if calls == 0 {
        return Ok("loaded".to_owned());
    } else if calls > 1 {
        return Err("a second classification is the first one, kept".to_owned());
    }
    let report = opened
        .store
        .classify(&ReadScope::All)
        .map_err(|e| format!("classify: {e}"))?;
    let found = (report.engine, report.subsumptions.len());
    check_classes(
        found,
        report.consistency.as_str(),
        report.complete(),
        expected,
    )
}

fn check_classes(
    found: (&str, usize),
    verdict: &str,
    complete: bool,
    expected: Expected,
) -> Outcome<String> {
    match found == expected && verdict == "consistent" && complete {
        true => Ok(format!("engine={} subsumptions={}", found.0, found.1)),
        false => Err(format!(
            "{found:?}, {verdict}, complete {complete}; expected {expected:?}"
        )),
    }
}

fn run(args: &[String]) -> Outcome<String> {
    let [case, calls] = args else {
        return Err(USAGE.to_owned());
    };
    let calls = calls.parse().map_err(|_| USAGE.to_owned())?;
    match case.as_str() {
        "commit" => commit(calls),
        "request" => request(calls),
        "rebuild" => rebuild(calls),
        "classify-horn" => classify(&inputs::horn(1500), HORN, calls),
        "classify-tableau" => classify(&inputs::numbers(24, 100), TABLEAU, calls),
        _ => Err(USAGE.to_owned()),
    }
}

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(answer) => {
            println!("answer {answer}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("nrese-count: {error}");
            ExitCode::FAILURE
        }
    }
}
