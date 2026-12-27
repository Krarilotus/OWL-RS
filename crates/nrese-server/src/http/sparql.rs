use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use nrese_store::{
    CancellationToken, GraphResultFormat, MutationCommand, QueryResultKind, SolutionsResultFormat,
    SparqlQueryRequest, SparqlUpdateRequest, StoreError,
};

use crate::error::ApiError;
use crate::http::media::{BOOLEAN, GRAPHS, SOLUTIONS, negotiated};
use crate::http::mutation;
use crate::http::requests::{Explain, QueryOperation, UpdateOperation};
use crate::http::result_stream::{ChannelWriter, Pace, Reader, stream_blocking};
use crate::policy::PolicyConfig;
use crate::state::AppState;

const QUERY_TIMEOUT_MESSAGE: &str = "query execution exceeded policy timeout";

/// How long before the policy deadline an `owl2-dl` read stops deciding, so that its answer,
/// told incomplete with the rows it has, is written before the deadline's 408: twice the largest
/// time measured from that stop to the first frame, 0.135 s (57,000 individuals, a 10 s limit).
const DL_ANSWER_MARGIN: std::time::Duration = std::time::Duration::from_millis(300);

/// Evaluates a query and streams its results. The policy timeout is a real deadline: when
/// it passes, evaluation is cancelled, whether or not results have started streaming.
pub async fn execute_query(
    state: AppState,
    operation: QueryOperation,
    accept: Option<&str>,
) -> Result<Response, ApiError> {
    execute_query_in(state, operation, accept, None).await
}

