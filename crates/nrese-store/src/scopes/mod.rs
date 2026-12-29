//! The reasoning scopes: which graphs are reasoned together, and which inferences a read
//! sees. One function decides it ([`resolve`]), from the reader's rights and the request: for
//! queries, statements, a graph's content and an update's `WHERE`, on a revision or on a
//! transaction's pending state. Others don't ask it: the sizes per graph and the list of graphs
//! read asserted statements by the reader's rights, and autocompletion, for a reader of every
//! graph alone, selects its statements itself.
//!
//! - **[`Resolved`]** is the answer: the statements a read may see at most, and the layer of
//!   inferences it reads, if any. It is made without the store, so no graph a reader can't
//!   read has a part in it.
//! - **A [`Layer`]** is one closure a read sees: the graphs it is computed from (its
//!   premises), named by patterns, and the rules. There is one scope today, over every
//!   graph; a layer is that scope cut to a reader's graphs, or to a query's dataset
//!   (`inference-scope=dataset`).
//! - **The closure itself** is fetched last, and in one place ([`Layer::fetch`]): today a view
//!   of the store's closure by the support sets ([`crate::support`]).

#[cfg(test)]
mod tests;

use std::sync::Arc;

use nrese_engine::{
    EncodedQuad, EngineError, PendingView, PrivateTransaction, ReadModel, Snapshot, TermId,
    Transaction,
};
use nrese_exec::{Budget, ChargedVec, Envelope};
use nrese_sparql::{CancellationToken, GraphAccess, GraphPatterns, PendingRead};

use crate::reader_facts::ReaderFacts;
use crate::support::{
    Compilation, Kept, Supports, Unavailable, Viewed, Work, dedup, made_with_other_rules,
};

/// What a layer's closure is made with: the store's support sets and settings, the envelope
/// that making it is charged to, and the read's cancellation, which stops it.
pub(crate) struct Means<'a> {
    pub(crate) supports: &'a Arc<Supports>,
    pub(crate) compilation: Compilation,
    pub(crate) memory: &'a Envelope,
    pub(crate) cancellation: Option<&'a CancellationToken>,
}

/// A version as a reader reads it, and what is kept of what it tells them ([`ReaderFacts`]);
/// `None` where no view of theirs was made.
pub(crate) type Read = (Snapshot, Option<Arc<ReaderFacts>>);

/// What one read sees of the store.
pub(crate) struct Resolved {
    /// The statements it reads at most ([`crate::ReadScope::model`]).
    pub(crate) model: ReadModel,
    /// The inferences it reads as a layer of its own. `None`: the store's as they stand, or
    /// none, as `model` says.
    pub(crate) layer: Option<Layer>,
}

/// What a read with `rights` sees, the one decision of it. `dataset`: the graphs of a query
/// asked with `inference-scope=dataset` ([`of_dataset`]), whose closure it then reads in place
/// of the store's. Without one, a reader of every graph and a reader who sees no inferred
/// statement have no layer; a reader of some graphs who sees them, by their support or every
/// one, has its own. `means` is asked only where there is a layer to make with it.
pub(crate) fn resolve<'a>(
    means: impl FnOnce() -> Means<'a>,
    rights: &crate::ReadScope,
    dataset: Option<&Arc<GraphAccess>>,
) -> Resolved {
    let model = rights.model();
    let premises = match dataset {
        Some(graphs) => Some(graphs),
        None => rights.access().filter(|_| model == ReadModel::Materialised),
    };
    let layer = premises.map(|premises| {
        let means = means();
        Layer {
            supports: Arc::clone(means.supports),
            compilation: means.compilation,
            premises: Arc::clone(premises),
            reader_of_some_graphs: !rights.reads_everything(),
            memory: means.memory.clone(),
            cancellation: means.cancellation.cloned(),
        }
    });
    Resolved { model, layer }
}

/// The premises of `inference-scope=dataset` over the graphs named `graphs`, for a reader with
/// `rights`: those of them it may read, whatever its policy on inferences.
pub(crate) fn of_dataset(mut graphs: Vec<String>, rights: &crate::ReadScope) -> GraphAccess {
    if let Some(access) = rights.access() {
        graphs.retain(|iri| access.patterns.allows(iri));
    }
    graphs.sort_unstable();
    graphs.dedup();
    GraphAccess {
        patterns: GraphPatterns {
            graphs,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }
}

/// The layer of a query asked with `inference-scope=dataset`; `None` for any other query.
pub(crate) fn of_dataset_query<'a>(
    means: impl FnOnce() -> Means<'a>,
    prepared: &crate::query_executor::PreparedQuery,
) -> Option<Layer> {
    let dataset = prepared.inference_scope.as_ref()?;
    let rights = crate::ReadScope::of(prepared.access().cloned());
    resolve(means, &rights, Some(dataset)).layer
}

