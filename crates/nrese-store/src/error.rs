use std::path::PathBuf;

use nrese_engine::EngineError;
use nrese_rdf_io::RdfParseError;
use nrese_sparql::{QueryEvaluationError, UpdateError};
use nrese_sparql_syntax::SparqlSyntaxError;
use thiserror::Error;

use crate::shacl::SHAPES_DIAGNOSTIC_BYTES;

pub type StoreResult<T> = Result<T, StoreError>;

/// Exact answers that can't be proven complete ([`StoreError::Incomplete`]): their status,
/// and the first candidates neither proved nor refuted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompleteAnswer {
    pub status: crate::Claim,
    /// Unresolved candidates as `?x=<…> ?y=<…>` (`ASK` for a boolean query), at most
    /// [`crate::dl::UNRESOLVED_SHOWN`]; the status's bounds count them all.
    pub unresolved: Vec<String>,
}

impl std::fmt::Display for IncompleteAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reasons: Vec<&str> = self
            .status
            .reasons
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        f.write_str(&reasons.join("; "))
    }
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("invalid store configuration: {0}")]
    Configuration(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The format the request asks for can't hold the answer (RDF/XML a predicate that is no
    /// XML name, XML a control character, JSON-LD a triple term): the writer's sentence.
    #[error("{0}")]
    Unwritable(#[source] std::io::Error),
    /// An engine error other than a refusal for memory, which is the request's memory error
    /// (`From<EngineError>`).
    #[error("storage engine error: {0}")]
    Engine(#[source] EngineError),
    /// A write would store a triple term nested deeper than the store's limit
    /// (`rdf.max_triple_term_depth`): the request's error, nothing of it applied.
    #[error(transparent)]
    TermTooDeep(#[from] nrese_rdf::TermTooDeep),
    #[error("SPARQL syntax error: {0}")]
    SparqlSyntax(#[from] SparqlSyntaxError),
    #[error("SPARQL evaluation error: {0}")]
    SparqlEvaluation(#[from] QueryEvaluationError),
    #[error("SPARQL update error: {0}")]
    SparqlUpdate(#[from] UpdateError),
    #[error("invalid graph IRI: {0}")]
    InvalidGraphIri(String),
    /// A namespace binding that is refused: what is wrong with its prefix or namespace.
    #[error("{0}")]
    InvalidNamespace(String),
    #[error("RDF parse error: {0}")]
    RdfParse(#[from] RdfParseError),
    /// The shapes graph is ill-formed; one message per problem.
    #[error("{}", shacl_shapes_message(.0))]
    ShaclShapes(Vec<String>),
    #[error("RDF parse error in {}: {source}; nothing was loaded", path.display())]
    FileParse {
        path: PathBuf,
        source: RdfParseError,
    },
    #[error("configured ontology file does not exist: {}", path.display())]
    OntologyFileNotFound { path: PathBuf },
    /// A materialisation was stopped; the previous inferred stack stands.
    #[error("materialisation cancelled")]
    MaterialisationCancelled,
    /// A write installed `revision`, and a later step of it failed: the store holds the change.
    /// Told from the route's install record, whatever the kind of `cause`.
    #[error("{}", installed_message(*.revision, .cause))]
    Installed {
        revision: u64,
        cause: Box<StoreError>,
    },
    /// A long operation stopped because the process reached its memory limit
    /// ([`crate::StoreConfig::process_memory_bytes`]); nothing of it was applied. What went
    /// before it may be ([`Self::Installed`]), so its text names the cause alone.
    #[error("stopped at the process's memory limit ({} MiB)", .limit / (1 << 20))]
    ProcessMemoryLimit { limit: u64 },
    /// A long operation stopped because the process's memory couldn't be read, so its
    /// memory limit couldn't be enforced (`nrese_exec::memory::Unread`); nothing of it was
    /// applied. Its text as [`Self::ProcessMemoryLimit`]'s.
    #[error(
        "stopped: the process's memory couldn't be read to hold it to its limit ({} MiB)",
        .limit / (1 << 20)
    )]
    MemoryUnreadable { limit: u64 },
    /// A bulk load was stopped ([`crate::LoadProgress::cancel`]); nothing of it was
    /// committed.
    #[error("the load was cancelled; nothing of it was committed")]
    LoadCancelled,
    #[error(
        "the enforcing SHACL gate cannot check a bulk load. Load with gates.undecided = mark (NRESE_GATES_UNDECIDED=mark) to publish it as not validated."
    )]
    ShaclImportRefused,
    /// A mutation ticket given to a second write.
    #[error("the mutation ticket was used by an earlier write: make one for each")]
    TicketUsed,
    /// A file beside the data may not last as written: a discard's record cut off that couldn't
    /// be taken back, or a file in place whose directory's sync failed.
    #[error("whether it was recorded is unknown until the store is opened again: {0}")]
    Unsettled(#[source] std::io::Error),
    /// The quarantine record could not be kept and the load published no changes; for a load
    /// that did, the cause in [`Self::Installed`].
    #[error("{}", .0.unpublished_message("send", None))]
    LoadQuarantineNotRecorded(#[source] crate::quarantine::QuarantineCommitError),
    /// A classification or realisation request gave up waiting for the computation under
    /// way for its revision, which runs on and is kept.
    #[error("the classification request was cancelled while it waited")]
    ClassificationCancelled,
    /// A quarantined statement that isn't there, isn't open or can't be admitted as asked
    /// ([`crate::quarantine`]).
    #[error("{0}")]
    Quarantine(String),
    /// Under `owl2-dl`, the rules' violations aren't decided ([`crate::WhyUndecided`]): no
    /// answer that rests on the data's consistency.
    #[error("{0}")]
    Undecided(String),
    /// A read replica's log or image from a primary whose served version is stored over
    /// representatives: the replica would read those rows as the only identities, with no
    /// reading ([`crate::StoreService::replication_log`]).
    #[error("a primary under `reasoner.equality = \"compact\"` serves no replica in this release")]
    CompactPrimary,
    /// A primary's log given to a store that isn't a read replica
    /// ([`crate::StoreConfig::replica`]): refused before anything of the store changes
    /// ([`crate::StoreService::apply_replication_log`]).
    #[error("a primary's log is applied only on a read replica; nothing was applied")]
    NotAReplica,
    /// A scratch store asked for on disk ([`crate::SystemStore::new`]): it is in memory, and
    /// the server's own state is opened only beside its repository.
    #[error("a scratch store is in memory only; nothing was opened")]
    ScratchOnDisk,
    /// The store directory `dir` holds a store of another role, `role`, than it was asked for:
    /// it opens as nothing else, and nothing but its lock file was written.
    #[error("{} holds {role} and opens as nothing else, and nothing in it was changed; {}", dir.display(), crate::store_role::remedy(asked))]
    OtherRole {
        dir: PathBuf,
        role: crate::StoreRole,
        asked: crate::StoreRole,
    },
    /// The directory asked for as a repository may be the server's own store: nothing but its
    /// lock file was written.
    #[error("{} was not opened as a repository, and nothing in it was changed: it holds only the server's own records, or their remains; {}", .0.display(), crate::store_role::remedy(&crate::StoreRole::Repository))]
    UnknownRole(PathBuf),
    /// Under `owl2-dl` with exact answers asked for (`dl.answers = exact`), or for an OWL 2
    /// DL explanation that wasn't decided, or for a statement the rules' search found no
    /// derivation of within its limit: the store can't prove the answers complete, for the
    /// reasons given.
    #[error("the answers can't be proven complete: {0}")]
    Incomplete(Box<IncompleteAnswer>),
    /// Graph-level access control refused the request; nothing of it is applied.
    #[error(transparent)]
    Forbidden(#[from] Refusal),
    /// Statement explanation requires a grant to read every graph.
    #[error("an explanation reads every graph, and the requester may read only some")]
    ExplanationNeedsEveryGraph,
    /// A query's memory refusal as a reader of some graphs is told it
    /// (`Self::without_amounts`): the limit, not the bytes held and asked for. Its view's
    /// refusal, no limit either (`None`, `shared`: `crate::scopes::Layer::committed`).
    #[error(
        "{}{} (what the query held and asked for is not reported to a reader of some graphs)",
        memory_refusal(.shared),
        limit_told(.limit)
    )]
    MemoryLimitWithoutAmounts { limit: Option<usize>, shared: bool },
    /// A reader of some graphs who sees inferences, refused while nothing vouches that the
    /// inferred statements are the closure of the rules in place: until the store is
    /// rematerialised, which a read replica isn't (`replica`).
    #[error("{}", not_rematerialised(.replica))]
    NotRematerialised { replica: bool },
}

/// Why graph-level access control refused a request.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Refusal {
    /// The request would change `graph`, which its requester may not write.
    #[error(
        "the request would change {}, which the requester may not write",
        nrese_sparql::graph_label(.0)
    )]
    Write(nrese_rdf::GraphName),
    /// The operation reads every graph, and the requester may read only some.
    #[error("{0} reads every graph, and the requester may read only some")]
    ReadAll(String),
    /// The operation changes every graph, and the requester may change only some.
    #[error("{0} changes every graph, and the requester may change only some")]
    WriteAll(String),
}

impl From<nrese_exec::BudgetExceeded> for StoreError {
    fn from(exceeded: nrese_exec::BudgetExceeded) -> Self {
        QueryEvaluationError::MemoryLimit(exceeded).into()
    }
}

/// The engine refusing for memory is the request's memory error, as a query's or an update's
/// is, so every transport answers it alike ([`StoreError::is_memory_limit`]): the pending
/// changes' growth past the request's envelope (D16-039), and a private transaction's own
/// terms past its budget (dictionary lifecycle V1). A term nested past the limit is the
/// request's refusal too. Any other engine error is the store's.
impl From<EngineError> for StoreError {
    fn from(error: EngineError) -> Self {
        match error {
            EngineError::MemoryLimit(exceeded) => exceeded.into(),
            EngineError::TermTooDeep(refused) => Self::TermTooDeep(refused),
            error => Self::Engine(error),
        }
    }
}

/// A search's refusal, as a query's ([`QueryEvaluationError`]'s `From`).
impl From<nrese_engine::SearchRefused> for StoreError {
    fn from(refused: nrese_engine::SearchRefused) -> Self {
        QueryEvaluationError::from(refused).into()
    }
}

/// Whether `error` is of the kinds a document's writer refuses with (`nrese-rdf-io`,
/// `nrese-sparql-results`).
fn refuses(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidData, InvalidInput};
    matches!(error.kind(), InvalidInput | InvalidData)
}

