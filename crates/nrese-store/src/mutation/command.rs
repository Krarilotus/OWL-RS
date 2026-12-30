use std::sync::Arc;

use nrese_engine::Transaction;
use nrese_sparql::{BeforeWhere, CancellationToken, UpdateOptions, apply_update_with_writes};

use crate::backup::{DatasetRestoreReport, DatasetRestoreRequest, apply_restore};
use crate::error::StoreError;
use crate::graph_store::{GraphDeleteReport, GraphTarget, GraphWriteReport, GraphWriteRequest};
use crate::graph_store_executor::{apply_graph_delete, apply_graph_write};
use crate::statements::{StatementsRequest, apply_statements};
use crate::tell::TellRequest;
use crate::update::SparqlUpdateRequest;

#[cfg(test)]
#[path = "../update_compat_tests.rs"]
mod update_compat_tests;

/// Every write entry point of the product. All of them go through the same pipeline, so
/// validation gates and commit semantics cannot drift between entry points.
#[derive(Debug, Clone)]
pub enum MutationCommand {
    Update(SparqlUpdateRequest),
    Tell(TellRequest),
    GraphWrite(GraphWriteRequest),
    GraphDelete(GraphTarget),
    Restore(DatasetRestoreRequest),
    /// RDF4J's statement operations, in order ([`crate::statements`]).
    Statements(StatementsRequest),
    /// A write of any other front-end (a GQL or Cypher `CREATE`, `SET`, `DELETE`): its
    /// planner makes the delta, the pipeline gates and commits it as every other write's.
    Delta(Arc<dyn DeltaPlanner>),
}

/// The extension point for writes: what a front-end's write does to the dataset, planned
/// into the pipeline's transaction. The pipeline then gates it exactly as a SPARQL update
/// (the requester's write scope over every graph the transaction changes, reasoning,
/// consistency, SHACL, cancellation) and commits it; no front-end needs a command of its
/// own, and none can commit around the gates.
pub trait DeltaPlanner: Send + Sync + std::fmt::Debug {
    /// What the front-end calls the write, for logs and errors (`gql`, `cypher`, ...).
    fn name(&self) -> &str;

    /// Applies the write to `tx` for `requester`, without committing: the statements `tx`
    /// then inserts and deletes are the write's delta. What it reads, it reads within
    /// `requester.read` (a pattern of the write must not see a graph the requester may not
    /// read); `context` carries the evaluation's cancellation, memory budget and the
    /// store's settings ([`UpdateContext::update_options`] for a write lowered to SPARQL
    /// Update's algebra). An error rolls the whole write back.
    fn plan(
        &self,
        tx: &mut Transaction<'_>,
        requester: &crate::Requester,
        context: &UpdateContext<'_>,
    ) -> Result<(), StoreError>;
}

/// The entry point a mutation came from; transport layers use it to map errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationKind {
    Update,
    Tell,
    GraphWrite,
    GraphDelete,
    Restore,
    Statements,
    /// [`MutationCommand::Delta`].
    Delta,
}

#[derive(Debug, Clone)]
pub enum MutationCommitReport {
    /// A SPARQL update, TELL, statements or a front-end's write; `revision` is the dataset
    /// revision after the commit.
    Applied {
        revision: u64,
    },
    GraphWrite(GraphWriteReport),
    GraphDelete(GraphDeleteReport),
    Restore(DatasetRestoreReport),
}

impl MutationCommand {
    pub fn kind(&self) -> MutationKind {
        match self {
            Self::Update(_) => MutationKind::Update,
            Self::Tell(_) => MutationKind::Tell,
            Self::GraphWrite(_) => MutationKind::GraphWrite,
            Self::GraphDelete(_) => MutationKind::GraphDelete,
            Self::Restore(_) => MutationKind::Restore,
            Self::Statements(_) => MutationKind::Statements,
            Self::Delta(_) => MutationKind::Delta,
        }
    }

