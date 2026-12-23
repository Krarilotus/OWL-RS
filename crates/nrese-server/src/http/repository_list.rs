//! The repository list, one source for RDF4J's `GET /repositories` and GraphDB's
//! `GET /rest/repositories`: every repository of the catalogue, the default one first, the
//! open ones, then those that didn't open at start.

use crate::repositories::DEFAULT_REPOSITORY;
use crate::state::AppState;

/// One repository of the list. `readable` and `writable` describe the repository, not a
/// requester's rights.
pub(crate) struct Entry {
    pub id: String,
    pub title: String,
    /// It serves.
    pub readable: bool,
    /// It serves, and the server's posture takes updates.
    pub writable: bool,
}

/// Every repository of the catalogue.
pub(crate) fn entries(state: &AppState) -> Vec<Entry> {
    let writable = state.runtime_posture().sparql_update_enabled;
    let default_title = state.repositories().title(DEFAULT_REPOSITORY);
    // Those that didn't open at start are listed neither readable nor writable.
    std::iter::once((
        DEFAULT_REPOSITORY.to_owned(),
        Some(default_title.unwrap_or_else(|| "NRESE".to_owned())),
        state.default_unavailable().is_none(),
    ))
    .chain(
        state
            .repositories()
            .list()
            .into_iter()
            .map(|(id, title)| (id, title, true)),
    )
    .chain(
        state
            .repositories()
            .unavailable_list()
            .into_iter()
            .map(|(id, _, title)| (id, title, false)),
    )
    .map(|(id, title, open)| Entry {
        title: title.unwrap_or_else(|| format!("NRESE: {id}")),
        id,
        readable: open,
        writable: open && writable,
    })
    .collect()
}
