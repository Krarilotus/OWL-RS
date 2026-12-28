//! The repository catalogue is the store's ([`nrese_store::catalog`]); the server maps its
//! errors to HTTP and reads RDF4J's and GraphDB's repository configurations into its
//! settings ([`crate::repository_config`]).

pub use nrese_store::catalog::{
    Catalog, CatalogError, DEFAULT_REPOSITORY, Effective, PipelineSlot, Removal, Repository, check,
    check_title, default_settings_file, stored_default_settings, write_settings,
};

use crate::error::ApiError;

impl From<CatalogError> for ApiError {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::Invalid(message) => ApiError::bad_request(message),
            CatalogError::NotFound(message) => ApiError::not_found(message),
            CatalogError::Conflict(message) | CatalogError::Exists(message) => {
                ApiError::conflict(message)
            }
            CatalogError::Store(message) => ApiError::internal(message),
            CatalogError::Unsettled(detail) => crate::access::unsettled(None, &detail),
            CatalogError::Unavailable(message) => ApiError::unavailable(message),
            // A stop for the process's memory: answered as on every route.
            stopped @ CatalogError::MemoryStopped { .. } => stopped
                .stop()
                .and_then(|stop| crate::http::memory_stopped(&stop))
                .unwrap_or_else(|| ApiError::internal(stopped.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use nrese_exec::memory::MemoryStopCause;

    use super::CatalogError;
    use crate::error::ApiError;

    /// Spec (`docs/ops/http-api.md`, the busy row): a change or creation of a repository
    /// stopped at the process's memory limit is the server being busy, with `Retry-After`,
    /// naming the limit's setting; one stopped because the process's memory couldn't be read
    /// is the server's fault, without it.
    #[test]
    fn a_catalogue_stop_for_memory_is_busy_at_the_limit_and_a_fault_when_unread() {
        let answer = |cause| {
            ApiError::from(CatalogError::MemoryStopped {
                cause,
                limit: 1 << 30,
            })
            .into_response()
        };
        let at_the_limit = answer(MemoryStopCause::OverLimit);
        assert_eq!(at_the_limit.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(at_the_limit.headers().contains_key(header::RETRY_AFTER));
        let unread = answer(MemoryStopCause::Unread);
        assert_eq!(unread.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!unread.headers().contains_key(header::RETRY_AFTER));
    }
}
