//! What a query gives back, and what it runs under: results (solutions, a boolean, or
//! triples), their errors, cancellation, and the dataset a request names.
//!
//! These are the evaluator's own types (docs/design/rdf-bundle.md); their
//! methods follow the shape the store and the server use.

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_rdf::{GraphName, NamedOrBlankNode, Term, Triple, Variable};
use nrese_sparql_syntax::algebra::QueryDataset;

/// Why a query failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QueryEvaluationError {
    /// The request's [`CancellationToken`] fired: a deadline or a client gone.
    #[error("the query was cancelled")]
    Cancelled,
    /// The data couldn't be read.
    #[error(transparent)]
    Dataset(Box<dyn Error + Send + Sync>),
    /// The query needed more memory than its budget, or than the server's budget for all
    /// queries had left ([`BudgetExceeded::shared`](nrese_exec::BudgetExceeded)).
    #[error(transparent)]
    MemoryLimit(#[from] nrese_exec::BudgetExceeded),
    /// A `SERVICE` call failed at its endpoint: not reached, or no answer that can be used.
    #[error("SERVICE call failed: {0}")]
    Service(Box<dyn Error + Send + Sync>),
    /// The endpoint of a `SERVICE` call didn't answer in the time a call may take.
    #[error("SERVICE call failed: {0}")]
    ServiceTimedOut(Box<dyn Error + Send + Sync>),
    /// A `SERVICE` call this query can't or may not make, or with more rows than it may take.
    #[error("SERVICE call failed: {0}")]
    ServiceRefused(Box<dyn Error + Send + Sync>),
    /// The query uses something the evaluator doesn't implement.
    #[error("not supported: {0}")]
    Unsupported(String),
    #[error("dataset-scoped inference is unavailable for {0}")]
    ScopedInferenceUnavailable(&'static str),
    /// A part of the query has a value it can't take (an extension's option, a malformed
    /// literal it needs).
    #[error("{0}")]
    Argument(String),
    /// A count the query asks for is more than this engine can report exactly: at least
    /// `at_least`, past what its 64-bit counts hold (equality expansion of very large
    /// `owl:sameAs` classes). A limit of the engine, not an error in the query.
    #[error(
        "the count is more than this engine can count exactly (at least {at_least}): a limit of this engine, not an error in the query"
    )]
    CountBeyondRange { at_least: u64 },
    /// A table the query needs has more rows or groups than this engine's row numbers or
    /// group ids name (joins and grouping keep them as `u32`). A limit of the engine, not
    /// an error in the query.
    #[error("{0}: a limit of this engine, not an error in the query")]
    TooLarge(#[from] nrese_exec::RepresentationLimit),
    #[error("{0}")]
    Unexpected(String),
    /// A triple term nested deeper than the limit: one a query or an update would build
    /// (`TRIPLE()`, a template's triple term), or a write would store (`INSERT DATA`, the
    /// store's own check of a new term). The request is refused whole: no answer, nothing
    /// of an update applied.
    #[error(transparent)]
    TermTooDeep(#[from] nrese_rdf::TermTooDeep),
    /// A regular expression the request needs is past a limit. The request is refused whole: no
    /// answer, nothing of an update applied.
    #[error("the pattern of a REGEX or REPLACE {0}")]
    Pattern(crate::value::PatternLimit),
}

impl QueryEvaluationError {
    /// Whether a `SERVICE` call failed, by whosever fault: what `SERVICE SILENT` ignores.
    pub fn is_service_failure(&self) -> bool {
        use QueryEvaluationError::{Service, ServiceRefused, ServiceTimedOut};
        matches!(self, Service(_) | ServiceTimedOut(_) | ServiceRefused(_))
    }
}

impl From<nrese_engine::SearchRefused> for QueryEvaluationError {
    /// A search's refusal: its memory as any other memory refusal; a private snapshot's as
    /// an error of its own, never an empty answer and never the client's.
    fn from(refused: nrese_engine::SearchRefused) -> Self {
        match refused {
            nrese_engine::SearchRefused::Memory(exceeded) => Self::MemoryLimit(exceeded),
            nrese_engine::SearchRefused::Private => Self::Unexpected(refused.to_string()),
        }
    }
}

/// What a request would build past a limit of this engine.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Refused {
    /// A triple term past the ceiling.
    TermTooDeep(nrese_rdf::TermTooDeep),
    /// A pattern past one of its limits.
    Pattern(crate::value::PatternLimit),
    /// The memory a pattern needs.
    Memory(nrese_exec::BudgetExceeded),
    /// Nothing: the request was stopped before a pattern it needs, so values are missing.
    Stopped,
}

impl From<nrese_rdf::TermTooDeep> for Refused {
    fn from(refused: nrese_rdf::TermTooDeep) -> Self {
        Self::TermTooDeep(refused)
    }
}

impl From<Refused> for QueryEvaluationError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::TermTooDeep(refused) => Self::TermTooDeep(refused),
            Refused::Pattern(limit) => Self::Pattern(limit),
            Refused::Memory(refused) => Self::MemoryLimit(refused),
            Refused::Stopped => Self::Cancelled,
        }
    }
}

