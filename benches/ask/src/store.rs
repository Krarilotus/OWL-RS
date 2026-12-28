//! The store's level: a store in memory, closed under the question's mode as the server closes one, with its text index. Its
//! result cache is emptied before each query.

use std::path::Path;
use std::sync::Arc;

use nrese_rdf::{Literal, Term, Variable};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql_results::{QueryResultsFormat, QueryResultsParser, SliceQueryResultsParserOutput};
use nrese_store::{
    BulkLoadRequest, GraphTarget, InvalidStatements, MutationPipeline, StoreConfig, StoreService,
};
use nrese_store::{
    QlRewritingMode, QueryResultKind, ReadScope, SolutionsResultFormat, SparqlQueryRequest,
    StoreError,
};
use serde_json::Value;

use crate::answer::{Level, status};
use crate::engine::{self, Failed};
use crate::question::{Mode, Question};

pub struct Store(Arc<StoreService>);

impl Store {
    /// The file loaded and closed; then each update as a commit of its own, which keeps the closure.
    pub fn load(file: Option<&Path>, question: &Question) -> Result<Self, Failed> {
        let mut config = StoreConfig::in_memory();
        let mode = match question.mode {
            Mode::None => ReasoningMode::Disabled,
            Mode::Ql => ReasoningMode::Owl2Ql,
            Mode::Rl | Mode::QlLists => ReasoningMode::Owl2Rl,
            Mode::Dl => ReasoningMode::Owl2Dl,
        };
        if question.mode == Mode::QlLists {
            config.ql_rewriting = QlRewritingMode::On;
        }
        let store = Arc::new(StoreService::new(config)?);
        if let Some(file) = file {
            store.bulk_load(&BulkLoadRequest {
                files: vec![file.to_owned()],
                replace: false,
                graph: GraphTarget::DefaultGraph,
                invalid: Some(InvalidStatements::Strict),
            })?;
        }
        let reasoner = ReasonerConfig::for_mode(mode);
        if let Some(program) = reasoner.materialised_program() {
            store.rematerialise(program)?;
        }
        let pipeline =
            MutationPipeline::new(Arc::clone(&store), Arc::new(ReasonerService::new(reasoner)));
        for text in &question.then {
            pipeline
                .execute_update_str(text)
                .map_err(|e| format!("then: {e}"))?;
        }
        Ok(Self(store))
    }

    fn request(question: &Question, format: SolutionsResultFormat) -> SparqlQueryRequest {
        let reader = question.reader.clone().unwrap_or(ReadScope::All);
        let mut request = SparqlQueryRequest::new(&question.query, reader);
        request.solutions_format = format;
        request.memory_limit = question.settings.memory;
        request
    }
}

impl Level for Store {
    fn ask(
        &self,
        question: &Question,
        row: &mut dyn FnMut(&[Option<Term>]),
    ) -> Result<(Vec<String>, Value), String> {
        self.0.clear_query_cache();
        let result = self
            .0
            .execute_query(&Self::request(question, SolutionsResultFormat::Json))
            .map_err(failure)?;
        let unread = |e: &dyn std::fmt::Display| format!("failed: the result doesn't parse: {e}");
        let mut variables = ["subject", "predicate", "object"]
            .map(str::to_owned)
            .to_vec();
        if matches!(result.kind, QueryResultKind::Graph) {
            for triple in
                RdfParser::from_format(RdfFormat::NTriples).for_reader(result.payload.as_slice())
            {
                let t = triple.map_err(|e| unread(&e))?;
                row(&[
                    Some(t.subject.into()),
                    Some(t.predicate.into()),
                    Some(t.object),
                ]);
            }
        } else {
            let parser = QueryResultsParser::from_format(QueryResultsFormat::Json);
            match parser.for_slice(&result.payload).map_err(|e| unread(&e))? {
                SliceQueryResultsParserOutput::Boolean(holds) => {
                    variables = vec!["ask".to_owned()];
                    row(&[Some(Literal::from(holds).into())]);
                }
                SliceQueryResultsParserOutput::Solutions(solutions) => {
                    variables = solutions
                        .variables()
                        .iter()
                        .map(Variable::as_str)
                        .map(str::to_owned)
                        .collect();
                    for solution in solutions {
                        row(solution.map_err(|e| unread(&e))?.values());
                    }
                }
            }
        }
        // From v1.5.1 on the store's own type, which reads as the engine's.
        let said = match &result.completeness {
            Some(said) => status(Some(said)),
            None => status(None),
        };
        Ok((variables, said))
    }

    fn round(&self, question: &Question) -> Result<(), String> {
        self.0.clear_query_cache();
        let result = self
            .0
            .execute_query(&Self::request(question, SolutionsResultFormat::Tsv))
            .map_err(failure)?;
        std::hint::black_box(result.payload.iter().filter(|byte| **byte == b'\n').count());
        Ok(())
    }
}

fn failure(error: StoreError) -> String {
    match error {
        StoreError::SparqlSyntax(e) => format!("refused: {e}"),
        StoreError::SparqlEvaluation(e) => engine::failure(e),
        e @ StoreError::MemoryLimitWithoutAmounts { .. } => format!("memory: {e}"),
        e => format!("failed: {e}"),
    }
}
