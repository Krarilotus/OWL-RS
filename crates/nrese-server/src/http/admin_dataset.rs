use axum::Json;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use nrese_store::{
    DatasetBackupFormat, DatasetRestoreRequest, MutationCommand, MutationCommitReport, StoreError,
};

use crate::error::ApiError;
use crate::http::media::{header_value_str, media_type_matches};
use crate::http::mutation;
use crate::http::request_metrics::BackupKind;
use crate::http::responses::build_admin_restore_response;
use crate::http::result_stream::{Pace, Reader, read_envelope, stream_blocking};
use crate::state::AppState;

const BACKUP_FORMAT_HEADER: &str = "x-nrese-backup-format";
const SOURCE_REVISION_HEADER: &str = "x-nrese-source-revision";
const QUAD_COUNT_HEADER: &str = "x-nrese-quad-count";
/// A trailer of the export: its SHA-256, as its closing comment holds it.
const CHECKSUM_HEADER: &str = "x-nrese-checksum-sha256";

/// The N-Quads export of every asserted statement, streamed as it is read: a whole store in
/// constant memory, for as long as the client keeps reading (over HTTP/1.0 held whole, within
/// `budgets.query_memory`: `result_stream`). Its revision and statement
/// count go in the headers; its SHA-256 closes the body as a comment
/// (`# nrese-sha256 <hex>`) and follows it as the trailer [`CHECKSUM_HEADER`], announced in
/// `Trailer` (HTTP/1.1 clients send `TE: trailers` to receive it).
pub async fn backup(state: AppState) -> Result<Response, ApiError> {
    state.ensure_serving()?;
    // Administrators only (the caller's guard): every graph.
    let export = state
        .store()
        .dataset_export(&nrese_store::ReadScope::All, DatasetBackupFormat::NQuads)
        .map_err(map_backup_error)?;
    let (revision, quads) = (export.source_revision, export.quad_count);
    let cancellation = nrese_store::CancellationToken::new();
    let token = cancellation.clone();
    let metrics = state.clone();
    let started = std::time::Instant::now();
    let mut response = stream_blocking(
        Pace::stalled_after(state.policy().timeouts.graph_read),
        cancellation,
        read_envelope(&state),
        Reader::Every,
        "application/n-quads",
        "the export's client stopped reading (timeouts.graph_read)",
        move |out| {
            let mut counted = Counting(&mut *out, 0);
            let written = export.write(&token, &mut counted);
            let bytes = counted.1;
            metrics.request_metrics().record_backup(
                BackupKind::Dump,
                written.as_ref().ok().map(|_| bytes),
                started.elapsed(),
            );
            let checksum = written.map_err(map_backup_error)?;
            let mut trailers = HeaderMap::new();
            insert_header(&mut trailers, CHECKSUM_HEADER, &checksum)?;
            out.trailers(trailers);
            Ok(())
        },
    )
    .await?;
    let headers = response.headers_mut();
    insert_header(headers, BACKUP_FORMAT_HEADER, "n-quads")?;
    insert_header(headers, SOURCE_REVISION_HEADER, &revision.to_string())?;
    insert_header(headers, QUAD_COUNT_HEADER, &quads.to_string())?;
    headers.insert(header::TRAILER, HeaderValue::from_static(CHECKSUM_HEADER));
    Ok(response)
}

/// A writer that counts the bytes it passes on.
struct Counting<W>(W, u64);

impl<W: std::io::Write> std::io::Write for Counting<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.0.write(bytes)?;
        self.1 += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