/// Where a document is written: an error of its own never has a kind the document's writer
/// refuses with, so [`StoreError::of_writer`] tells the two apart.
pub(crate) struct Output<W>(pub(crate) W);

fn of_output(error: std::io::Error) -> std::io::Error {
    match refuses(&error) {
        true => std::io::Error::other(error),
        false => error,
    }
}

impl<W: std::io::Write> std::io::Write for Output<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes).map_err(of_output)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush().map_err(of_output)
    }
}

impl StoreError {
    /// `cause`, met by a write that had installed `revision`; one install is told once.
    pub(crate) fn installed(revision: u64, cause: Self) -> Self {
        match cause {
            Self::Installed { revision: told, .. } if told == revision => cause,
            cause => Self::Installed {
                revision,
                cause: Box::new(cause),
            },
        }
    }

    /// Whether what met this may be stored unserved: only opening the store again tells.
    pub fn is_unsettled(&self) -> bool {
        matches!(
            self,
            Self::Engine(EngineError::CommitUnsettled { .. }) | Self::Unsettled(_)
        )
    }

    /// The revision of an installed load whose quarantine record couldn't be kept, and why.
    pub fn unkept_quarantine(&self) -> Option<(u64, &crate::quarantine::QuarantineCommitError)> {
        match self {
            Self::Installed { revision, cause } => match &**cause {
                Self::LoadQuarantineNotRecorded(reason) => Some((*revision, reason)),
                _ => None,
            },
            _ => None,
        }
    }

