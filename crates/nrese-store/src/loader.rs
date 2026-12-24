use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use nrese_engine::Engine;
use nrese_rdf::GraphName;
use tracing::info;

use crate::config::StoreConfig;
use crate::error::{StoreError, StoreResult};
use crate::query::GraphResultFormat;
use crate::rdf_io::{BlankNodes, each_graph_quad_once, file_base_iri};
use crate::repairs::Repairs;

/// Loads the configured ontology file into the default graph, if one is configured. A
/// configured but missing file is an error. Idempotent: the file's own blank-node labels
/// are kept, so loading it again after a restart adds nothing. Skipped on a read replica,
/// whose content comes from its primary.
pub(crate) fn preload_ontology(
    engine: &Engine,
    config: &StoreConfig,
) -> StoreResult<Option<PathBuf>> {
    let Some(ontology_path) = config.ontology_path.clone() else {
        return Ok(None);
    };
    if config.replica {
        info!(
            ontology_path = %ontology_path.display(),
            "ontology preload skipped on a read replica: its content comes from its primary"
        );
        return Ok(None);
    }
    if !ontology_path.is_file() {
        return Err(StoreError::OntologyFileNotFound {
            path: ontology_path,
        });
    }
    // Each statement into the transaction as it is read, in one pass; committed only once
    // the file is read to its end. An error fails the store's opening, which drops this
    // engine with its dictionary: the terms a failed file interned go with it.
    let mut tx = engine.transaction();
    let repairs = Repairs::default();
    each_graph_quad_once(
        infer_ontology_format(&ontology_path)?,
        Some(&file_base_iri(&ontology_path)?),
        BufReader::new(File::open(&ontology_path)?),
        GraphName::DefaultGraph,
        BlankNodes::AsWritten,
        (&repairs, &ontology_path.display().to_string()),
        |quad| {
            // A term nested past the store's limit fails the opening.
            tx.try_insert(quad)?;
            Ok(())
        },
    )?;
    // A preload that adds statements drops the reasoning certificate before it publishes them,
    // as a bulk load does: an open that fails after this commit leaves none for data it never
    // described.
    if config.mode == crate::StoreMode::OnDisk
        && tx.asserted_identity_after() != tx.base().asserted_identity()
    {
        crate::metadata::remove(&config.data_dir.join(crate::service::REASONING_MARKER))?;
    }
    let summary = tx.commit()?;
    repairs.finish();
    info!(
        ontology_path = %ontology_path.display(),
        added = summary.inserted,
        "ontology preloaded into store"
    );

    Ok(Some(ontology_path))
}

fn infer_ontology_format(path: &Path) -> StoreResult<GraphResultFormat> {
    let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
        return Err(StoreError::Configuration(format!(
            "cannot infer ontology RDF format for {}",
            path.display()
        )));
    };

    GraphResultFormat::from_extension(extension).ok_or_else(|| {
        StoreError::Configuration(format!(
            "unsupported ontology RDF file extension '{}' for {}",
            extension,
            path.display()
        ))
    })
}
