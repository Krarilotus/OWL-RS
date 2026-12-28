//! The engine's level: `evaluate_query` over a file's data, without a store.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use nrese_engine::{Engine, EngineConfig, Snapshot};
use nrese_exec::Envelope;
use nrese_rdf::{Literal, Term, Variable};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::ql::{Closure, QlRewriting};
use nrese_sparql::{
    QueryEvaluationError, QueryOptions, QueryResults, ServiceResults, Services, UpdateOptions,
};
use nrese_sparql::{apply_update, evaluate_query, ql_report};
use nrese_sparql_syntax::{Query, SparqlParser};
use serde_json::Value;

use crate::answer::{Level, TRIPLE, named, status, triple};
use crate::question::{Mode, Question};
use crate::service::StandIn;

pub struct Data {
    snapshot: Snapshot,
    /// The rewriting without and with the list rules in the closure, each with the schema it has read.
    ql: [Arc<QlRewriting>; 2],
    _engine: Engine,
}

fn services() -> Option<Services> {
    Some(Services(Arc::new(StandIn)))
}

pub type Failed = Box<dyn std::error::Error + Send + Sync>;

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
            let options = UpdateOptions {
                services: services(),
                ..UpdateOptions::default()
            };
            apply_update(&mut tx, &update, &options).map_err(|e| format!("then: {e}"))?;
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
        let mut options = QueryOptions {
            services: services(),
            ..QueryOptions::default()
        };
        if question.settings.memory.is_some() {
            options.resources.memory = Envelope::new(question.settings.memory, None);
        }
        options.ql = match question.mode {
            Mode::None => None,
            Mode::Ql => Some(Arc::clone(&self.ql[0])),
            Mode::QlLists => Some(Arc::clone(&self.ql[1])),
            // The store's (`question::read`).
            Mode::Rl | Mode::Dl => None,
        };
        Ok((query, options))
    }

    /// The answer to an endpoint's request.
    pub fn table(&self, query: &str) -> Result<ServiceResults, Failed> {
        let query = SparqlParser::new().parse_query(query)?;
        let options = QueryOptions {
            services: services(),
            ..QueryOptions::default()
        };
        let mut rows = Vec::new();
        let variables = self.rows(&query, &options, |row| rows.push(row.to_vec()))?;
        Ok(ServiceResults { variables, rows })
    }

    /// Each row of the answer to `row`; the variables.
    fn rows(
        &self,
        query: &Query,
        options: &QueryOptions,
        mut row: impl FnMut(&[Option<Term>]),
    ) -> Result<Vec<Variable>, String> {
        match evaluate_query(&self.snapshot, query, options).map_err(failure)? {
            QueryResults::Solutions(solutions) => {
                let variables = solutions.variables().to_vec();
                for solution in solutions {
                    row(solution.map_err(failure)?.values());
                }
                Ok(variables)
            }
            QueryResults::Boolean(holds) => {
                row(&[Some(Literal::from(holds).into())]);
                Ok(named(&["ask"]))
            }
            QueryResults::Graph(triples) => {
                for t in triples {
                    let t = t.map_err(failure)?;
                    row(&triple(t.subject, t.predicate, t.object));
                }
                Ok(named(&TRIPLE))
            }
        }
    }
}

impl Level for Data {
    fn ask(
        &self,
        question: &Question,
        row: &mut dyn FnMut(&[Option<Term>]),
    ) -> Result<(Vec<Variable>, Value), String> {
        let (query, options) = self.prepared(question)?;
        let variables = self.rows(&query, &options, row)?;
        let report = ql_report(&self.snapshot, &query, &options).map_err(failure)?;
        Ok((
            variables,
            status(report.as_ref().map(|report| &report.completeness)),
        ))
    }

    fn round(&self, question: &Question) -> Result<(), String> {
        let mut rows = 0usize;
        let (query, options) = self.prepared(question)?;
        self.rows(&query, &options, |_| rows += 1)?;
        std::hint::black_box(rows);
        Ok(())
    }
}

pub fn failure(error: QueryEvaluationError) -> String {
    match error {
        QueryEvaluationError::MemoryLimit(e) => format!("memory: {e}"),
        e => format!("failed: {e}"),
    }
}
