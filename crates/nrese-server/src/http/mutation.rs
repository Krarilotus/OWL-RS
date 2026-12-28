//! Transport adapter for the store-owned mutation pipeline.
//!
//! Runs the pipeline on the blocking pool, enforces the policy timeout through a
//! [`MutationTicket`] and maps [`MutationError`] to HTTP. It contains no write semantics:
//! a timeout is only reported if the ticket guarantees the mutation was not committed.

use axum::http::{HeaderMap, HeaderValue};
use std::time::Duration;

use nrese_store::{
    MutationCommand, MutationCommitReport, MutationError, MutationKind, MutationTicket, StoreError,
    WriteEffect,
};

use crate::error::ApiError;
use crate::policy::PolicyConfig;
use crate::state::AppState;

pub async fn run(
    state: &AppState,
    command: MutationCommand,
    access: &crate::access::AccessView,
    timeout: Duration,
    timeout_message: &'static str,
) -> Result<(MutationCommitReport, HeaderMap), ApiError> {
    state.ensure_serving()?;
    let pipeline = state.pipeline();
    let policy = state.policy();
    let requester = access.requester();
    let gate = pipeline.store().config().shacl_gate;
    let reads_shapes = requester.read.access().is_none_or(|read| {
        read.patterns
            .allows(&pipeline.store().config().shapes_graph)
    });
    let ticket = MutationTicket::checking(access.rights.clone());
    let repository = state.repository_id().to_owned();
    let answer = super::effect::run(
        state.repository_id(),
        ticket.clone(),
        timeout,
        timeout_message,
        super::effect::LostCancel::AwaitEnd,
        None::<()>,
        move |ticket, _| {
            pipeline
                .apply(command, &requester, ticket)
                .map_err(|error| map_error(&policy, &repository, error, timeout_message))
        },
    )
    .await;
    answer.map(|answer| {
        (
            answer,
            publication_headers(gate, reads_shapes, ticket.write_effect()),
        )
    })
}

pub(super) fn publication_headers(
    gate: nrese_store::ShaclGate,
    reads_shapes: bool,
    effect: WriteEffect,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let value = if gate == nrese_store::ShaclGate::Off {
        None
    } else if !reads_shapes {
        Some(HeaderValue::from_static("not-shown"))
    } else if let nrese_store::WriteEffect::Published { receipt, .. } = effect
        && let nrese_store::ReceiptKind::Marked(cause) = receipt.kind()
    {
        Some(
            HeaderValue::from_str(&format!("unchecked; cause={}", cause.as_str()))
                .expect("static SHACL cause"),
        )
    } else {
        None
    };
    if let Some(value) = value {
        headers.insert("nrese-shacl", value);
    }
    headers
}

/// What a write refused for an untagged language string can do instead.
const OLDER_FILE: &str = "If an earlier version exported this document, load it, which reads the \
     plain string in this literal's place: RDF/XML, JSON-LD and Binary RDF with `nrese-server \
     load` or `POST …/import`, any other format with `nrese-server load --replace`, an N-Quads \
     backup also with `POST …/restore`.";

