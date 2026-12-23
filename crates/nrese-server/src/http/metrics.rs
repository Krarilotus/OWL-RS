use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;
use crate::state::AppState;

/// The process's resident memory, where the OS tells (Linux).
fn resident_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

pub fn render(state: &AppState) -> Result<Response, ApiError> {
    let ready = if state.is_ready() { 1 } else { 0 };
    let stats = state
        .store()
        .stats()
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let cache = state.store().query_cache_stats();
    let mut body = format!(
        "# HELP nrese_ready Whether the server is ready.\n\
# TYPE nrese_ready gauge\n\
nrese_ready {ready}\n\
# HELP nrese_dataset_revision Current dataset revision.\n\
# TYPE nrese_dataset_revision gauge\n\
nrese_dataset_revision {}\n\
# HELP nrese_store_quads Number of quads in the active dataset.\n\
# TYPE nrese_store_quads gauge\n\
nrese_store_quads {}\n\
# HELP nrese_store_inferred Number of inferred statements (reasoner v2's inferred stack).\n\
# TYPE nrese_store_inferred gauge\n\
nrese_store_inferred {}\n\
# HELP nrese_store_named_graphs Number of named graphs in the active dataset.\n\
# TYPE nrese_store_named_graphs gauge\n\
nrese_store_named_graphs {}\n\
# HELP nrese_reasoner_mode_info Active reasoner mode metadata.\n\
# TYPE nrese_reasoner_mode_info gauge\n\
nrese_reasoner_mode_info{{mode=\"{}\",profile=\"{}\"}} 1\n\
# HELP nrese_store_mode_info Active store mode metadata.\n\
# TYPE nrese_store_mode_info gauge\n\
nrese_store_mode_info{{mode=\"{}\",durability=\"{}\"}} 1\n",
        state.store().current_revision(),
        stats.quad_count,
        stats.inferred_count,
        stats.named_graph_count,
        state.reasoner_mode_name(),
        state.reasoner_profile_name(),
        state.store_mode_name(),
        state.durability_name(),
    );
    body.push_str(
        "# HELP nrese_write_program_state Write program state (0 none, 1 building, 2 ready, 3 failed).\n\
# TYPE nrese_write_program_state gauge\n\
# HELP nrese_write_program_builds_total Write program build attempts by cause.\n\
# TYPE nrese_write_program_builds_total counter\n",
    );
    let repositories = state.repositories();
    let ids = std::iter::once(nrese_store::catalog::DEFAULT_REPOSITORY.to_owned())
        .chain(repositories.list().into_iter().map(|(id, _)| id));
    for id in ids {
        if let Some(repo) = repositories.get(&id) {
            let (phase, prepare, commit) = repo.pipeline.read().write_program_metrics();
            body.push_str(&format!(
                "nrese_write_program_state{{repository=\"{id}\"}} {phase}\n\
nrese_write_program_builds_total{{repository=\"{id}\",cause=\"prepare\"}} {prepare}\n\
nrese_write_program_builds_total{{repository=\"{id}\",cause=\"commit\"}} {commit}\n"
            ));
        }
    }
    let replication = state.replication();
    if replication.is_replica() {
        let status = replication.status(state.store().current_revision());
        body.push_str(&format!(
            "# HELP nrese_replication_lag_revisions Revisions this replica is behind its primary, as last seen.
# TYPE nrese_replication_lag_revisions gauge
nrese_replication_lag_revisions {}
# HELP nrese_replication_records_applied_total Records of the primary's log applied since start.
# TYPE nrese_replication_records_applied_total counter
nrese_replication_records_applied_total {}
# HELP nrese_replication_healthy Whether the last attempt to follow the primary succeeded and the replica still follows it.
# TYPE nrese_replication_healthy gauge
nrese_replication_healthy {}
",
            status.lag_revisions.unwrap_or(0),
            status.records_applied,
            u8::from(
                status.last_error.is_none()
                    && status.last_contact_unix.is_some()
                    && status.diverged.is_none()
            ),
        ));
    }
    body.push_str(&format!(
        "# HELP nrese_query_cache_hits_total Query parts answered from the result cache.
# TYPE nrese_query_cache_hits_total counter
nrese_query_cache_hits_total {}
# HELP nrese_query_cache_misses_total Query parts computed that could have been cached.
# TYPE nrese_query_cache_misses_total counter
nrese_query_cache_misses_total {}
# HELP nrese_query_cache_bytes Bytes held by the query result cache.
# TYPE nrese_query_cache_bytes gauge
nrese_query_cache_bytes {}
# HELP nrese_query_cache_entries Entries of the result cache: parts' id columns and answers' bytes.
# TYPE nrese_query_cache_entries gauge
nrese_query_cache_entries{{kind=\"parts\"}} {}
nrese_query_cache_entries{{kind=\"answers\"}} {}
# HELP nrese_sessions_open Client transactions open (idle ones until the next begin drops them).
# TYPE nrese_sessions_open gauge
nrese_sessions_open {}
# HELP nrese_queries_running Queries running now.
# TYPE nrese_queries_running gauge
nrese_queries_running {}
",
        cache.hits,
        cache.misses,
        cache.bytes,
        cache.entries - cache.answers,
        cache.answers,
        state.store().sessions().len(),
        state.store().running_queries().list().len(),
    ));
    if let Some((used, peak, limit)) = state.store().query_memory() {
        body.push_str(&format!(
            "# HELP nrese_query_memory_bytes What the running queries have reserved: their intermediate results plus what each took ahead and hasn't used yet (its credit, at most 64 KiB, and its operators' spare).
# TYPE nrese_query_memory_bytes gauge
nrese_query_memory_bytes {used}
# HELP nrese_query_memory_peak_bytes The most the running queries had reserved at once.
# TYPE nrese_query_memory_peak_bytes gauge
nrese_query_memory_peak_bytes {peak}
# HELP nrese_query_memory_limit_bytes The budget for all running queries together.
# TYPE nrese_query_memory_limit_bytes gauge
nrese_query_memory_limit_bytes {limit}
",
        ));
    }
    // Where the memory goes: the indexes and the dictionary, on the heap and mapped from
    // the checkpoint, and what the process holds resident.
    let engine = state.store().engine_stats();
    body.push_str(&format!(
        "# HELP nrese_index_runs Index runs of both stacks.
# TYPE nrese_index_runs gauge
nrese_index_runs {}
# HELP nrese_index_bytes Index data by where it lives: heap (with the quad-layout forms pending reads share), or mapped from the checkpoint.
# TYPE nrese_index_bytes gauge
nrese_index_bytes{{place=\"heap\"}} {}
nrese_index_bytes{{place=\"mapped\"}} {}
# HELP nrese_wal_bytes_since_checkpoint Bytes logged since the last checkpoint: what a restart replays.
# TYPE nrese_wal_bytes_since_checkpoint gauge
nrese_wal_bytes_since_checkpoint {}
# HELP nrese_compactions_total Merges of index runs since start.
# TYPE nrese_compactions_total counter
nrese_compactions_total {}
# HELP nrese_checkpoints_total Checkpoints written since start (a bulk load writes one).
# TYPE nrese_checkpoints_total counter
nrese_checkpoints_total {}
# HELP nrese_dictionary_terms Terms in the dictionary.
# TYPE nrese_dictionary_terms gauge
nrese_dictionary_terms {}
# HELP nrese_dictionary_bytes Dictionary data: the terms' text (heap and mapped), the heap's index, and all that is mapped from the checkpoint.
# TYPE nrese_dictionary_bytes gauge
nrese_dictionary_bytes{{part=\"text\"}} {}
nrese_dictionary_bytes{{part=\"heap_index\"}} {}
nrese_dictionary_bytes{{part=\"mapped\"}} {}
",
        engine.runs,
        engine.index_bytes,
        engine.index_mapped_bytes,
        engine.wal_bytes_since_checkpoint,
        engine.compactions,
        engine.checkpoints,
        engine.dictionary.terms,
        engine.dictionary.arena_bytes,
        engine.dictionary.index_bytes,
        engine.dictionary.mapped_bytes,
    ));
    body.push_str(&format!(
        "# HELP nrese_text_index_terms Terms the full-text indexes cover (none until a query searches text).
# TYPE nrese_text_index_terms gauge
nrese_text_index_terms {}
",
        engine.dictionary.text_covered
    ));
    // What the allocator holds for the process (mimalloc's committed memory), and, in
    // builds that count every allocation (`--cfg alloc_profile`), what the program holds.
    let mut committed = 0usize;
    // SAFETY: every out-parameter is null but `committed`, a valid, writable usize.
    unsafe {
        libmimalloc_sys::mi_process_info(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut committed,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
    body.push_str(&format!(
        "# HELP nrese_allocator_bytes What the allocator holds: committed (mimalloc's); live (allocated and not freed) and peak (the most live at once since the start), only in builds with `--cfg alloc_profile`, else 0.
# TYPE nrese_allocator_bytes gauge
nrese_allocator_bytes{{kind=\"committed\"}} {committed}
nrese_allocator_bytes{{kind=\"live\"}} {}
nrese_allocator_bytes{{kind=\"peak\"}} {}
",
        nrese_exec::heap::live(),
        nrese_exec::heap::peak()
    ));
    if let Some(resident) = resident_bytes() {
        body.push_str(&format!(
            "# HELP nrese_process_resident_bytes Memory the process holds resident (file-backed pages included).
# TYPE nrese_process_resident_bytes gauge
nrese_process_resident_bytes {resident}
"
        ));
    }
    let support = state.store().support_statistics();
    body.push_str(&format!(
        "# HELP nrese_vector_index_bytes The vector index: vectors and their graphs.
# TYPE nrese_vector_index_bytes gauge
nrese_vector_index_bytes {}
# HELP nrese_derived_indexes_loaded_total Derived indexes read from their files since start.
# TYPE nrese_derived_indexes_loaded_total counter
nrese_derived_indexes_loaded_total {}
# HELP nrese_support_sets_total Support graph sets (inferred = \"supported\") computed afresh or updated for a commit.
# TYPE nrese_support_sets_total counter
nrese_support_sets_total{{how=\"computed\"}} {}
nrese_support_sets_total{{how=\"updated\"}} {}
# HELP nrese_support_views_total Readers' views built: all, from the reader's earlier one, and those that asked the reader's closure about statements past reasoner.support_sets.
# TYPE nrese_support_views_total counter
nrese_support_views_total{{how=\"built\"}} {}
nrese_support_views_total{{how=\"patched\"}} {}
nrese_support_views_total{{how=\"closure\"}} {}
# HELP nrese_support_seconds_total Time spent on support graph sets and views.
# TYPE nrese_support_seconds_total counter
nrese_support_seconds_total{{phase=\"compute\"}} {}
nrese_support_seconds_total{{phase=\"update\"}} {}
nrese_support_seconds_total{{phase=\"view\"}} {}
",
        engine.dictionary.vector_bytes,
        engine.dictionary.derived_loaded,
        support.computed,
        support.updated,
        support.views,
        support.patched,
        support.closures,
        support.computing_us as f64 / 1e6,
        support.updating_us as f64 / 1e6,
        support.viewing_us as f64 / 1e6,
    ));
    state.request_metrics().render(&mut body);

    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use crate::ai::AiSuggestionService;
    use axum::body::to_bytes;
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    use nrese_store::{
        MutationCommand, MutationTicket, Requester, SparqlUpdateRequest, StoreConfig, StoreService,
    };

    use crate::policy::PolicyConfig;
    use crate::state::AppState;

    use super::render;

    /// Spec: http-api.md, the table of `/metrics`: each metric has the value of the store it
    /// describes. RDFS holds nothing of an empty store, so its first commit is revision 1. It
    /// asserts three statements, one of them in a named graph, and rdfs9 infers one: `alice` is
    /// a `Parent`.
    #[tokio::test]
    async fn metrics_have_the_values_of_the_store_they_describe() {
        let store = StoreService::new(StoreConfig::in_memory()).expect("store should initialize");
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Rdfs));
        let state = AppState::new(
            store,
            reasoner,
            PolicyConfig::default(),
            AiSuggestionService::disabled(),
            crate::runtime_posture::DeploymentPosture::OpenWorkbench,
        );
        state.mark_ready();
        let update = "PREFIX : <http://example.com/> INSERT DATA { \
             :Child <http://www.w3.org/2000/01/rdf-schema#subClassOf> :Parent . \
             :alice a :Child . GRAPH :g { :alice :knows :bob } }";
        state
            .pipeline()
            .apply(
                MutationCommand::Update(SparqlUpdateRequest::new(update)),
                &Requester::all(),
                &MutationTicket::new(),
            )
            .expect("the commit");

        let response = render(&state).expect("metrics should render");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body should read");
        let text = String::from_utf8(body.to_vec()).expect("metrics should be utf-8");

        let value = |metric: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(metric)?.strip_prefix(' '))
        };
        for (metric, expected) in [
            ("nrese_ready", "1"),
            ("nrese_dataset_revision", "1"),
            ("nrese_store_quads", "3"),
            ("nrese_store_inferred", "1"),
            ("nrese_store_named_graphs", "1"),
            // No query has run, and an in-memory store maps no checkpoint.
            ("nrese_query_cache_hits_total", "0"),
            (r#"nrese_index_bytes{place="mapped"}"#, "0"),
            (
                r#"nrese_http_responses_total{kind="query",status="2xx"}"#,
                "0",
            ),
        ] {
            assert_eq!(value(metric), Some(expected), "{metric}");
        }
        // The mode is one of the labels, wherever it stands.
        for (metric, mode) in [
            ("nrese_reasoner_mode_info{", r#"mode="rdfs""#),
            ("nrese_store_mode_info{", r#"mode="in-memory""#),
        ] {
            let (labels, sample) = text
                .lines()
                .find_map(|line| line.strip_prefix(metric)?.split_once("} "))
                .expect(metric);
            assert!(labels.split(',').any(|label| label == mode), "{labels}");
            assert_eq!(sample, "1", "{metric}");
        }
        // The eight terms the update names, beside the store's own vocabulary.
        let terms: u64 = value("nrese_dictionary_terms").unwrap().parse().unwrap();
        assert!(terms >= 8, "{terms} terms");
    }
}
