use std::path::PathBuf;

pub use crate::layout::ReferenceKind;

#[derive(Debug, Clone)]
pub struct Cli {
    pub command: Command,
}

#[derive(Debug, Clone)]
pub enum Command {
    WriteScaling(WriteScalingConfig),
    Generate(GenerateConfig),
    QueryMix(QueryMixConfig),
}

/// `query-mix`: runs every `.rq` file of a directory against a SPARQL endpoint.
#[derive(Debug, Clone)]
pub struct QueryMixConfig {
    pub endpoint: String,
    pub queries: PathBuf,
    pub label: String,
    pub warmup: usize,
    pub runs: usize,
    /// `None`: each query's runs back to back, in file order. `Some(seed)`: rounds over
    /// every query, each round in a new order drawn from the seed.
    pub shuffle_seed: Option<u64>,
    pub timeout_s: u64,
    /// Concurrent clients for the throughput phase; 0 skips it.
    pub clients: usize,
    pub duration_s: u64,
    /// Queries whose sequential p50 exceeds this are left out of the throughput phase.
    pub interactive_ms: f64,
    /// SPARQL Update endpoint for the writer during the throughput phase; `None` = no writes.
    pub update_endpoint: Option<String>,
    pub write_interval_ms: u64,
    /// Target graph for the writer (systems whose data lives in a named graph).
    pub write_graph: Option<String>,
    pub report_json_path: Option<PathBuf>,
}

/// `generate`: writes the write-scaling entity dataset as an N-Triples file, the input for
/// bulk-load benchmarks (`nrese-server load`, and the competitors' loaders).
#[derive(Debug, Clone)]
pub struct GenerateConfig {
    pub triples: u64,
    pub out: PathBuf,
}

/// `write-scaling`: grow the dataset in steps and measure write/query latency per step.
#[derive(Debug, Clone)]
pub struct WriteScalingConfig {
    pub nrese: Option<ServiceConnectionConfig>,
    pub reference: Option<ReferenceConnection>,
    /// Strictly increasing dataset sizes in triples.
    pub steps: Vec<u64>,
    /// Triples per Graph Store upload while growing the dataset.
    pub chunk_triples: u64,
    /// Single-triple inserts measured per step.
    pub samples: usize,
    /// Run `DROP ALL` on each target before the first step.
    pub reset: bool,
    pub report_json_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct BasicAuthConfig {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone)]
pub struct ServiceConnectionConfig {
    pub base_url: String,
    pub basic_auth: Option<BasicAuthConfig>,
}

impl ServiceConnectionConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            basic_auth: None,
        }
    }
}

/// A reference engine connection: the engine kind decides the endpoint layout.
#[derive(Debug, Clone)]
pub struct ReferenceConnection {
    pub kind: ReferenceKind,
    pub connection: ServiceConnectionConfig,
}
