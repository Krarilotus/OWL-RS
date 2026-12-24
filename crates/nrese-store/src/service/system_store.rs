//! A system or scratch store: the only store whose writes pass no validation gate.

use std::sync::Arc;

use nrese_engine::{Engine, EngineConfig, EngineError, Snapshot};

use crate::error::{StoreError, StoreResult};
use crate::update::{SparqlUpdateRequest, UpdateExecutionReport};
use crate::{
    CancellationToken, ClassificationReport, GraphWriteReport, GraphWriteRequest, PreparedQuery,
    ReadContext, ReadScope, Runtime, ShaclValidation, ShaclValidationRequest, SparqlQueryRequest,
    StatementPattern, StoreConfig, StoreMode, StoreRole,
};

use super::StoreService;

/// A store for the server's own state (its access state, saved queries) or a scratch store
/// (a draft's check), built by its own constructors and never from a repository's store. Its
/// writes pass no gate; it serves only the reads its users make, to them alone.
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
    /// A scratch store over `config`, in memory: one on disk is refused
    /// ([`StoreError::ScratchOnDisk`]), the server's own state opening only
    /// [`SystemStore::beside`] its repository.
    pub fn new(config: StoreConfig) -> StoreResult<Self> {
        if config.mode == StoreMode::OnDisk {
            return Err(StoreError::ScratchOnDisk);
        }
        let mut store = StoreService::new(config)?;
        store.role = StoreRole::System;
        Ok(Self(store))
    }

    /// The system store of a server whose repository store has `repository`'s settings, on
    /// `runtime`: in memory beside a repository in memory, else in the directory reserved
    /// for it, `system` in the repository's data directory.
    pub fn beside(repository: &StoreConfig, runtime: Arc<Runtime>) -> StoreResult<Self> {
        StoreService::open_as(config_beside(repository), runtime, StoreRole::System, false)
            .map(Self)
    }

    /// Refuses, as [`Self::beside`] would, a directory beside `repository` that isn't the system
    /// store's or can't be opened, with nothing but its lock file written: a server asks before it
    /// changes the repository, which an upgrade does for good. The role of one it takes is written
    /// here, so that no other open can make it a repository meanwhile. One that isn't there
    /// isn't made.
    pub fn check_beside(repository: &StoreConfig) -> StoreResult<()> {
        let config = config_beside(repository);
        let dir = &config.data_dir;
        if config.mode == StoreMode::InMemory || !dir.is_dir() {
            return Ok(());
        }
        let (lock, says) = crate::store_role::claim(dir, StoreRole::System)?;
        if says {
            return Ok(());
        }
        let mut judged = Ok(());
        let mut judge = |held: &Snapshot| {
            judged = crate::store_role::judge(dir, StoreRole::System, held)
                .and_then(|()| crate::store_role::record(dir, StoreRole::System));
            false // asked only: the open ends here
        };
        match Engine::open_locked(dir, lock, EngineConfig::default(), Some(&mut judge)) {
            Err(EngineError::Refused(_)) | Ok(_) => judged,
            Err(error) => Err(error.into()),
        }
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

    // The reads of the access state and of a draft's check, as the store makes them.

    pub(crate) fn statements(
        &self,
        read: &ReadContext<'_>,
        pattern: &StatementPattern,
    ) -> StoreResult<Vec<nrese_rdf::Quad>> {
        self.0.statements(read, pattern)
    }

    pub(crate) fn maintenance_error(&self) -> Option<nrese_engine::EngineError> {
        self.0.maintenance_error()
    }

    pub(crate) fn validate_shacl(
        &self,
        scope: &ReadScope,
        request: &ShaclValidationRequest,
        cancellation: &CancellationToken,
    ) -> StoreResult<ShaclValidation> {
        self.0.validate_shacl(scope, request, cancellation)
    }

    pub(crate) fn prepare_query(&self, request: &SparqlQueryRequest) -> StoreResult<PreparedQuery> {
        self.0.prepare_query(request)
    }

    pub(crate) fn run_query(
        &self,
        prepared: &PreparedQuery,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
    ) -> StoreResult<()> {
        self.0.run_query(prepared, cancellation, out)
    }

    pub(crate) fn rematerialise_until(
        &self,
        program: impl Into<nrese_reasoner::RuleProgram>,
        stop: nrese_reasoner::eval::Stop<'_>,
    ) -> StoreResult<crate::reasoning::MaterialisationReport> {
        self.0.rematerialise_until(program, stop)
    }

    pub(crate) fn classify_until(
        &self,
        scope: &ReadScope,
        stop: nrese_reasoner::eval::Stop<'_>,
    ) -> StoreResult<ClassificationReport> {
        self.0.classify_until(scope, stop)
    }
}

/// The settings of the system store beside a repository store with `repository`'s: its
/// memory policy is the repository's (the operator's setting), never a default of its own
/// that no setting reaches.
pub(crate) fn config_beside(repository: &StoreConfig) -> StoreConfig {
    let config = match repository.mode {
        StoreMode::OnDisk => {
            StoreConfig::on_disk(repository.data_dir.join(crate::store_role::SYSTEM_DIR))
        }
        StoreMode::InMemory => StoreConfig::in_memory(),
    };
    StoreConfig {
        process_memory_bytes: repository.process_memory_bytes,
        ..config
    }
}

#[cfg(test)]
#[path = "system_store_tests.rs"]
mod tests;