/// The HTTP status of a failed mutation, including conflicts with the repository's state.
/// The store classifies its errors ([`StoreError::is_request_error`]); the transport only
/// maps the classes, so every mutation kind reports a storage failure the same way.
fn map_error(
    policy: &PolicyConfig,
    repository: &str,
    error: MutationError,
    timeout_message: &str,
) -> ApiError {
    match error {
        MutationError::Store { kind, source } => {
            if source.is_unsettled() {
                crate::access::unsettled(Some(repository), &source.to_string())
            } else if source.is_server_memory_limit() {
                ApiError::out_of_memory(format!(
                    "{source} (budgets.total_query_memory, NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES)"
                ))
            } else if source.is_memory_limit() {
                ApiError::payload_too_large(format!(
                    "{source} (budgets.query_memory, NRESE_MAX_QUERY_MEMORY_BYTES)"
                ))
            } else if matches!(source, StoreError::Forbidden(_)) {
                ApiError::forbidden(source.to_string())
            } else if source.is_replica_write() {
                ApiError::conflict(source.to_string())
            } else if source.is_term_too_deep() {
                ApiError::bad_request(format!("{source} (rdf.max_triple_term_depth)"))
            } else if let Some(stopped) = crate::http::memory_stopped(&source) {
                stopped
            } else if let Some(failed) = crate::http::sparql::endpoint_failed(&source) {
                failed
            } else if !source.is_request_error() {
                ApiError::internal(format!("{} failed: {source}", kind_name(kind)))
            } else if matches!(source, StoreError::SparqlSyntax(_)) {
                policy.bad_request_for_sparql_parse_error(source.to_string())
            } else if source.is_untagged_language_string() {
                ApiError::bad_request(format!("{source}. {OLDER_FILE}"))
            } else {
                ApiError::bad_request(source.to_string())
            }
        }
        MutationError::Rejected(reject) => ApiError::rejected(*reject),
        error @ MutationError::ShaclShapesUnusable(_) => {
            ApiError::ShaclShapesUnusable(error.to_string())
        }
        MutationError::Cancelled => ApiError::timeout(timeout_message.to_owned()),
        error @ MutationError::Retired => ApiError::busy(error.to_string()),
        error @ MutationError::RightsChanged => ApiError::RightsChanged(error.to_string()),
        error @ MutationError::Gate(_) => ApiError::internal(error.to_string()),
    }
}