    /// Applies the command to `tx` for `requester` without committing it; reports carry
    /// revision 0 until [`MutationCommitReport::committed`]. The evaluation token lets the
    /// caller stop a long-running `WHERE` clause.
    ///
    /// Graph-level access control: the commands check what they would change as they go
    /// (for the clearest error); then every graph `tx` changes is checked against the
    /// requester's write scope, so no command, present or future, changes a graph its
    /// requester may not write.
    ///
    /// `before_where` is called before each `WHERE` that reads inferred statements.
    pub(crate) fn apply<'t>(
        &self,
        tx: &mut Transaction<'t>,
        requester: &crate::Requester,
        context: &UpdateContext<'_>,
        before_where: &mut BeforeWhere<'_, Transaction<'t>>,
    ) -> Result<MutationCommitReport, StoreError> {
        match self {
            Self::Restore(_) => requester.write.require_all("a restore")?,
            // The target, whether or not the write changes it: a write of statements the
            // graph has already would otherwise succeed where a new one is refused, telling
            // a requester who may not read the graph what it holds (the review of
            // 3 October 2026, A3).
            Self::Tell(request) => require_writable(requester, &request.target)?,
            Self::GraphWrite(request) => require_writable(requester, &request.target)?,
            Self::GraphDelete(target) => require_writable(requester, target)?,
            Self::Update(_) | Self::Statements(_) | Self::Delta(_) => {}
        }
        let report = self.apply_unchecked(tx, requester, context, before_where)?;
        if let Some(writable) = requester.write.access() {
            check_writable(tx, writable)?;
        }
        Ok(report)
    }

    fn apply_unchecked<'t>(
        &self,
        tx: &mut Transaction<'t>,
        requester: &crate::Requester,
        context: &UpdateContext<'_>,
        before_where: &mut BeforeWhere<'_, Transaction<'t>>,
    ) -> Result<MutationCommitReport, StoreError> {
        let mut update = |tx: &mut Transaction<'t>, request: &SparqlUpdateRequest| {
            apply_sparql_update_after(tx, request, requester, context, before_where)
        };
        match self {
            Self::Update(request) => {
                update(tx, request)?;
                Ok(MutationCommitReport::Applied { revision: 0 })
            }
            Self::Statements(request) => {
                let budget = Arc::new(context.memory.part());
                apply_statements(tx, request, requester, &budget, &mut update)?;
                Ok(MutationCommitReport::Applied { revision: 0 })
            }
            Self::Tell(request) => {
                apply_graph_write(tx, &request.as_graph_write())?;
                Ok(MutationCommitReport::Applied { revision: 0 })
            }
            Self::GraphWrite(request) => {
                apply_graph_write(tx, request).map(MutationCommitReport::GraphWrite)
            }
            Self::GraphDelete(target) => {
                apply_graph_delete(tx, target).map(MutationCommitReport::GraphDelete)
            }
            Self::Restore(request) => apply_restore(tx, request).map(MutationCommitReport::Restore),
            Self::Delta(planner) => {
                planner.plan(tx, requester, context)?;
                Ok(MutationCommitReport::Applied { revision: 0 })
            }
        }
    }
}

/// What writes are evaluated with besides their transaction and requester.
pub struct UpdateContext<'a> {
    /// The request's memory envelope within the catalog's budget: the `WHERE` clauses (and
    /// a front-end's patterns) draw from it, as the request's DL gate does.
    pub(crate) memory: nrese_exec::Envelope,
    /// The budget the requests share, within which an update with a memory limit of its own
    /// is charged its parse and `WHERE` ([`apply_sparql_update`]).
    pub(crate) shared: Option<Arc<nrese_exec::SharedBudget>>,
    /// Stops a long-running `WHERE` clause.
    pub(crate) cancellation: &'a CancellationToken,
    pub(crate) union_default_graph: bool,
    /// [`crate::StoreConfig::geosparql_stated_only`].
    pub(crate) geosparql_stated_only: bool,
    /// [`crate::StoreConfig::pattern_limits`].
    pub(crate) pattern_limits: nrese_sparql::value::PatternLimits,
    /// [`crate::StoreService::search_scope`], as the write started.
    pub(crate) search_scope: nrese_sparql::SearchScope,
    pub(crate) services: Option<nrese_sparql::Services>,
    /// The repository's namespaces: what a prefix an update uses without declaring it
    /// means (as for queries, [`crate::PreparedQuery::parse_with`]).
    pub(crate) namespaces: crate::NamespaceMap,
    /// What a requester's `WHERE` clauses read ([`crate::scopes`], as its queries).
    pub(crate) supports: Arc<crate::support::Supports>,
    pub(crate) compilation: crate::support::Compilation,
}