/// [`execute_query`] on the data as `pending` would leave it (a read inside an RDF4J
/// transaction); with `None`, on the committed data.
pub async fn execute_query_in(
    state: AppState,
    operation: QueryOperation,
    accept: Option<&str>,
    pending: Option<nrese_store::StatementsRequest>,
) -> Result<Response, ApiError> {
    let reader = Reader::of(&nrese_store::ReadScope::of(operation.access.clone()));
    if let Some(response) = reader.refuse_unframed() {
        return Ok(response);
    }
    state.ensure_serving()?;
    let policy = state.policy().clone();
    policy.enforce_query_bytes(operation.query.len())?;
    let deadline = tokio::time::Instant::now() + policy.timeouts.query;

    let explain = operation.explain;
    // An EXPLAIN plans or runs on the committed data alone: inside a transaction it would
    // describe a dataset other than the one the transaction's reads see.
    if explain != Explain::No && pending.is_some() {
        return Err(ApiError::bad_request(
            "explain isn't available inside a transaction: its plan would be the committed \
             data's, not the transaction's",
        ));
    }
    let origin = operation.origin.clone();
    let mut request = build_query_request(operation);
    let memory = policy.limits.max_query_memory_bytes;
    request.memory_limit = (memory > 0).then_some(memory);
    let at = deadline.into_std();
    request.deadline = Some(at.checked_sub(DL_ANSWER_MARGIN).unwrap_or(at));
    // Prefixes it doesn't declare mean what the repository's namespaces say.
    let mut prepared = state
        .store()
        .prepare_query(&request)
        .map_err(|error| map_query_error(&policy, error))?;
    if let Some(origin) = origin {
        prepared.set_origin(origin);
    }
    // The query form decides which formats exist; an EXPLAIN is always JSON.
    let media_type = if explain == Explain::No {
        let (solutions, graph, media_type) = negotiate_formats(prepared.kind(), accept)?;
        prepared.set_formats(solutions, graph);
        media_type
    } else {
        prepared.media_type()
    };
    // The request's one run, opened by the store that runs it: the run draws on its envelope,
    // and so does an answer held whole.
    let run = state.store().open_run(&prepared);
    let memory = run.memory().clone();
    let cancellation = CancellationToken::new();
    let token = cancellation.clone();
    // The completeness goes with the answers, in a header: the store reports it on the
    // snapshot it reads before writing any answer, and the response starts after that.
    // Every reported status is sent, `complete` where no reasoning path can leave answers
    // out (the store's `None`), so a client never has to read an absent header as one;
    // a run that reported nothing sends none (SYN-72). Its text is kept with a cached
    // answer and sent again with it: the same status for every request of its key.
    use axum::http::HeaderValue;
    let status: std::sync::Arc<std::sync::Mutex<Option<HeaderValue>>> = Default::default();
    let slot = std::sync::Arc::clone(&status);
    let report = move |r: nrese_store::Claim, kept: Option<std::sync::Arc<str>>| {
        let made = kept.is_none().then(|| r.header());
        let text = kept.as_deref().or(made.as_deref()).unwrap_or_default();
        let value =
            HeaderValue::from_str(text).unwrap_or_else(|_| HeaderValue::from_static(r.as_str()));
        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(value);
        made
    };
    let mut response = stream_blocking(
        Pace::Total(deadline),
        cancellation,
        move || memory,
        reader,
        if explain == Explain::No {
            media_type
        } else {
            "application/json"
        },
        QUERY_TIMEOUT_MESSAGE,
        move |out| {
            // Held whole, a memory refusal is the hold's to tell (`ChannelWriter::refused`).
            let refused = |out: &ChannelWriter, error| {
                out.refused(error, |error| map_query_error(&policy, error))
            };
            if explain != Explain::No {
                // Nothing is held while it runs (its JSON is written after), so its refusal
                // is the query's own.
                let (body, completeness) = if explain == Explain::Plan {
                    let plan = run
                        .plan(&token)
                        .map_err(|error| map_query_error(&policy, error))?;
                    (plan_json(&plan), plan.completeness)
                } else {
                    let explanation = run
                        .explain(&token)
                        .map_err(|error| map_query_error(&policy, error))?;
                    (explanation_json(&explanation), explanation.completeness)
                };
                if let Some(completeness) = completeness {
                    report(completeness, None);
                }
                return serde_json::to_writer(out, &body)
                    .map_err(|error| ApiError::internal(error.to_string()));
            }
            match &pending {
                None => run.run_reporting(&token, &mut *out, report),
                Some(pending) => run.run_pending_reporting(pending, &token, &mut *out, report),
            }
            .map_err(|error| refused(out, error))
        },
    )
    .await?;
    // The run decided the announcement on what its reader reads before its first byte, which
    // `stream_blocking` waits for: the media type is the run's (its place among the headers kept).
    if response.status().is_success() && explain == Explain::No {
        let announcement = prepared.media_type();
        let parameters = announcement.find(';').map_or("", |i| &announcement[i..]);
        let media_type = HeaderValue::from_str(&format!("{media_type}{parameters}"))
            .map_err(|error| ApiError::internal(error.to_string()))?;
        response.headers_mut().insert(CONTENT_TYPE, media_type);
    }
    let reported = status.lock().unwrap_or_else(|p| p.into_inner()).take();
    if response.status().is_success()
        && let Some(value) = reported
    {
        let headers = response.headers_mut();
        headers.insert(COMPLETENESS, value);
        // Readable by a console on another origin too (CORS hides other response headers),
        // so an incomplete answer never shows as a complete one there; appended, so what a
        // proxy exposes besides stays exposed.
        headers.append(
            axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
            axum::http::HeaderValue::from_static(COMPLETENESS),
        );
    }
    Ok(response)
}

/// The header that says whether the answers are sound and complete, and why not
/// (docs/design/ql-rewriting.md §7).
pub const COMPLETENESS: &str = "nrese-completeness";

pub(crate) fn claim_header(claim: &nrese_store::Claim) -> axum::http::HeaderValue {
    use axum::http::HeaderValue;
    HeaderValue::from_str(&claim.header())
        .unwrap_or_else(|_| HeaderValue::from_static(claim.as_str()))
}