    /// This error with a memory refusal's bytes held and asked for left out (for a reader
    /// of some graphs: a scan of graphs it may not read can size them); any other as it is.
    /// A refusal is told `told`, the request's limit from configuration and whether it is
    /// shared ([`nrese_exec::Budget::configured_limit`]), whichever level refused it and
    /// whatever else was held: which level binds, and what its balance was, depend on
    /// memory held for what the reader may not see.
    pub(crate) fn without_amounts(self, told: (Option<usize>, bool)) -> Self {
        let refused = match self.evaluation() {
            // Its cause, without the amounts.
            Some(QueryEvaluationError::MemoryLimit(exceeded)) if exceeded.unread => {
                return QueryEvaluationError::MemoryLimit(nrese_exec::BudgetExceeded {
                    limit: 0,
                    requested: 0,
                    used: 0,
                    ..*exceeded
                })
                .into();
            }
            Some(QueryEvaluationError::MemoryLimit(_)) => Some(told),
            // A view's refusal, which an update's `WHERE` carries as its dataset's failure
            // (`crate::scopes::as_evaluation`): told as it is.
            Some(QueryEvaluationError::Dataset(error)) => match error.downcast_ref::<Self>() {
                Some(&Self::MemoryLimitWithoutAmounts { limit, shared }) => Some((limit, shared)),
                _ => None,
            },
            _ => None,
        };
        match refused {
            Some((limit, shared)) => Self::MemoryLimitWithoutAmounts { limit, shared },
            None => self,
        }
    }