/// A flag a running query checks; cancelling it stops the query at its next check.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl From<Arc<AtomicBool>> for CancellationToken {
    fn from(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// [`QueryEvaluationError::Cancelled`] once cancelled.
    pub fn check(&self) -> Result<(), QueryEvaluationError> {
        if self.is_cancelled() {
            Err(QueryEvaluationError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// The flag itself, for loops that check it without knowing the token.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

/// The dataset a request names (the protocol's `default-graph-uri` and `named-graph-uri`,
/// or a query's `FROM` and `FROM NAMED`): `None` leaves that part as the store has it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryDatasetSpecification {
    pub(crate) scoped_inference: bool,
    default: Option<Vec<GraphName>>,
    named: Option<Vec<NamedOrBlankNode>>,
    /// With `default` unset: the default graph as the merge of every graph but these
    /// ([`Self::set_default_graph_excluding`]); `Some` of no graphs is the merge of every
    /// graph, asked for, unlike `None`, which leaves the default graph as the store has it.
    excluded: Option<Vec<GraphName>>,
}

impl QueryDatasetSpecification {
    /// Add the snapshot's scoped inferred layer to the default graph's asserted merge.
    pub fn include_scoped_inference(&mut self) {
        self.scoped_inference = true;
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// The graphs whose merge is the default graph.
    pub fn set_default_graph(&mut self, graphs: Vec<GraphName>) {
        self.default = Some(graphs);
        self.excluded = None;
    }

    /// The default graph as the merge of every graph but `graphs` (SHACL's data graph: every
    /// graph except those holding shapes). No protocol request says this; the named graphs
    /// stay as they are.
    pub fn set_default_graph_excluding(&mut self, graphs: Vec<GraphName>) {
        self.default = None;
        self.excluded = Some(graphs);
    }

    /// The graphs a default graph merged from every graph leaves out, if it is one
    /// ([`Self::set_default_graph_excluding`]; none left out: every graph).
    pub fn excluded_default_graphs(&self) -> Option<&[GraphName]> {
        self.excluded.as_deref()
    }

    /// The named graphs `GRAPH` may read.
    pub fn set_available_named_graphs(&mut self, graphs: Vec<NamedOrBlankNode>) {
        self.named = Some(graphs);
    }

    pub fn default_graph_graphs(&self) -> Option<&[GraphName]> {
        self.default.as_deref()
    }

    pub fn available_named_graphs(&self) -> Option<&[NamedOrBlankNode]> {
        self.named.as_deref()
    }

    /// Whether it leaves the store's dataset as it is.
    pub fn is_default_dataset(&self) -> bool {
        self.default.is_none() && self.named.is_none() && self.excluded.is_none()
    }
}

impl From<QueryDataset> for QueryDatasetSpecification {
    fn from(dataset: QueryDataset) -> Self {
        Self {
            scoped_inference: false,
            default: Some(dataset.default.into_iter().map(Into::into).collect()),
            named: dataset
                .named
                .map(|named| named.into_iter().map(Into::into).collect()),
            excluded: None,
        }
    }
}

/// One solution: a value, or none, for each of the result's variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuerySolution {
    variables: Arc<[Variable]>,
    values: Vec<Option<Term>>,
}

/// What names a variable of a solution: its position, its name, or the variable.
pub trait VariableIndex {
    fn position(&self, variables: &[Variable]) -> Option<usize>;
}

impl VariableIndex for usize {
    fn position(&self, variables: &[Variable]) -> Option<usize> {
        (*self < variables.len()).then_some(*self)
    }
}

impl VariableIndex for &str {
    fn position(&self, variables: &[Variable]) -> Option<usize> {
        variables.iter().position(|v| v.as_str() == *self)
    }
}

impl VariableIndex for &Variable {
    fn position(&self, variables: &[Variable]) -> Option<usize> {
        variables.iter().position(|v| v == *self)
    }
}

impl VariableIndex for Variable {
    fn position(&self, variables: &[Variable]) -> Option<usize> {
        (&self).position(variables)
    }
}

impl QuerySolution {
    pub fn new(variables: Arc<[Variable]>, values: Vec<Option<Term>>) -> Self {
        debug_assert_eq!(variables.len(), values.len());
        Self { variables, values }
    }

    /// The value of a variable, if the solution binds it.
    pub fn get(&self, index: impl VariableIndex) -> Option<&Term> {
        self.values.get(index.position(&self.variables)?)?.as_ref()
    }

    /// The bound variables with their values.
    pub fn iter(&self) -> impl Iterator<Item = (&Variable, &Term)> {
        self.variables
            .iter()
            .zip(&self.values)
            .filter_map(|(v, t)| Some((v, t.as_ref()?)))
    }

    pub fn variables(&self) -> &[Variable] {
        &self.variables
    }

    pub fn values(&self) -> &[Option<Term>] {
        &self.values
    }

    /// The values, taken out of the solution: one per variable, in the order of
    /// [`QuerySolution::variables`] (`None`: unbound).
    pub fn into_values(self) -> Vec<Option<Term>> {
        self.values
    }

    /// How many variables the solution binds.
    pub fn len(&self) -> usize {
        self.values.iter().filter(|v| v.is_some()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The value of a variable by position; panics if the solution doesn't bind it.
impl std::ops::Index<usize> for QuerySolution {
    type Output = Term;

    fn index(&self, index: usize) -> &Term {
        self.get(index).expect("the solution binds the variable")
    }
}

/// The value of a variable by name; panics if the solution doesn't bind it.
impl std::ops::Index<&str> for QuerySolution {
    type Output = Term;

    fn index(&self, name: &str) -> &Term {
        self.get(name).expect("the solution binds the variable")
    }
}

impl<'a> IntoIterator for &'a QuerySolution {
    type Item = (&'a Variable, &'a Term);
    type IntoIter = Box<dyn Iterator<Item = (&'a Variable, &'a Term)> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

type Rows<'a> = Box<dyn Iterator<Item = Result<Vec<Option<Term>>, QueryEvaluationError>> + 'a>;

/// The solutions of a SELECT, as they are computed.
pub struct QuerySolutionIter<'a> {
    variables: Arc<[Variable]>,
    rows: Rows<'a>,
}

impl<'a> QuerySolutionIter<'a> {
    /// Solutions from rows of values, one per variable.
    pub fn new(
        variables: Arc<[Variable]>,
        rows: impl Iterator<Item = Result<Vec<Option<Term>>, QueryEvaluationError>> + 'a,
    ) -> Self {
        Self {
            variables,
            rows: Box::new(rows),
        }
    }

    pub fn variables(&self) -> &[Variable] {
        &self.variables
    }
}

impl Iterator for QuerySolutionIter<'_> {
    type Item = Result<QuerySolution, QueryEvaluationError>;

    fn next(&mut self) -> Option<Self::Item> {
        let row = self.rows.next()?;
        Some(row.map(|values| QuerySolution::new(Arc::clone(&self.variables), values)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.rows.size_hint()
    }
}

impl fmt::Debug for QuerySolutionIter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuerySolutionIter")
            .field("variables", &self.variables)
            .finish_non_exhaustive()
    }
}

/// The triples of a CONSTRUCT or DESCRIBE, as they are computed.
pub struct QueryTripleIter<'a> {
    triples: Box<dyn Iterator<Item = Result<Triple, QueryEvaluationError>> + 'a>,
}

impl<'a> QueryTripleIter<'a> {
    pub fn new(triples: impl Iterator<Item = Result<Triple, QueryEvaluationError>> + 'a) -> Self {
        Self {
            triples: Box::new(triples),
        }
    }
}

impl Iterator for QueryTripleIter<'_> {
    type Item = Result<Triple, QueryEvaluationError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.triples.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.triples.size_hint()
    }
}

impl fmt::Debug for QueryTripleIter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueryTripleIter").finish_non_exhaustive()
    }
}