pub async fn restore(
    state: AppState,
    headers: HeaderMap,
    body: Bytes,
    rights: Option<nrese_store::access::RightsCheck>,
) -> Result<Response, ApiError> {
    state.ensure_serving()?;
    let format = parse_restore_format(headers.get(header::CONTENT_TYPE))?;
    let request = DatasetRestoreRequest {
        format,
        payload: body.to_vec(),
    };

    let started = std::time::Instant::now();
    let result = mutation::run(
        &state,
        MutationCommand::Restore(request),
        // Administrators only (the caller's guard, checked where it publishes): every graph.
        &crate::access::AccessView {
            rights: rights.map(nrese_store::access::RightsCheck::administering),
            ..crate::access::AccessView::unrestricted()
        },
        state.policy().timeouts.update,
        "dataset restore exceeded policy timeout",
    )
    .await;
    state.request_metrics().record_backup(
        BackupKind::Restore,
        result.as_ref().ok().map(|_| body.len() as u64),
        started.elapsed(),
    );
    let (report, headers) = result?;
    let report = match report {
        MutationCommitReport::Restore(report) => report,
        other => {
            return Err(ApiError::internal(format!(
                "unexpected restore result: {other:?}"
            )));
        }
    };

    Ok((
        StatusCode::OK,
        headers,
        Json(build_admin_restore_response(&report)),
    )
        .into_response())
}

/// An image backup of repository `repository`'s latest snapshot into `backups/` of the
/// default repository's data directory (`<seconds since 1970>`, or `<id>-<seconds>` for
/// another repository), while writers go on; answers its manifest and directory, or that there is no
/// such repository where it is removed meanwhile.
pub async fn image_backup(state: AppState, repository: &str) -> Result<Response, ApiError> {
    state.ensure_serving()?;
    let holder = state.store();
    let backups = holder.config().data_dir.join("backups");
    let store = state.for_repository(repository)?.store();
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let name = match repository {
        crate::repositories::DEFAULT_REPOSITORY => seconds.to_string(),
        other => format!("{other}-{seconds}"),
    };
    let started = std::time::Instant::now();
    #[cfg(test)]
    let tests::Stops([before_claim, claimed]) = tests::STOPS.take();
    let written = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        before_claim();
        let dir = (holder.make_dir(&backups))
            .and_then(|()| claim_backup_dir(&backups, &name))
            .map_err(|error| ApiError::internal(format!("{}: {error}", backups.display())))?;
        #[cfg(test)]
        claimed();
        let manifest = store.backup_image(&dir).map_err(map_backup_error)?;
        Ok::<_, ApiError>((dir, manifest))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))
    .and_then(|result| result)
    .map_err(|error| match state.for_repository(repository) {
        Ok(_) => error,
        Err(gone) => {
            tracing::warn!(%repository, %error, "an image backup failed, and its repository is gone or unavailable");
            gone
        }
    });
    let (dir, manifest) = match written {
        Ok((dir, manifest)) => (Some(dir), Ok(manifest)),
        Err(error) => (None, Err(error)),
    };
    state.request_metrics().record_backup(
        BackupKind::Image,
        manifest.as_ref().ok().map(|manifest| manifest.bytes),
        started.elapsed(),
    );
    let manifest = manifest?;
    let dir = dir.unwrap_or_default();
    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "directory": dir.display().to_string(),
            "manifest": manifest,
        })),
    )
        .into_response())
}

/// A new, empty directory for a backup in `backups`: `name`, or `name-1`, `name-2`, … where
/// it is taken (two backups within a second; creating the directory claims it, so
/// concurrent backups can't share one).
fn claim_backup_dir(backups: &std::path::Path, name: &str) -> std::io::Result<std::path::PathBuf> {
    for n in 0u32.. {
        let dir = if n == 0 {
            backups.join(name)
        } else {
            backups.join(format!("{name}-{n}"))
        };
        // Durably named, as `backups` is (DUR-3): made elsewhere, the image backup's placement
        // would take it for one provisioned beforehand.
        match nrese_store::place::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && n < 10_000 => {}
            Err(error) => return Err(error),
        }
    }
    unreachable!("the loop returns")
}

