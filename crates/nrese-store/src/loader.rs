use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::PathBuf;

use nrese_engine::Engine;
use nrese_rdf::GraphName;
use nrese_rdf_io::RdfFormat;
use sha2::{Digest, Sha256};
use tracing::info;

use crate::config::StoreConfig;
use crate::error::{StoreError, StoreResult};
use crate::rdf_io::{each_graph_quad_once, file_base_iri, file_format};
use crate::repairs::Repairs;

/// Loads the configured ontology file into the default graph, if one is configured. A
/// configured but missing file is an error. Idempotent: the file's own blank-node labels
/// are kept and its other nodes named the same each time, so loading it again after a restart
/// adds nothing. Skipped on a read replica, whose content comes from its primary.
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
    let format = file_format(&ontology_path)?;
    let base_iri = file_base_iri(&ontology_path)?;
    let mut file: Box<dyn Read> = Box::new(BufReader::new(File::open(&ontology_path)?));
    let mut key = Sha256::new().chain_update(format!("{base_iri} {} ", format.media_type()));
    // In these the nodes without a label are named from the key: where the file is, how it is read
    // and what it says. So in one store no two files share a name, nor a file before and after an
    // edit. The other formats' names need no key.
    if matches!(
        format,
        RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::N3 | RdfFormat::RdfXml
    ) {
        let mut content = Vec::new();
        file.read_to_end(&mut content)?;
        key.update(&content);
        file = Box::new(Cursor::new(content));
    }
    let digest = key.finalize();
    let key = u128::from_be_bytes(*digest.first_chunk().expect("a digest has 32 bytes"));
    // Each statement into the transaction as it is read, in one pass; committed only once
    // the file is read to its end. An error fails the store's opening, which drops this
    // engine with its dictionary: the terms a failed file interned go with it.
    let mut tx = engine.transaction();
    let repairs = Repairs::default();
    each_graph_quad_once(
        format,
        Some(&base_iri),
        file,
        GraphName::DefaultGraph,
        key,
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