/// The results of a query: solutions (SELECT), a boolean (ASK), or triples (CONSTRUCT,
/// DESCRIBE).
#[derive(Debug)]
pub enum QueryResults<'a> {
    Solutions(QuerySolutionIter<'a>),
    Boolean(bool),
    Graph(QueryTripleIter<'a>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use nrese_rdf::NamedNode;

    #[test]
    fn solutions_answer_by_position_name_and_variable() {
        let variables: Arc<[Variable]> =
            vec![Variable::new_unchecked("a"), Variable::new_unchecked("b")].into();
        let a: Term = NamedNode::new_unchecked("http://e/a").into();
        let solution = QuerySolution::new(variables, vec![Some(a.clone()), None]);
        assert_eq!(solution.get(0), Some(&a));
        assert_eq!(solution.get("a"), Some(&a));
        assert_eq!(solution.get(Variable::new_unchecked("a")), Some(&a));
        assert_eq!(solution.get("b"), None);
        assert_eq!(solution.get("c"), None);
        assert_eq!(solution.iter().count(), 1);
        assert_eq!(solution.len(), 1);
    }

    /// A solution gives up its values in the order of its variables, unbound ones as `None`.
    #[test]
    fn a_solution_gives_up_its_values_in_variable_order() {
        let variables: Arc<[Variable]> =
            vec![Variable::new_unchecked("a"), Variable::new_unchecked("b")].into();
        let b: Term = NamedNode::new_unchecked("http://e/b").into();
        let solution = QuerySolution::new(variables, vec![None, Some(b.clone())]);
        assert_eq!(solution.variables()[1].as_str(), "b");
        assert_eq!(solution.into_values(), vec![None, Some(b)]);
    }

    #[test]
    fn a_cancelled_token_stays_cancelled_in_its_clones() {
        let token = CancellationToken::new();
        let clone = token.clone();
        assert!(!clone.is_cancelled());
        token.cancel();
        assert!(clone.is_cancelled());
    }
}