impl UpdateContext<'_> {
    /// Fires when the caller cancels the write: a long evaluation stops at it.
    pub fn cancellation(&self) -> &CancellationToken {
        self.cancellation
    }

    /// The repository's namespaces, by prefix.
    pub fn namespaces(&self) -> &crate::NamespaceMap {
        &self.namespaces
    }

    /// What the executor evaluates a write's patterns with: the cancellation and the
    /// request's memory envelope (within the catalog's budget, as its DL gate draws).
    pub fn resources(&self) -> nrese_sparql::Resources {
        nrese_sparql::Resources {
            cancellation: Some(self.cancellation.clone()),
            memory: self.memory.clone(),
            pattern_limits: self.pattern_limits,
            workers: Default::default(),
        }
    }

    /// The options of a SPARQL update for `requester` over the `using` dataset: what a
    /// write lowered to SPARQL Update's algebra runs [`nrese_sparql::apply_update`] with,
    /// the requester's graph access included, and what its `WHERE` clauses read: the data as
    /// its queries read it, model and view (`crate::scopes::resolve`), its views
    /// charged to the request's envelope and stopped by its cancellation.
    pub fn update_options(
        &self,
        requester: &crate::Requester,
        using: Option<nrese_sparql::QueryDatasetSpecification>,
    ) -> UpdateOptions {
        self.update_options_within(requester, using, &self.memory)
    }

    /// As [`Self::update_options`], its `WHERE` clauses charged to `memory` in place of the
    /// request's envelope: a SPARQL update's own limit ([`apply_sparql_update`]), which applies
    /// it with what it copies and stages on the request's envelope.
    pub(crate) fn update_options_within(
        &self,
        requester: &crate::Requester,
        using: Option<nrese_sparql::QueryDatasetSpecification>,
        memory: &nrese_exec::Envelope,
    ) -> UpdateOptions {
        let means = || crate::scopes::Means {
            supports: &self.supports,
            compilation: self.compilation,
            memory,
            cancellation: Some(self.cancellation),
        };
        let resolved = crate::scopes::resolve(means, &requester.read, None);
        UpdateOptions {
            using,
            resources: nrese_sparql::Resources {
                memory: memory.clone(),
                ..self.resources()
            },
            union_default_graph: self.union_default_graph,
            services: self.services.clone(),
            access: requester.read.access().cloned(),
            writable: requester.write.access().cloned(),
            geosparql_stated_only: self.geosparql_stated_only,
            search_scope: self.search_scope,
            read_model: resolved.model,
            read: (resolved.layer)
                .map(|layer| Arc::new(layer) as Arc<dyn nrese_sparql::ReadSource>),
        }
    }
}

/// Applies a SPARQL update request to `tx` for `requester`: a writer's transaction, or a
/// private one's (a session's read), whose refused writes are the request's memory limit.
pub(crate) fn apply_sparql_update<T: nrese_sparql::UpdateTarget>(
    tx: &mut T,
    request: &SparqlUpdateRequest,
    requester: &crate::Requester,
    context: &UpdateContext<'_>,
) -> Result<(), StoreError> {
    apply_sparql_update_after(tx, request, requester, context, &mut |_, _, _| Ok(()))
}