    /// This error, or the refusal before rematerialisation ([`Self::NotRematerialised`]) an
    /// update's `WHERE` met, which its evaluation carries as its dataset's failure: a read of
    /// a session's pending operations is refused as any other read.
    pub(crate) fn refusal_within(self) -> Self {
        let replica = match self.evaluation() {
            Some(QueryEvaluationError::Dataset(error)) => match error.downcast_ref::<Self>() {
                Some(&Self::NotRematerialised { replica }) => Some(replica),
                _ => None,
            },
            _ => None,
        };
        replica.map_or(self, |replica| Self::NotRematerialised { replica })
    }

    /// The process's memory stop ([`Self::ProcessMemoryLimit`], [`Self::MemoryUnreadable`])
    /// this error is, or the one an update's `WHERE` met, which its evaluation carries as
    /// its dataset's failure (`crate::scopes::as_evaluation`); `None` for any other error.
    pub fn process_memory_stop(&self) -> Option<&Self> {
        let stop = match self.evaluation() {
            Some(QueryEvaluationError::Dataset(error)) => error.downcast_ref::<Self>()?,
            _ => self,
        };
        matches!(
            stop,
            Self::ProcessMemoryLimit { .. } | Self::MemoryUnreadable { .. }
        )
        .then_some(stop)
    }

    /// The evaluation error, of a query or of an update's pattern: both are classified
    /// alike.
    pub fn evaluation(&self) -> Option<&QueryEvaluationError> {
        match self {
            Self::SparqlEvaluation(error)
            | Self::SparqlUpdate(nrese_sparql::UpdateError::Evaluation(error)) => Some(error),
            _ => None,
        }
    }

    /// A read replica's refusal of a local change of its content
    /// ([`EngineError::ReplicaWrite`]): neither the request's fault nor the store's, but the
    /// server's role; transports answer it as a conflict.
    pub fn is_replica_write(&self) -> bool {
        matches!(self, Self::Engine(EngineError::ReplicaWrite))
    }