fn parse_restore_format(
    content_type: Option<&HeaderValue>,
) -> Result<DatasetBackupFormat, ApiError> {
    let Some(content_type) = header_value_str(content_type) else {
        return Err(ApiError::bad_request(
            "restore content type must be application/n-quads",
        ));
    };

    if media_type_matches(Some(content_type), "application/n-quads") {
        Ok(DatasetBackupFormat::NQuads)
    } else {
        Err(ApiError::bad_request(format!(
            "unsupported restore content type: {content_type}"
        )))
    }
}

fn map_backup_error(error: StoreError) -> ApiError {
    ApiError::internal(error.to_string())
}

fn insert_header(
    headers: &mut axum::http::HeaderMap,
    name: &'static str,
    value: &str,
) -> Result<(), ApiError> {
    let header_name = HeaderName::from_static(name);
    let header_value =
        HeaderValue::from_str(value).map_err(|error| ApiError::internal(error.to_string()))?;
    headers.insert(header_name, header_value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use nrese_store::DatasetBackupFormat;

    use super::parse_restore_format;
    use crate::repositories::CatalogError;
    use crate::repository_config::RepositorySettings;
    use crate::state::AppState;

    pub(super) type Stop = Box<dyn FnOnce() + Send>;

    thread_local! {
        /// What the next image request of this thread runs before it makes the backup's directory,
        /// and before it writes there.
        pub(super) static STOPS: std::cell::Cell<Stops> = std::cell::Cell::default();
    }

    pub(super) struct Stops(pub(super) [Stop; 2]);

    impl Default for Stops {
        fn default() -> Self {
            Self([Box::new(|| ()), Box::new(|| ())])
        }
    }

    /// The state of a started server over `config`, without reasoning.
    fn serving(config: nrese_store::StoreConfig) -> AppState {
        let state = AppState::new(
            nrese_store::StoreService::new(config).expect("the store opens"),
            nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
            crate::policy::PolicyConfig::default(),
            crate::ai::AiSuggestionService::disabled(),
            crate::runtime_posture::DeploymentPosture::OpenWorkbench,
        );
        state.mark_ready();
        state
    }

    /// The status and body of an image request for `films`, which has found the repository.
    async fn image_of_films(state: &AppState) -> (axum::http::StatusCode, String) {
        use axum::response::IntoResponse as _;
        let films = state.for_repository("films").expect("films");
        let answer = super::image_backup(films, "films").await.into_response();
        let status = answer.status();
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
        let body = body.expect("a body").to_vec();
        (status, String::from_utf8(body).expect("UTF-8"))
    }

    /// Spec (`docs/ops/http-api.md`): a repository that was removed is gone. A DELETE answered while
    /// an image of it is under way, before the image's directory is made or before the image
    /// is written there, removes it for good: no directory of its name is left, the next start knows
    /// none, and the image request is told that there is no such repository. Until the request
    /// ends, no repository of that name can be made, which the old image would go to. On Windows
    /// the open store keeps the directory until the next start removes it, so there the image is
    /// written and goes with it.
    #[tokio::test]
    async fn a_repository_removed_during_its_image_stays_removed() {
        let mut wrong = Vec::new();
        for (at, stop) in ["before its directory", "before it is written"]
            .into_iter()
            .enumerate()
        {
            let dir = tempfile::tempdir().expect("dir");
            let config = || nrese_store::StoreConfig::on_disk(dir.path());
            let place = dir.path().join("repositories").join("films");
            {
                let state = serving(config());
                let settings = RepositorySettings::default;
                (state.repositories().create("films", settings())).expect("created");
                let removing = state.clone();
                let (made, again) = std::sync::mpsc::channel();
                let mut stops = Stops::default();
                stops.0[at] = Box::new(move || {
                    let catalog = removing.repositories();
                    catalog.delete("films").expect("removed");
                    let again = catalog.create("films", settings());
                    made.send(again).expect("the test waits");
                });
                STOPS.set(stops);
                let (status, body) = image_of_films(&state).await;
                let again = again.try_recv();
                if !matches!(again, Ok(Err(CatalogError::Conflict(_)))) {
                    wrong.push(format!("{stop}: made again meanwhile: {again:?}"));
                }
                let gone = status == 404 && body.contains("no repository 'films'");
                if !gone && !cfg!(windows) {
                    wrong.push(format!("{stop}: answered {status}: {body}"));
                }
                if place.exists() && !cfg!(windows) {
                    wrong.push(format!("{stop}: its directory is there"));
                }
            }
            let state = serving(config());
            if state.for_repository("films").is_ok() {
                wrong.push(format!("{stop}: the next start serves it"));
            }
            if place.exists() {
                wrong.push(format!("{stop}: its directory is there after the start"));
            }
            let again = (state.repositories()).create("films", RepositorySettings::default());
            if let Err(error) = again {
                wrong.push(format!("{stop}: it can't be made again: {error}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (`docs/ops/backups.md`): an image goes into `backups/` of the repository's directory. A
    /// server in memory has none, so the image makes its data directory.
    #[tokio::test]
    async fn an_image_of_a_store_in_memory_makes_its_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let state = serving(nrese_store::StoreConfig {
            data_dir: dir.path().join("a/data"),
            ..nrese_store::StoreConfig::in_memory()
        });
        (state
            .repositories()
            .create("films", RepositorySettings::default()))
        .expect("created");
        let (status, body) = image_of_films(&state).await;
        assert_eq!(status, 200, "{body}");
        let answer: serde_json::Value = serde_json::from_str(&body).expect("JSON");
        let made = std::path::Path::new(answer["directory"].as_str().expect("a directory"));
        assert!(made.starts_with(dir.path()), "{body}");
        nrese_store::read_manifest(made).expect("its manifest");
    }

    /// A backup's directory is durably named: in
    /// `sealed/backups`, where `sealed/backups` exists but can't be opened (mode 0o311), so its
    /// sync, which must name the new directory, fails, the claim must refuse. Before the fix it
    /// made the directory, and the image backup's placement then took it for one provisioned
    /// beforehand. Guards: in a readable directory it claims `name`, then `name-1` beside it.
    /// Unix only (permissions); as root, where the mode doesn't keep the directory closed, the
    /// first row isn't checked.
    #[cfg(unix)]
    #[test]
    fn a_backup_directory_is_claimed_only_where_its_name_can_be_durable() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().unwrap();
        let mut wrong = Vec::new();
        let sealed = base.path().join("sealed");
        std::fs::create_dir_all(&sealed).unwrap();
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o311)).unwrap();
        if std::fs::read_dir(&sealed).is_ok() {
            eprintln!("row sealed: not checked (the directory opens: root?)");
        } else {
            let claimed = super::claim_backup_dir(&sealed, "image");
            eprintln!(
                "row sealed: {}",
                if claimed.is_err() { "ok" } else { "FAILED" }
            );
            if let Ok(claimed) = claimed {
                wrong.push(format!(
                    "claimed under a directory whose sync fails: {claimed:?}"
                ));
            }
        }
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();
        let open = base.path().join("open");
        std::fs::create_dir(&open).unwrap();
        let first = super::claim_backup_dir(&open, "image");
        let second = super::claim_backup_dir(&open, "image");
        let ok = first.as_ref().is_ok_and(|dir| dir == &open.join("image"))
            && second
                .as_ref()
                .is_ok_and(|dir| dir == &open.join("image-1"));
        eprintln!("row open (guard): {}", if ok { "ok" } else { "FAILED" });
        if !ok {
            wrong.push(format!("guard: claims {first:?}, {second:?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn restore_format_accepts_parameterized_nquads_content_type() {
        let value = HeaderValue::from_static("application/n-quads; charset=utf-8");
        let format = parse_restore_format(Some(&value)).expect("format should parse");
        assert_eq!(format, DatasetBackupFormat::NQuads);
    }
}