/// [`apply_sparql_update`], `before_where` called before each `WHERE` that reads inferred
/// statements.
fn apply_sparql_update_after<T: nrese_sparql::UpdateTarget>(
    tx: &mut T,
    request: &SparqlUpdateRequest,
    requester: &crate::Requester,
    context: &UpdateContext<'_>,
    before_where: &mut BeforeWhere<'_, T>,
) -> Result<(), StoreError> {
    use crate::query_executor::{ParseCharge, parse_error};
    use nrese_sparql::compat::parse_update_charged as parse;
    // Parse and the WHERE's evaluation are charged to one envelope, as a query's parse and
    // run are: the request's memory limit within the shared budget, exactly, as a staged
    // update's preparation for a read is charged (`adds_only`; without a limit, the request's
    // envelope); what it copies and stages draws on the request's envelope, its writes on the
    // transaction's. Each parse attempt is charged on its own, the charge of the one that made
    // the update held while the update runs. Read as a query's pattern is
    // (`nrese_sparql::compat`), its WHERE clauses rewritten.
    let memory = match request.memory_limit {
        Some(limit) => nrese_exec::Envelope::exact(Some(limit), context.shared.clone()),
        None => context.memory.clone(),
    };
    let charged = || ParseCharge::on(&memory);
    // Either attempt's refusal for its memory or for its HAVING's aliases is returned at
    // once.
    let refused = |error: &nrese_sparql_syntax::SparqlSyntaxError| {
        error.memory_refusal().is_some() || error.is_aliases_nested()
    };
    // Declared before the update, so released after it is freed.
    let mut held = charged();
    let first = parse(&request.update, std::iter::empty(), Arc::clone(&held) as _);
    let update = match first {
        Ok(update) => update,
        Err(error) if refused(&error) => return Err(parse_error(error)),
        Err(error) => {
            held = charged();
            let captured = request.staged.as_deref();
            let live = captured.is_none().then_some(context.namespaces());
            let staged = captured.into_iter().flat_map(|set| &*set.namespaces);
            let entries = staged.map(|(prefix, iri)| (prefix, iri));
            let namespaces = live.into_iter().flatten().chain(entries);
            // A mistake of its own: the error without the namespaces.
            let update = parse(&request.update, namespaces, Arc::clone(&held) as _);
            update.map_err(|refusal| match refused(&refusal) {
                true => parse_error(refusal),
                false => parse_error(error),
            })?
        }
    };
    // Parsed: what the parser holds while the update runs is charged exactly.
    held.settle();
    let using = crate::query_executor::protocol_dataset(
        &request.using_graphs,
        &request.using_named_graphs,
    )?;
    let mut options = context.update_options_within(requester, using, &memory);
    if let Some(staged) = &request.staged {
        options.search_scope = staged.search_scope;
    }
    // Its WHERE's memory refusal as its reader may be told it (`ReadScope::told`).
    requester.read.told(
        crate::EntryPoint::UpdateWhere,
        || memory.clone(),
        apply_update_with_writes(tx, &update, &options, &context.memory, before_where).map_err(
            |error| match error {
                nrese_sparql::UpdateError::Forbidden(graph) => crate::Refusal::Write(graph).into(),
                error => StoreError::from(error),
            },
        ),
    )
}

impl MutationCommitReport {
    /// Stamps the revision the commit produced.
    pub(crate) fn committed(self, revision: u64) -> Self {
        match self {
            Self::Applied { .. } => Self::Applied { revision },
            Self::GraphWrite(report) => Self::GraphWrite(GraphWriteReport { revision, ..report }),
            Self::GraphDelete(report) => {
                Self::GraphDelete(GraphDeleteReport { revision, ..report })
            }
            Self::Restore(report) => Self::Restore(DatasetRestoreReport { revision, ..report }),
        }
    }
}

/// Fails if `tx` changes a graph outside `writable`.
fn check_writable(
    tx: &nrese_engine::Transaction<'_>,
    writable: &nrese_sparql::GraphAccess,
) -> Result<(), StoreError> {
    let mut graphs: Vec<nrese_engine::TermId> = tx
        .inserted()
        .chain(tx.deleted())
        .map(|quad| quad.graph)
        .collect();
    graphs.sort_unstable();
    graphs.dedup();
    match graphs
        .into_iter()
        .find(|&graph| !writable.patterns.allows_id(tx, graph))
    {
        None => Ok(()),
        Some(graph) => Err(crate::Refusal::Write(graph_name(tx, graph)).into()),
    }
}

/// Refuses a graph-level command whose target `requester` may not write.
fn require_writable(
    requester: &crate::Requester,
    target: &crate::GraphTarget,
) -> Result<(), StoreError> {
    let Some(writable) = requester.write.access() else {
        return Ok(());
    };
    let graph = target.graph_name()?;
    if writable.patterns.allows_graph(&graph) {
        Ok(())
    } else {
        Err(crate::Refusal::Write(graph).into())
    }
}

/// The graph `id` of `tx` (either transaction kind) as a name.
pub(crate) fn graph_name(
    tx: &impl nrese_engine::PendingView,
    id: nrese_engine::TermId,
) -> nrese_rdf::GraphName {
    match tx.decode(id) {
        _ if id == nrese_engine::TermId::DEFAULT_GRAPH => nrese_rdf::GraphName::DefaultGraph,
        Some(nrese_rdf::Term::NamedNode(node)) => nrese_rdf::GraphName::NamedNode(node),
        Some(nrese_rdf::Term::BlankNode(node)) => nrese_rdf::GraphName::BlankNode(node),
        _ => nrese_rdf::GraphName::DefaultGraph,
    }
}
