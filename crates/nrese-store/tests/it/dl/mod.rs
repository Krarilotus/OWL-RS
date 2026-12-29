//! The `owl2-dl` mode (docs/design/owl2-dl.md §8), through the store's normal interfaces.

mod annotations;
mod answer_domain;
mod bounds;
mod cache_admission;
pub(crate) mod classification;
pub(crate) mod consistency;
mod counterexample_witness;
mod data_equality;
mod dataset_reasons;
mod datatypes;
mod deep_expressions;
mod deleted_spelling;
mod double_complement;
mod entailment;
mod existential_refutation;
mod explain;
mod gap;
mod gates;
mod ground_conclusions;
mod held;
mod identity;
mod ill_typed_upper_bound;
mod islands;
mod keys;
mod left_out;
mod left_out_words;
mod long_chain;
mod membership;
mod mode;
mod model_labels;
mod named_rows;
mod outside;
mod outside_the_map;
mod plans;
mod premise;
mod queries;
mod repeated_list_member;
mod representatives;
mod reserved_names;
mod review;
mod role_order_gap;
mod role_regularity;
mod routing;
mod safety;
mod shapes;
mod shared_expressions;
mod speculative;
mod symmetric_chains;
mod u1_limits;
mod undecided;
mod unequal_patterns;
mod versions;

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    DlConfig, MutationCommand, MutationError, MutationPipeline, MutationTicket, Requester,
    SparqlUpdateRequest, StoreConfig, StoreService,
};

pub const PREFIXES: &str = "PREFIX : <http://example.com/> \
     PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
     PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// A store running the `owl2-dl` mode with `dl`.
pub fn pipeline_with(dl: DlConfig) -> MutationPipeline {
    pipeline_of(StoreConfig {
        dl,
        ..crate::support::in_memory_store_config()
    })
}

/// A store opened with `config`, running the `owl2-dl` mode.
pub fn pipeline_of(config: StoreConfig) -> MutationPipeline {
    let store = StoreService::new(config).expect("store");
    MutationPipeline::new(
        Arc::new(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    )
}

pub fn pipeline() -> MutationPipeline {
    pipeline_with(DlConfig::default())
}

/// Commits `INSERT DATA { data }` (Turtle-style, with [`PREFIXES`]).
pub fn insert(pipeline: &MutationPipeline, data: &str) -> Result<u64, MutationError> {
    insert_with(pipeline, data, &MutationTicket::new())
}

/// [`insert`] under `ticket`, whose cancellation stops the commit's work.
pub fn insert_with(
    pipeline: &MutationPipeline,
    data: &str,
    ticket: &MutationTicket,
) -> Result<u64, MutationError> {
    update_with(pipeline, &format!("INSERT DATA {{ {data} }}"), ticket)
}

/// Commits a SPARQL update (with [`PREFIXES`]); the revision after it.
pub fn update(pipeline: &MutationPipeline, update: &str) -> Result<u64, MutationError> {
    update_with(pipeline, update, &MutationTicket::new())
}

fn update_with(
    pipeline: &MutationPipeline,
    update: &str,
    ticket: &MutationTicket,
) -> Result<u64, MutationError> {
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{update}"))),
            &Requester::all(),
            ticket,
        )
        .map(|report| match report {
            nrese_store::MutationCommitReport::Applied { revision } => revision,
            other => panic!("an update reports Applied, not {other:?}"),
        })
}

/// Whether `ASK { pattern }` holds over what the store's reads see.
pub fn ask(pipeline: &MutationPipeline, pattern: &str) -> bool {
    let result = pipeline
        .store()
        .execute_query_str(&format!("{PREFIXES}ASK {{ {pattern} }}"))
        .expect("ask");
    String::from_utf8(result.payload)
        .expect("utf8")
        .contains("true")
}

/// A DL answer's status as the tests read it: the shared status
/// ([`nrese_store::Claim`]) with what decided it ([`nrese_store::DlDetail`]).
#[derive(Debug)]
pub struct Status {
    pub shared: nrese_store::Claim,
    pub paths: Vec<&'static str>,
    pub bounds: Option<Counts>,
    /// Of the refuted, those one model of the premise refuted by its labels.
    pub by_labels: u64,
    /// The first unresolved candidates, as `?x=<…>`.
    pub unresolved: Vec<String>,
}

/// The bounds' counts: the shared status's, with the candidates proved and refuted.
#[derive(Debug, Clone, Copy)]
pub struct Counts {
    pub lower: u64,
    pub upper: Option<u64>,
    pub proved: u64,
    pub refuted: u64,
    pub unresolved: u64,
}

impl Status {
    pub fn is_complete(&self) -> bool {
        self.shared.complete
    }

    /// The reasons' texts.
    pub fn reasons(&self) -> Vec<String> {
        self.shared.reasons.iter().map(|r| r.text.clone()).collect()
    }
}

/// Runs `prepared`, writing the answers to `out`; its status (with what decided it under
/// `owl2-dl`), `None` where no reasoning path can leave answers out.
pub fn run_dl(
    store: &StoreService,
    prepared: &nrese_store::PreparedQuery,
    out: &mut Vec<u8>,
) -> Result<Option<Status>, nrese_store::StoreError> {
    let reported = store.run_query_dl(prepared, &nrese_store::CancellationToken::new(), out)?;
    Ok(reported.map(|(shared, detail)| Status {
        bounds: shared.bounds.map(|b| Counts {
            lower: b.lower,
            upper: Some(b.upper),
            proved: detail.proved,
            refuted: detail.refuted,
            unresolved: b.unresolved,
        }),
        paths: detail.paths,
        by_labels: detail.refuted_by_labels,
        unresolved: detail.unresolved,
        shared,
    }))
}
