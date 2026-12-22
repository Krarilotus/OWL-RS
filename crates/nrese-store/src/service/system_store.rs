//! A system or scratch store: the only store whose writes pass no validation gate.

use crate::error::StoreResult;
use crate::update::{SparqlUpdateRequest, UpdateExecutionReport};
use crate::{GraphWriteReport, GraphWriteRequest, StoreConfig};

use super::StoreService;

/// A store for the server's own state (its access state, saved queries) or a scratch store
/// (a draft's check), built by its own constructors and never from a repository's store. Its
/// writes pass no gate; it reads as any store does ([`StoreService`]).
///
/// It is built, not converted: a repository's store doesn't become one.
///
/// ```no_run
/// fn open(config: nrese_store::StoreConfig) {
///     let _ = nrese_store::SystemStore::new(config);
/// }
/// ```
///
/// ```compile_fail
/// fn open(repository: nrese_store::StoreService) {
///     let _ = nrese_store::SystemStore(repository);
/// }
/// ```
///
/// Nor does it give a repository's store: a repository's store is cloned, a system store
/// is not reached through.
///
/// ```no_run
/// fn clone(repository: &nrese_store::StoreService) {
///     let _: nrese_store::StoreService = nrese_store::StoreService::clone(repository);
/// }
/// ```
///
/// ```compile_fail
/// fn clone(system: nrese_store::SystemStore) {
///     let _: nrese_store::StoreService = nrese_store::StoreService::clone(&*system);
/// }
/// ```
#[derive(Clone)]
pub struct SystemStore(StoreService);

impl SystemStore {
    /// A system store over `config` ([`StoreService::new`]).
    pub fn new(config: StoreConfig) -> StoreResult<Self> {
        StoreService::new(config).map(Self)
    }

    /// A system store on resources shared with other stores ([`StoreService::with_runtime`]).
    pub fn with_runtime(
        config: StoreConfig,
        runtime: std::sync::Arc<crate::Runtime>,
    ) -> StoreResult<Self> {
        StoreService::with_runtime(config, runtime).map(Self)
    }

    /// Applies an update with no gate, every graph.
    pub(crate) fn update_ungated(
        &self,
        request: &SparqlUpdateRequest,
    ) -> StoreResult<UpdateExecutionReport> {
        self.0.update_past_gates(request)
    }

    /// Writes a graph with no gate.
    pub(crate) fn graph_write_ungated(
        &self,
        request: &GraphWriteRequest,
    ) -> StoreResult<GraphWriteReport> {
        self.0.graph_write_past_gates(request)
    }
}

impl std::ops::Deref for SystemStore {
    type Target = StoreService;

    fn deref(&self) -> &StoreService {
        &self.0
    }
}

#[cfg(test)]
#[path = "system_store_tests.rs"]
mod tests;