fn kind_name(kind: MutationKind) -> &'static str {
    match kind {
        MutationKind::Update => "update",
        MutationKind::Tell => "tell",
        MutationKind::GraphWrite => "graph write",
        MutationKind::GraphDelete => "graph delete",
        MutationKind::Restore => "restore",
        MutationKind::Statements => "statements",
        MutationKind::Delta => "write",
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use nrese_store::{EngineError, MutationError, MutationKind, StoreError};

    use super::map_error;
    use crate::policy::PolicyConfig;

    fn status(error: MutationError) -> StatusCode {
        map_error(&PolicyConfig::default(), "nrese", error, "timeout")
            .into_response()
            .status()
    }

    /// Every mutation kind: the request's faults are 4xx and storage faults 5xx. A
    /// cancellation is a timeout, an internal gate failure is 500, and unusable stored
    /// shapes are a conflict.
    #[test]
    #[allow(clippy::disallowed_methods)] // a syntax error of a text of its own
    fn failures_keep_their_meaning_for_every_mutation_kind() {
        let kinds = [
            MutationKind::Update,
            MutationKind::Tell,
            MutationKind::GraphWrite,
            MutationKind::GraphDelete,
            MutationKind::Restore,
            MutationKind::Statements,
            MutationKind::Delta,
        ];
        for kind in kinds {
            let syntax = nrese_store::PreparedQuery::parse(&nrese_store::SparqlQueryRequest::all(
                "SELECT {",
            ))
            .unwrap_err();
            assert!(matches!(syntax, StoreError::SparqlSyntax(_)));
            let request = [syntax, StoreError::InvalidGraphIri("not an iri".to_owned())];
            for source in request {
                assert_eq!(
                    status(MutationError::Store { kind, source }),
                    StatusCode::BAD_REQUEST,
                    "{kind:?}"
                );
            }
            let engine =
                StoreError::Engine(EngineError::Corruption("simulated failure".to_owned()));
            assert_eq!(
                status(MutationError::Store {
                    kind,
                    source: engine
                }),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{kind:?}"
            );
            let io = StoreError::Io(std::io::Error::other("disk full"));
            assert_eq!(
                status(MutationError::Store { kind, source: io }),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{kind:?}"
            );
        }
        for (error, expected) in [
            (MutationError::Cancelled, StatusCode::REQUEST_TIMEOUT),
            (
                MutationError::Gate("ill-formed SHACL shapes: a malformed path".to_owned()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                MutationError::ShaclShapesUnusable(vec!["a malformed path".to_owned()]),
                StatusCode::CONFLICT,
            ),
        ] {
            assert_eq!(status(error), expected);
        }
    }

    /// Spec: a read replica's refusal of a local write (`EngineError::ReplicaWrite`) is a
    /// conflict with the server's role, 409, for every mutation kind and for a read's
    /// mapping alike; never a server error.
    #[test]
    fn a_replicas_refusal_of_a_local_write_is_a_conflict() {
        let refusal = || StoreError::Engine(EngineError::ReplicaWrite);
        for kind in [
            MutationKind::Update,
            MutationKind::Tell,
            MutationKind::GraphWrite,
            MutationKind::GraphDelete,
            MutationKind::Restore,
            MutationKind::Statements,
            MutationKind::Delta,
        ] {
            let source = refusal();
            assert_eq!(
                status(MutationError::Store { kind, source }),
                StatusCode::CONFLICT,
                "{kind:?}"
            );
        }
        let read = crate::http::sparql::refused_or(refusal(), crate::error::ApiError::internal);
        assert_eq!(
            read.into_response().status(),
            StatusCode::CONFLICT,
            "a read's"
        );
    }

    /// Spec: a commit stopped at the process's memory limit is refused for now, not failed:
    /// 503 with `Retry-After`, as a shared budget with no room is (`docs/ops/http-api.md`), the
    /// same write may succeed later. One stopped because the process's memory couldn't be read
    /// is the server's fault (500), and its message says what happened, not that the limit was
    /// reached.
    #[test]
    fn a_memory_stop_is_unavailable_for_now_and_an_unreadable_memory_the_servers_fault() {
        let kind = MutationKind::Update;
        let response = |source| {
            map_error(
                &PolicyConfig::default(),
                "nrese",
                MutationError::Store { kind, source },
                "timeout",
            )
            .into_response()
        };
        let limit = response(StoreError::ProcessMemoryLimit { limit: 1 << 30 });
        let unread = response(StoreError::MemoryUnreadable { limit: 1 << 30 });
        assert_eq!(limit.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            limit
                .headers()
                .contains_key(axum::http::header::RETRY_AFTER),
            "a stop at the limit says when to try again"
        );
        assert_eq!(unread.status(), StatusCode::INTERNAL_SERVER_ERROR);
        for stop in [
            StoreError::ProcessMemoryLimit { limit: 1 << 30 },
            StoreError::MemoryUnreadable { limit: 1 << 30 },
        ] {
            let told = crate::http::memory_stopped(&stop)
                .expect("a stop")
                .to_string();
            assert!(told.contains("nothing was applied"), "{told}");
            let installed = StoreError::Installed {
                revision: 3,
                cause: Box::new(stop),
            };
            assert!(
                crate::http::memory_stopped(&installed).is_none(),
                "{installed}"
            );
        }
        let message = StoreError::MemoryUnreadable { limit: 1 << 30 }.to_string();
        assert!(message.contains("couldn't be read"), "{message}");
        assert!(
            !message.contains("at the process's memory limit"),
            "{message}"
        );
    }

    /// Spec: an update whose `WHERE` met the process's memory stop, which its evaluation
    /// carries as its dataset's failure, is answered as the stop itself: 503 with
    /// `Retry-After` at the limit, 500 where the memory couldn't be read.
    #[test]
    fn a_memory_stop_met_by_an_updates_pattern_is_answered_as_the_stop() {
        use nrese_sparql::{QueryEvaluationError, UpdateError};
        let response = |stop| {
            let source = StoreError::SparqlUpdate(UpdateError::Evaluation(
                QueryEvaluationError::Dataset(Box::new(stop)),
            ));
            map_error(
                &PolicyConfig::default(),
                "nrese",
                MutationError::Store {
                    kind: MutationKind::Update,
                    source,
                },
                "timeout",
            )
            .into_response()
        };
        let limit = response(StoreError::ProcessMemoryLimit { limit: 1 << 30 });
        assert_eq!(limit.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            limit
                .headers()
                .contains_key(axum::http::header::RETRY_AFTER),
            "a stop at the limit says when to try again"
        );
        let unread = response(StoreError::MemoryUnreadable { limit: 1 << 30 });
        assert_eq!(unread.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