/// One closure a read sees: of a committed revision ([`Self::committed`], [`Self::scoped`]) or
/// of a transaction's pending state ([`Self::pending`]). What making it reads and builds is
/// charged to the read's envelope, and its cancellation stops it.
pub(crate) struct Layer {
    supports: Arc<Supports>,
    compilation: Compilation,
    /// The graphs it is computed from, and whether by support or every inference.
    premises: Arc<GraphAccess>,
    /// False only for a query's own dataset ([`of_dataset`]) asked by a reader of every graph,
    /// who has no other layer.
    reader_of_some_graphs: bool,
    memory: Envelope,
    cancellation: Option<CancellationToken>,
}

impl Layer {
    /// Whether `snapshot` is read through a view: by support, or seeing every inference while
    /// a named graph is out of reach (a fact asserted only there, and derived, is shown as
    /// inferred).
    pub(crate) fn through_view(&self, snapshot: &Snapshot) -> bool {
        self.premises.inferred_by_support
            || snapshot
                .named_graphs()
                .any(|graph| !self.premises.patterns.allows_id(snapshot, graph))
    }

    /// The layer's closure at `snapshot`, with the statements it is read beside: the one place
    /// a closure comes from.
    fn fetch(&self, snapshot: &Snapshot) -> Result<Viewed, Unavailable> {
        self.supports.view(
            snapshot,
            &self.premises,
            self.compilation,
            &self.memory,
            self.cancellation.as_ref(),
        )
    }

    /// `snapshot`, a committed revision, as this reader reads it. Refused while the rules in
    /// place aren't its certificate's, with a view or without one: a refusal only where a
    /// graph is out of the reader's reach would tell it that one is. Its view refused for
    /// memory is told as the server's query memory in use, and nothing more: the view is
    /// built from every graph (its sets, the facts it adds), so which budget refused it,
    /// the reading query's or the one all queries share, and that budget's limit, depend on
    /// graphs it can't read. A refusal because the process's memory couldn't be read depends
    /// on no graph, and is told as it is. A dataset's layer asked by a reader of every graph
    /// is told whole: the selector is the query's, not the reader's.
    ///
    /// With what is kept of what the view tells this reader; `None` where no view was made.
    pub(crate) fn read(&self, snapshot: &Snapshot) -> Result<Read, Unavailable> {
        let generation = self.supports.generation_at(snapshot);
        if made_with_other_rules(&generation, snapshot, self.compilation.hide_unnamed_classes) {
            return Err(Unavailable::OtherProgram(self.compilation.replica));
        }
        match self.through_view(snapshot) {
            true => self
                .fetch(snapshot)
                .map(|(view, facts)| (view, Some(facts)))
                .map_err(|unavailable| match unavailable {
                    Unavailable::Memory(exceeded)
                        if self.reader_of_some_graphs && !exceeded.unread =>
                    {
                        Unavailable::QueryMemoryInUse
                    }
                    unavailable => unavailable,
                }),
            false => Ok((snapshot.clone(), None)),
        }
    }

    /// [`Self::read`]'s view, for a read that is told no status.
    pub(crate) fn committed(&self, snapshot: &Snapshot) -> Result<Snapshot, Unavailable> {
        self.read(snapshot).map(|(view, _)| view)
    }