    /// The request would store or build a triple term nested deeper than the limit: refused
    /// by the store, by a query or update, or by the reader of its input. A request error.
    pub fn is_term_too_deep(&self) -> bool {
        match self {
            Self::TermTooDeep(_) => true,
            Self::RdfParse(RdfParseError::Syntax(syntax))
            | Self::FileParse {
                source: RdfParseError::Syntax(syntax),
                ..
            } => syntax.term_too_deep().is_some(),
            _ => matches!(
                self.evaluation(),
                Some(QueryEvaluationError::TermTooDeep(_))
            ),
        }
    }

    /// A write's document has a language string without its language tag, which a load of an
    /// earlier version's file reads as the plain string ([`crate::Repaired`]).
    pub fn is_untagged_language_string(&self) -> bool {
        matches!(self, Self::RdfParse(RdfParseError::Syntax(syntax)) if syntax.is_untagged_language_string())
    }

    /// The query needed more memory than its limit
    /// ([`SparqlQueryRequest::memory_limit`](crate::SparqlQueryRequest::memory_limit)). Not
    /// a refusal because the process's limit couldn't be read
    /// ([`nrese_exec::BudgetExceeded::unread`]): that is the server's, not the request's.
    pub fn is_memory_limit(&self) -> bool {
        matches!(self, Self::MemoryLimitWithoutAmounts { .. })
            || matches!(
                self.evaluation(),
                Some(QueryEvaluationError::MemoryLimit(exceeded)) if !exceeded.unread
            )
    }

    /// The query needed memory that other running queries hold: the server's budget for
    /// all queries ([`StoreConfig::total_query_memory_bytes`](crate::StoreConfig)) is
    /// used up. The same query may succeed later.
    pub fn is_server_memory_limit(&self) -> bool {
        matches!(self, Self::MemoryLimitWithoutAmounts { shared: true, .. })
            || matches!(
                self.evaluation(),
                Some(QueryEvaluationError::MemoryLimit(exceeded))
                    if exceeded.shared && !exceeded.unread
            )
    }

    /// The budget's refusal this error is, with its amounts and its cause as the budget
    /// judged it ([`nrese_exec::BudgetExceeded::for_held`]); `None` for any other error, and
    /// for a refusal told without its amounts ([`Self::MemoryLimitWithoutAmounts`]).
    pub fn memory_refusal(&self) -> Option<&nrese_exec::BudgetExceeded> {
        match self.evaluation() {
            Some(QueryEvaluationError::MemoryLimit(exceeded)) => Some(exceeded),
            _ => None,
        }
    }

    /// The error of a document's writer over an [`Output`]: the writer's refusal, or the
    /// output's own.
    pub(crate) fn of_writer(error: std::io::Error) -> Self {
        match refuses(&error) {
            true => Self::Unwritable(error),
            false => Self::Io(error),
        }
    }

