//! The engine's level: `evaluate_query` over a file's data, without a store.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use nrese_engine::{Engine, EngineConfig, Snapshot};
use nrese_exec::Envelope;
use nrese_rdf::{Literal, Term};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::ql::{Closure, QlRewriting};
use nrese_sparql::{QueryEvaluationError, QueryOptions, QueryResults, UpdateOptions};
use nrese_sparql::{apply_update, evaluate_query, ql_report};
use nrese_sparql_syntax::{Query, SparqlParser};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::callgrind::Counter;
use crate::question::{Mode, Question, Want};

pub struct Data {
    snapshot: Snapshot,
    /// The rewriting without and with the list rules in the closure, each with the schema it has read.
    ql: [Arc<QlRewriting>; 2],
    _engine: Engine,
}

type Failed = Box<dyn std::error::Error + Send + Sync>;

impl Data {
    /// The file's statements in one commit, compacted; then each update in a commit of its own.
    pub fn load(file: Option<&Path>, then: &[String]) -> Result<Self, Failed> {
        let config = EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        };
        let engine = Engine::new(config)?;
        if let Some(path) = file {
            let extension = path.extension().unwrap_or_default().to_string_lossy();
            let format =
                RdfFormat::from_extension(&extension).ok_or("a file of no known format")?;
            let mut tx = engine.transaction();
            for quad in RdfParser::from_format(format).for_reader(BufReader::new(File::open(path)?))
            {
                tx.insert(quad?.as_ref());
            }
            tx.commit()?;
            engine.compact();
        }
        for text in then {
            let update = SparqlParser::new()
                .parse_update(text)
                .map_err(|e| format!("then: {e}"))?;
            let mut tx = engine.transaction();
            apply_update(&mut tx, &update, &UpdateOptions::default())
                .map_err(|e| format!("then: {e}"))?;
            tx.commit()?;
        }
        let ql = [false, true].map(|lists| Arc::new(QlRewriting::new(Closure { lists })));
        Ok(Self {
            snapshot: engine.snapshot(),
            ql,
            _engine: engine,
        })
    }

    fn prepared(&self, question: &Question) -> Result<(Query, QueryOptions), String> {
        let query = SparqlParser::new()
            .parse_query(&question.query)
            .map_err(|e| format!("refused: {e}"))?;
        let mut options = QueryOptions::default();
        if question.settings.memory.is_some() {
            options.resources.memory = Envelope::new(question.settings.memory, None);
        }
        options.ql = match question.mode {
            Mode::None => None,
            Mode::Ql => Some(Arc::clone(&self.ql[0])),
            Mode::QlLists => Some(Arc::clone(&self.ql[1])),
        };
        Ok((query, options))
    }

    /// The query, from its text to its last row; the variables.
    fn run(
        &self,
        question: &Question,
        mut row: impl FnMut(&[Option<Term>]),
    ) -> Result<Vec<String>, String> {
        let (query, options) = self.prepared(question)?;
        match evaluate_query(&self.snapshot, &query, &options).map_err(failure)? {
            QueryResults::Solutions(solutions) => {
                let variables = solutions
                    .variables()
                    .iter()
                    .map(|v| v.as_str().to_owned())
                    .collect();
                for solution in solutions {
                    row(solution.map_err(failure)?.values());
                }
                Ok(variables)
            }
            QueryResults::Boolean(holds) => {
                row(&[Some(Literal::from(holds).into())]);
                Ok(vec!["ask".to_owned()])
            }
            QueryResults::Graph(triples) => {
                for triple in triples {
                    let t = triple.map_err(failure)?;
                    row(&[
                        Some(t.subject.into()),
                        Some(t.predicate.into()),
                        Some(t.object),
                    ]);
                }
                Ok(["subject", "predicate", "object"]
                    .map(str::to_owned)
                    .to_vec())
            }
        }
    }

    /// The question's answer, as the fields of its line.
    pub fn answer(&self, question: &Question, counter: Option<&Counter>) -> Result<Value, String> {
        let wanted = question.want.contains(&Want::Rows);
        let (mut rows, mut hashed) = (Vec::new(), Vec::new());
        let variables = self.run(question, |row| {
            let written = row
                .iter()
                .map(|term| term.as_ref().map(ToString::to_string));
            // A blank node has another label in each version.
            let alike = written.clone().map(|term| match term {
                Some(term) if term.starts_with("_:") => "_:".to_owned(),
                term => term.unwrap_or_default(),
            });
            hashed.push(alike.collect::<Vec<_>>().join("\u{1f}"));
            if wanted {
                rows.push(written.collect::<Vec<_>>());
            }
        })?;
        let number = hashed.len();
        hashed.sort_unstable();
        hashed.push(variables.join("\u{1f}"));
        let hash: String = Sha256::digest(hashed.join("\n"))
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut line = json!({"rows": number, "hash": hash, "status": null});
        if question.mode != Mode::None {
            let (query, options) = self.prepared(question)?;
            if let Some(report) = ql_report(&self.snapshot, &query, &options).map_err(failure)? {
                line["status"] = report.completeness.as_str().into();
                line["reasons"] = report
                    .completeness
                    .reasons
                    .iter()
                    .map(ToString::to_string)
                    .collect();
            }
        }
        if wanted {
            line["variables"] = json!(variables);
            line["answer"] = json!(rows);
        }
        if question.want.contains(&Want::Count) {
            let counter = counter.ok_or("count: only through benches/ask/count.sh")?;
            line["count"] = json!(counter.count(question.rounds.map_or(5, u64::from), &|| {
                let mut rows = 0usize;
                let done = self.run(question, |_| rows += 1);
                std::hint::black_box((rows, done.is_ok()));
            })?);
        }
        Ok(line)
    }
}

fn failure(error: QueryEvaluationError) -> String {
    match error {
        QueryEvaluationError::MemoryLimit(e) => format!("memory: {e}"),
        e => format!("failed: {e}"),
    }
}