    /// A dataset's layer ([`of_dataset`]) for a read in `model`: it may use only a supported,
    /// certified closure.
    pub(crate) fn scoped(
        &self,
        snapshot: &Snapshot,
        model: ReadModel,
    ) -> crate::StoreResult<Snapshot> {
        use crate::{StoreError, service::Certificate};
        use nrese_sparql::QueryEvaluationError::ScopedInferenceUnavailable;
        let generation = self.supports.generation_at(snapshot);
        let replica = self.compilation.replica;
        if !replica && Certificate::bare(snapshot, generation.rules.is_some()) {
            return Ok(snapshot.clone());
        }
        if replica
            || Certificate::of(snapshot).is_none()
            || (generation.ever
                && made_with_other_rules(
                    &generation,
                    snapshot,
                    self.compilation.hide_unnamed_classes,
                ))
        {
            return Err(StoreError::NotRematerialised { replica });
        }
        if model == ReadModel::Asserted {
            return Ok(snapshot.clone());
        }
        if self.compilation.compact {
            return Err(ScopedInferenceUnavailable("reasoner.equality").into());
        }
        if self.compilation.hide_unnamed_classes {
            return Err(ScopedInferenceUnavailable("reasoner.unnamed_classes").into());
        }
        if generation.rules.is_none() {
            return Err(ScopedInferenceUnavailable("reasoner.mode").into());
        }
        Ok(self.committed(snapshot)?)
    }

    /// What `tx` holds, its base and its pending changes, as this reader reads it: with
    /// nothing pending, its base ([`Self::committed`]). The changes aren't reasoned over until
    /// the commit, so what they change of the reader's view is the statements they assert
    /// and delete (`Transaction::pending_over`) and, of the statements the view adds (asserted
    /// only in graphs the reader can't read, and derived), those they assert where the reader
    /// reads: the view of the base, kept, with the delta applied. O(d log n) for d pending
    /// changes; nothing of the view is scanned or copied. Either kind of transaction, its
    /// pending snapshot made against `budget`; refused (a private transaction's charges), the
    /// read fails with the engine's refusal.
    pub(crate) fn pending<T: PendingView>(
        &self,
        tx: &T,
        budget: &Arc<Budget>,
    ) -> crate::StoreResult<Snapshot> {
        if tx.pending() == (0, 0) && tx.inferred_pending() == (0, 0) {
            return Ok(self.committed(tx.base())?);
        }
        // Its base as the reader reads it, refused as [`Self::committed`] is.
        let view = self.committed(tx.base())?;
        if !self.through_view(tx.base()) {
            return Ok(tx.pending_snapshot_within(budget)?);
        }
        // A view made before isn't made again: the read's cancellation still stops it here.
        // What the view adds to the pending snapshot is kept with it, on `budget`.
        let working = Work {
            budget: Arc::clone(budget),
            cancellation: self.cancellation.clone(),
        };
        working.go_on()?;
        let mut hidden: Kept<EncodedQuad> = ChargedVec::new(Arc::clone(&working));
        for quad in tx.inserted() {
            let fact = EncodedQuad::new(
                quad.subject,
                quad.predicate,
                quad.object,
                TermId::DEFAULT_GRAPH,
            );
            if self
                .premises
                .patterns
                .allows_id(&PendingRead::new(tx, budget), quad.graph)
                && view.contains_in(ReadModel::Inferred, &fact)
                && !tx.base().contains_in(ReadModel::Inferred, &fact)
            {
                hidden.push(fact)?;
            }
        }
        hidden.sort_unstable();
        dedup(&mut hidden);
        Ok(tx.pending_over_within(&view, &hidden, budget)?)
    }
}

/// An update's `WHERE` clauses read the transaction's state as its requester's queries
/// would ([`Layer::pending`]), for either kind of transaction; the failure as the store's
/// error for it says ([`From<Unavailable>`](crate::StoreError)), a memory refusal as the
/// evaluation's.
impl nrese_sparql::ReadSource for Layer {
    fn state(
        &self,
        tx: &Transaction<'_>,
        budget: &Arc<Budget>,
    ) -> Result<Snapshot, nrese_sparql::QueryEvaluationError> {
        self.pending(tx, budget).map_err(as_evaluation)
    }

    fn private_state(
        &self,
        tx: &PrivateTransaction<'_>,
        budget: &Arc<Budget>,
    ) -> Result<Snapshot, nrese_sparql::QueryEvaluationError> {
        self.pending(tx, budget).map_err(as_evaluation)
    }
}

/// A reader's failure as its `WHERE` clause's evaluation's.
fn as_evaluation(error: crate::StoreError) -> nrese_sparql::QueryEvaluationError {
    match error {
        crate::StoreError::SparqlEvaluation(error) => error,
        crate::StoreError::Engine(EngineError::MemoryLimit(exceeded)) => {
            nrese_sparql::QueryEvaluationError::MemoryLimit(exceeded)
        }
        error => nrese_sparql::QueryEvaluationError::Dataset(Box::new(error)),
    }
}