    /// True if the request is at fault (syntax, invalid IRIs or payloads, unsupported query
    /// features) rather than the store. Transports map these to client errors. A cancelled
    /// evaluation is neither: the transport decides what cancelled it.
    pub fn is_request_error(&self) -> bool {
        if let Some(error) = self.evaluation() {
            return !matches!(
                error,
                QueryEvaluationError::Dataset(_)
                    | QueryEvaluationError::MemoryLimit(_)
                    | QueryEvaluationError::Unexpected(_)
                    | QueryEvaluationError::ScopedInferenceUnavailable(_)
                    | QueryEvaluationError::Service(_)
                    | QueryEvaluationError::ServiceTimedOut(_)
                    | QueryEvaluationError::Cancelled
            );
        }
        match self {
            Self::SparqlUpdate(nrese_sparql::UpdateError::Cancelled) => false,
            Self::SparqlSyntax(_)
            | Self::Unwritable(_)
            | Self::SparqlUpdate(_)
            | Self::InvalidGraphIri(_)
            | Self::InvalidNamespace(_)
            | Self::TermTooDeep(_)
            | Self::RdfParse(RdfParseError::Syntax(_))
            | Self::ShaclShapes(_)
            | Self::ShaclImportRefused
            | Self::TicketUsed
            | Self::Forbidden(_)
            | Self::ExplanationNeedsEveryGraph
            | Self::Quarantine(_)
            | Self::FileParse { source: RdfParseError::Syntax(_), .. } => true,
            Self::SparqlEvaluation(_) => unreachable!("classified above"),
            Self::Configuration(_)
            | Self::RdfParse(RdfParseError::Io(_))
            | Self::FileParse { source: RdfParseError::Io(_), .. }
            | Self::Io(_)
            | Self::Engine(_)
            | Self::OntologyFileNotFound { .. }
            | Self::MaterialisationCancelled
            | Self::Installed { .. }
            | Self::Unsettled(_)
            | Self::ProcessMemoryLimit { .. }
            | Self::MemoryUnreadable { .. }
            | Self::MemoryLimitWithoutAmounts { .. }
            | Self::LoadCancelled
            | Self::LoadQuarantineNotRecorded(_)
            | Self::Undecided(_)
            | Self::ClassificationCancelled
            | Self::NotRematerialised { .. }
            | Self::CompactPrimary
            | Self::NotAReplica
            | Self::ScratchOnDisk
            | Self::OtherRole { .. }
            | Self::UnknownRole(_)
            // Answered by the transport as what it is (the query is fine; its answers
            // can't be proven complete).
            | Self::Incomplete(_) => false,
        }
    }
}

/// What an error after an install says: the revision, then what failed.
fn installed_message(revision: u64, cause: &StoreError) -> String {
    match cause {
        StoreError::LoadQuarantineNotRecorded(reason) => {
            reason.published_message(revision, "", "send")
        }
        cause => format!("published at revision {revision}, then failed: {cause}"),
    }
}

/// What a memory refusal says first: whose memory ran out ([`nrese_exec::BudgetExceeded`]'s
/// words).
fn memory_refusal(shared: &bool) -> &'static str {
    match shared {
        true => "the server's query memory is in use",
        false => "query memory budget exceeded",
    }
}

/// A memory refusal's limit as a reader of some graphs is told it, after its class; none
/// where the class alone is told.
fn limit_told(limit: &Option<usize>) -> String {
    limit.map_or_else(String::new, |limit| {
        format!(": limit {}", nrese_exec::limit_text(limit))
    })
}

pub(crate) fn shacl_shapes_message(problems: &[String]) -> impl std::fmt::Display + '_ {
    std::fmt::from_fn(move |f| write!(f, "ill-formed SHACL shapes: {}", problems.join("; ")))
}

/// [`shacl_shapes_message`] for the log: the first ten problems, each [`on_a_log_line`], and
/// how many more there are. Every write the shapes refuse logs it.
pub(crate) fn shacl_shapes_logged(problems: &[String]) -> impl std::fmt::Display + '_ {
    const NAMED: usize = 10;
    let (named, more) = problems.split_at(problems.len().min(NAMED));
    let named: Vec<String> = (named.iter())
        .map(|problem| on_a_log_line(problem, SHAPES_DIAGNOSTIC_BYTES))
        .collect();
    std::fmt::from_fn(move |f| {
        write!(f, "{}", shacl_shapes_message(&named))?;
        match more.len() {
            0 => Ok(()),
            more => write!(f, "; and {more} more"),
        }
    })
}

/// `problem` as part of a log line: it holds what a user wrote (a shape, a literal), so its
/// control characters (a line break) are escaped, and past `longest` bytes it is cut at a
/// character's end and marked with `…`.
pub(crate) fn on_a_log_line(problem: &str, longest: usize) -> String {
    let shown = &problem[..problem.floor_char_boundary(longest)];
    let mut line = String::with_capacity(shown.len());
    for c in shown.chars() {
        match c.is_control() {
            true => line.extend(c.escape_default()),
            false => line.push(c),
        }
    }
    if shown.len() < problem.len() {
        line.push('…');
    }
    line
}

