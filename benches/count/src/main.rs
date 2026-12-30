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

const USAGE: &str = "usage: nrese-count commit|request|lookup|lateral|rebuild|classify-horn|classify-tableau|classify-values CALLS";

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

/// A query over a ring of nodes, its variables, and its rows as worked out by hand: node numbers.
struct Question {
    text: String,
    variables: &'static [&'static str],
    rows: Vec<Vec<usize>>,
}

/// The question of `case`, over a ring of `nodes`.
fn question(case: &str, nodes: usize) -> Question {
    let (n0, knows) = (inputs::node(0), inputs::iri("knows"));
    let (text, variables, rows): (_, &[_], _) = match case {
        // Whom node 0 knows, under two conditions that both hold: the next two nodes.
        "lookup" => (
            format!("SELECT ?b WHERE {{ {n0} {knows} ?b FILTER(?b != {n0} && isIRI(?b)) }}"),
            &["b"],
            vec![vec![1], vec![2]],
        ),
        // Whom each known node knows, asked for each known node by itself.
        "lateral" => (
            format!("SELECT * WHERE {{ ?a {knows} ?b LATERAL {{ ?b {knows} ?c }} }}"),
            &["a", "b", "c"],
            inputs::two_steps(nodes),
        ),
        // Three patterns that close a triangle.
        _ => (
            format!("SELECT * WHERE {{ ?a {knows} ?b . ?b {knows} ?c . ?c {knows} ?a }}"),
            &["a", "b", "c"],
            inputs::triangles(nodes),
        ),
    };
    Question {
        text,
        variables,
        rows,
    }
}

/// `question` over a ring of `nodes`, asked as a client's request is: parsed, planned, run, its
/// status assessed, its rows written as JSON.
fn ask(nodes: usize, question: &Question, calls: u64) -> Outcome<String> {
    let opened = Opened::new(ReasoningMode::Disabled, &inputs::ring(nodes))?;
    let first = opened.payload(&question.text)?;
    check_rows(&first, question)?;
    let mut last = Vec::new();
    for _ in 0..calls {
        last = opened.payload(&question.text)?;
        if last.len() != first.len() {
            return Err(format!("{} bytes, then {}", first.len(), last.len()));
        }
    }
    check_rows(&last, question)?;
    Ok(format!("rows={}", question.rows.len()))
}

/// Whether `payload` holds exactly the question's rows, each as often as worked out, in any order.
fn check_rows(payload: &[u8], question: &Question) -> Outcome<()> {
    let answer: Value = serde_json::from_slice(payload).map_err(|e| format!("answer: {e}"))?;
    let rows = answer["results"]["bindings"]
        .as_array()
        .ok_or("an answer without rows")?;
    let term = |row: &Value, name: &str| {
        let value = row[name]["value"].as_str().unwrap_or_default();
        format!("<{value}>")
    };
    let mut found: Vec<Vec<String>> = rows
        .iter()
        .map(|row| question.variables.iter().map(|v| term(row, v)).collect())
        .collect();
    let mut expected: Vec<Vec<String>> = question
        .rows
        .iter()
        .map(|row| row.iter().map(|&n| inputs::node(n)).collect())
        .collect();
    found.sort();
    expected.sort();
    match found == expected {
        true => Ok(()),
        false => Err(format!("{} rows, not the ones worked out", found.len())),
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
const VALUES: Expected = ("tableau", 2);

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
        "request" | "lookup" | "lateral" => ask(300, &question(case, 300), calls),
        "rebuild" => rebuild(calls),
        "classify-horn" => classify(&inputs::horn(1500), HORN, calls),
        "classify-tableau" => classify(&inputs::numbers(24, 100), TABLEAU, calls),
        "classify-values" => classify(&inputs::values(2000, 5), VALUES, calls),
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