/// The JSON form of the claim also used for the header, with the bounds' counts and paths.
fn completeness_json(
    status: Option<&nrese_store::Claim>,
    decided_by: &[&'static str],
) -> serde_json::Value {
    let Some(c) = status else {
        return serde_json::Value::Null;
    };
    serde_json::json!({
        "status": c.as_str(),
        "regime": c.regime.map(|r| r.as_str()),
        "sound": c.sound,
        "complete": c.complete,
        "reasons": c
            .reasons
            .iter()
            .map(|reason| serde_json::json!({"source": reason.source, "text": reason.text}))
            .collect::<Vec<_>>(),
        "bounds": c.bounds.map(|b| serde_json::json!({
            "lower": b.lower,
            "upper": b.upper,
            "unresolved": b.unresolved,
        })),
        "decided_by": decided_by,
    })
}

/// The JSON form of an EXPLAIN: the executor, the rewrites that changed the query, totals,
/// and one object per operator in evaluation order (`depth` gives the nesting).
fn explanation_json(explanation: &nrese_store::Explanation) -> serde_json::Value {
    let steps: Vec<serde_json::Value> = explanation
        .steps
        .iter()
        .map(|step| {
            serde_json::json!({
                "depth": step.depth,
                "operator": step.operator,
                "detail": step.detail,
                "estimated_rows": step.estimated_rows,
                "rows": step.rows,
                "micros": step.micros,
                "cache": step.cache,
            })
        })
        .collect();
    serde_json::json!({
        "executor": explanation.executor,
        "rewrites": explanation.rewrites,
        "rows": explanation.rows,
        "micros": explanation.micros,
        "completeness": completeness_json(
            explanation.completeness.as_ref(),
            &explanation.decided_by,
        ),
        "candidates": explanation.candidates.map(|c| serde_json::json!({
            "proved": c.proved,
            "refuted": c.refuted,
            "refuted_by_labels": c.refuted_by_labels,
        })),
        "ql": ql_json(explanation.ql.as_ref()),
        "steps": steps,
    })
}

/// What the OWL 2 QL rewriting did and whether the answers are complete (`null` where it
/// doesn't apply).
fn ql_json(report: Option<&nrese_sparql::ql::QlReport<nrese_store::Claim>>) -> serde_json::Value {
    report.map_or(serde_json::Value::Null, |r| {
        serde_json::json!({
            "completeness": r.completeness.as_str(),
            "sound": r.completeness.sound,
            "complete": r.completeness.complete,
            "reasons": r
                .completeness
                .reasons
                .iter()
                .map(|reason| serde_json::json!({"source": reason.source, "text": reason.text}))
                .collect::<Vec<_>>(),
            "patterns": r.patterns,
            "witnesses": r.witnesses,
            "realised": r.realised,
            "branches": r.branches,
            "atoms": r.atoms,
            "limits": r.limits,
        })
    })
}

/// The JSON form of a plan before running: the rewrites that changed the query, and one
/// object per node from the top down (`depth` gives the nesting), each with its estimated
/// rows (`null` where unknown).
fn plan_json(planned: &nrese_store::PlannedQuery) -> serde_json::Value {
    let steps: Vec<serde_json::Value> = planned
        .steps
        .iter()
        .map(|step| {
            serde_json::json!({
                "depth": step.depth,
                "operator": step.operator,
                "detail": step.detail,
                "estimated_rows": step.estimated_rows,
            })
        })
        .collect();
    serde_json::json!({
        "executor": "native",
        "rewrites": planned.rewrites,
        "completeness": completeness_json(planned.completeness.as_ref(), &[]),
        "ql": ql_json(planned.ql.as_ref()),
        "steps": steps,
    })
}

/// Query errors caused by the request are 400s, a refusal by graph access a 403; a
/// cancelled evaluation is a timeout; anything else is the server's fault.
pub(crate) fn map_query_error(policy: &PolicyConfig, error: StoreError) -> ApiError {
    match error {
        // The policy deadline cancels a query, and so may an operator
        // (`DELETE /api/v1/repositories/{id}/queries/{query}`).
        StoreError::SparqlEvaluation(nrese_store::QueryEvaluationError::Cancelled) => {
            ApiError::timeout(
                "the query was stopped: it exceeded the policy timeout, or an operator cancelled it",
            )
        }
        // Other queries hold the memory this one asked for: it may succeed later.
        error if error.is_server_memory_limit() => server_memory_in_use(error),
        // The query needs more memory than the policy allows: the client's to change.
        error if error.is_memory_limit() => ApiError::payload_too_large(format!(
            "{error} (budgets.query_memory, NRESE_MAX_QUERY_MEMORY_BYTES)"
        )),
        // Graph access refused it: a read of every graph by a reader of some.
        error @ StoreError::Forbidden(_) => ApiError::forbidden(error.to_string()),
        StoreError::ExplanationNeedsEveryGraph => ApiError::ExplanationNeedsEveryGraph,
        // The query would build a triple term nested past the store's limit.
        error if error.is_term_too_deep() => {
            ApiError::bad_request(format!("{error} (rdf.max_triple_term_depth)"))
        }
        // No syntax error, so a problem document under every profile.
        error @ StoreError::Unwritable(_) => ApiError::bad_request(error.to_string()),
        error if error.is_request_error() => {
            policy.bad_request_for_sparql_parse_error(error.to_string())
        }
        // Exact answers asked for under owl2-dl, and the store can't prove them complete.
        StoreError::Incomplete(answer) => ApiError::IncompleteAnswer(answer),
        error @ StoreError::SparqlEvaluation(
            nrese_store::QueryEvaluationError::ScopedInferenceUnavailable(setting),
        ) => ApiError::NotImplemented(setting, error.to_string()),
        error => refused_or(error, ApiError::internal),
    }
}

/// The 503 of a read refused for the memory all queries share: it may succeed later.
fn server_memory_in_use(error: StoreError) -> ApiError {
    ApiError::out_of_memory(format!(
        "{error} (budgets.total_query_memory, NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES)"
    ))
}

/// A store error of a read (query, RDF4J, Graph Store), `otherwise` unless it is a refusal
/// until the store is rematerialised ([`StoreError::NotRematerialised`]): that is 503, with the
/// store's sentence and, on a primary, the administrator's route. A replica refuses that route
/// (`guard::enforce_admin_write`), so its answer adds nothing. A reader of some graphs whose
/// view had no room, told the class only (no limit), gets the 503 a query gets; a read past
/// its own memory limit, the 413 a query gets. A read the process's memory stopped is
/// answered as the stop ([`memory_stopped`]), never as `otherwise`.
pub(crate) fn refused_or(error: StoreError, otherwise: fn(String) -> ApiError) -> ApiError {
    if let Some(answer) = memory_stopped(&error).or_else(|| endpoint_failed(&error)) {
        return answer;
    }
    match error {
        StoreError::NotRematerialised { replica: false } => ApiError::unavailable(format!(
            "{error} (an administrator: POST /api/v1/repositories/{{id}}/reasoning/rematerialise)"
        )),
        error @ StoreError::NotRematerialised { .. } => ApiError::unavailable(error.to_string()),
        // A read replica's refusal of a local write: the server's role, not its fault.
        error if error.is_replica_write() => ApiError::conflict(error.to_string()),
        error @ StoreError::MemoryLimitWithoutAmounts { limit: None, .. } => {
            server_memory_in_use(error)
        }
        error if error.is_server_memory_limit() => server_memory_in_use(error),
        // A read's own memory limit, which only a statement read's replay of a transaction
        // has, where its answer is held whole (HTTP/1.0, a reader of every graph:
        // `result_stream`): the client's to change, as a query's is.
        error if error.is_memory_limit() && !error.is_server_memory_limit() => {
            ApiError::payload_too_large(format!(
                "{error} (budgets.query_memory, NRESE_MAX_QUERY_MEMORY_BYTES)"
            ))
        }
        // A budget's refusal because the process's memory couldn't be read: the server's
        // fault, never the client's (with or without its amounts).
        error if error.memory_refusal().is_some_and(|refused| refused.unread) => {
            ApiError::internal(error.to_string())
        }
        error => otherwise(error.to_string()),
    }
}

/// The answer where a `SERVICE` failed at its endpoint, in a query or an update's pattern: 502,
/// or 504 where it didn't answer in time. `None` for any other error.
pub(crate) fn endpoint_failed(error: &StoreError) -> Option<ApiError> {
    use nrese_store::QueryEvaluationError::{Service, ServiceTimedOut};
    let status = match error.evaluation()? {
        Service(_) => StatusCode::BAD_GATEWAY,
        ServiceTimedOut(_) => StatusCode::GATEWAY_TIMEOUT,
        _ => return None,
    };
    Some(ApiError::Endpoint(status, error.to_string()))
}

/// The answer to a request the process's memory stopped, wherever it met the stop (also
/// inside an update's pattern, [`StoreError::process_memory_stop`]): at the limit the server
/// is busy, with `Retry-After` and the limit's setting, and the same request may succeed
/// later; an unreadable memory is its fault. Neither is the client's. `None` for any other
/// error, a stop after an install among them ([`StoreError::Installed`]): so nothing of a
/// request answered here was applied.
pub(crate) fn memory_stopped(error: &StoreError) -> Option<ApiError> {
    Some(match error.process_memory_stop()? {
        stop @ StoreError::ProcessMemoryLimit { .. } => ApiError::Memory {
            detail: format!(
                "{stop}; nothing was applied (budgets.process_memory, NRESE_PROCESS_MEMORY_BYTES)"
            ),
            retry: true,
        },
        stop => ApiError::internal(format!("{stop}; nothing was applied")),
    })
}

pub async fn execute_update(
    state: AppState,
    operation: UpdateOperation,
    access: &crate::access::AccessView,
) -> Result<Response, ApiError> {
    state
        .policy()
        .enforce_update_bytes(operation.update.len())?;
    let mut request = SparqlUpdateRequest::new(operation.update);
    request.using_graphs = operation.using_graphs;
    request.using_named_graphs = operation.using_named_graphs;
    let memory = state.policy().limits.max_query_memory_bytes;
    request.memory_limit = (memory > 0).then_some(memory);
    let (_, headers) = mutation::run(
        &state,
        MutationCommand::Update(request),
        access,
        state.policy().timeouts.update,
        "update execution exceeded policy timeout",
    )
    .await?;
    Ok((StatusCode::NO_CONTENT, headers).into_response())
}

/// The formats for a query of `kind`, as the client's `Accept` header weights them; 406 if
/// it accepts none that the form has.
fn negotiate_formats(
    kind: QueryResultKind,
    accept: Option<&str>,
) -> Result<(SolutionsResultFormat, GraphResultFormat, &'static str), ApiError> {
    let (solutions, graph) = (SolutionsResultFormat::Json, GraphResultFormat::NTriples);
    Ok(match kind {
        QueryResultKind::Solutions | QueryResultKind::Boolean => {
            let (_, format) = negotiated(
                accept,
                if kind == QueryResultKind::Boolean {
                    BOOLEAN
                } else {
                    SOLUTIONS
                },
            )?;
            (format, graph, format.media_type())
        }
        QueryResultKind::Graph => {
            let (media_type, format) = negotiated(accept, GRAPHS)?;
            (solutions, format, media_type)
        }
    })
}

fn build_query_request(operation: QueryOperation) -> SparqlQueryRequest {
    let mut request = SparqlQueryRequest::new(
        operation.query,
        nrese_store::ReadScope::of(operation.access),
    );
    request.default_graphs = operation.default_graphs;
    request.named_graphs = operation.named_graphs;
    request.inference_scope_dataset = operation.inference_scope_dataset;
    // GraphDB's `infer=false`: explicit statements only.
    if operation.infer == Some(false) {
        request.read_model = Some(nrese_store::ReadModel::Asserted);
    }
    request.dl_answers = operation.dl_answers;
    request
}

#[cfg(test)]
mod tests {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use nrese_store::{GraphResultFormat, QueryResultKind, SolutionsResultFormat, StoreError};

    use super::{map_query_error, negotiate_formats, refused_or};
    use crate::error::ApiError;
    use crate::policy::PolicyConfig;

    /// A reader of some graphs refused for the memory all queries share, told the class only,
    /// gets 503 without `Retry-After`, as every memory refusal does, whether it queried or
    /// read a graph.
    #[test]
    fn a_readers_refusal_told_the_class_only_is_not_told_to_retry() {
        let class = |limit| StoreError::MemoryLimitWithoutAmounts {
            limit,
            shared: true,
        };
        let policy = PolicyConfig::default();
        for response in [
            map_query_error(&policy, class(Some(1 << 20))).into_response(),
            refused_or(class(None), ApiError::internal).into_response(),
        ] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers().get(header::RETRY_AFTER), None);
        }
    }

    #[test]
    fn the_query_form_decides_which_formats_are_negotiated() {
        let formats = |kind, accept| negotiate_formats(kind, accept).ok().map(|(s, g, _)| (s, g));
        assert_eq!(
            formats(
                QueryResultKind::Solutions,
                Some("text/csv,application/sparql-results+json;q=0.5")
            )
            .map(|(solutions, _)| solutions),
            Some(SolutionsResultFormat::Csv)
        );
        // An ASK has no CSV form: the next acceptable type is used, or none.
        assert_eq!(
            formats(
                QueryResultKind::Boolean,
                Some("text/csv,application/sparql-results+xml;q=0.5")
            )
            .map(|(solutions, _)| solutions),
            Some(SolutionsResultFormat::Xml)
        );
        assert_eq!(formats(QueryResultKind::Boolean, Some("text/csv")), None);
        assert_eq!(
            formats(
                QueryResultKind::Graph,
                Some("application/rdf+xml, application/n-triples;q=0.9")
            )
            .map(|(_, graph)| graph),
            Some(GraphResultFormat::RdfXml)
        );
        // A client that only takes result tables can't receive a graph.
        assert_eq!(
            formats(
                QueryResultKind::Graph,
                Some("application/sparql-results+json")
            ),
            None
        );
        assert_eq!(
            formats(QueryResultKind::Solutions, None),
            Some((SolutionsResultFormat::Json, GraphResultFormat::NTriples))
        );
    }

    /// Spec: a budget's refusal because the process's memory couldn't be read is the server's
    /// fault (500) on every read route, the Graph Store's too, whose fallback is the
    /// client's (400). With its amounts, and without them (as a reader of some graphs is
    /// told it: the store keeps `unread` and zeroes the amounts), shared or not.
    #[test]
    fn a_refusal_for_an_unread_memory_is_the_servers_fault_on_every_read_route() {
        let refusal = |limit, requested, shared| {
            StoreError::from(nrese_exec::BudgetExceeded {
                limit,
                requested,
                used: 0,
                shared,
                unread: true,
                for_held: false,
                rows: None,
            })
        };
        for shared in [false, true] {
            for error in [refusal(1 << 30, 4096, shared), refusal(0, 0, shared)] {
                let told = error.to_string();
                let answer = refused_or(error, ApiError::bad_request).into_response();
                assert_eq!(answer.status(), StatusCode::INTERNAL_SERVER_ERROR, "{told}");
            }
        }
    }
}