/// What a refusal before rematerialisation says, on a primary and on a read replica.
fn not_rematerialised(replica: &bool) -> &'static str {
    match replica {
        false => "the inferred statements aren't the rules' closure: rematerialise first",
        true => {
            "the inferred statements aren't known to be the rules' closure, and this store \
             is a read replica: it doesn't serve this read"
        }
    }
}

#[cfg(test)]
mod tests {
    use nrese_sparql::UpdateError;

    use super::*;

    /// Spec: the error of a write that is in never says that nothing was applied, whichever
    /// memory stop a later step met.
    #[test]
    fn an_installed_writes_error_does_not_say_that_nothing_was_applied() {
        for stop in [
            StoreError::ProcessMemoryLimit { limit: 1 << 30 },
            StoreError::MemoryUnreadable { limit: 1 << 30 },
        ] {
            let cause = stop.to_string();
            let told = StoreError::installed(3, stop).to_string();
            assert!(told.contains("published at revision 3"), "{told}");
            assert!(told.contains(&cause), "{told}");
            assert!(!told.contains("nothing was applied"), "{told}");
        }
    }

    // Spec R2: a parser's I/O failure is a server error, including for a staged upload.
    #[test]
    fn parser_io_is_not_a_request_error() {
        let io = || RdfParseError::Io(std::io::Error::other("simulated failure reading RDF"));
        let errors = [
            StoreError::FileParse {
                path: PathBuf::from("upload.jsonld"),
                source: io(),
            },
            StoreError::RdfParse(io()),
        ];
        for error in errors {
            assert!(
                !error.is_request_error(),
                "parser I/O was misclassified: {error}"
            );
        }
    }

    #[test]
    fn an_update_s_evaluation_error_is_classified_as_a_query_s() {
        let errors: [fn() -> QueryEvaluationError; 3] = [
            || QueryEvaluationError::Unexpected("probe".into()),
            || QueryEvaluationError::Cancelled,
            || QueryEvaluationError::Unsupported("probe".into()),
        ];
        for error in errors {
            let query = StoreError::SparqlEvaluation(error());
            let update = StoreError::SparqlUpdate(UpdateError::Evaluation(error()));
            assert_eq!(
                query.is_request_error(),
                update.is_request_error(),
                "{query}"
            );
            assert_eq!(query.is_memory_limit(), update.is_memory_limit());
        }
        assert!(!StoreError::SparqlUpdate(UpdateError::Cancelled).is_request_error());
    }
}

#[cfg(test)]
mod unread_tests {
    use super::*;

    /// D2, A-902: a refusal because the process's limit couldn't be read is the server's,
    /// neither the request's memory limit nor contention for the queries' budget; a reader
    /// of some graphs is told that cause, without amounts.
    #[test]
    fn an_unread_limit_is_no_memory_limit_and_keeps_its_cause_unsized() {
        let unread = StoreError::from(nrese_exec::BudgetExceeded {
            limit: 0,
            requested: 4096,
            used: 1 << 20,
            shared: true,
            unread: true,
            for_held: false,
            rows: None,
        });
        assert!(!unread.is_memory_limit());
        assert!(!unread.is_server_memory_limit());
        assert!(!unread.is_request_error());
        let told = unread.without_amounts((Some(1 << 20), true));
        assert!(
            matches!(
                told.evaluation(),
                Some(QueryEvaluationError::MemoryLimit(exceeded))
                    if exceeded.unread && exceeded.requested == 0 && exceeded.used == 0
            ),
            "{told:?}"
        );
        assert!(told.to_string().contains("couldn't be read"), "{told}");
    }
}
