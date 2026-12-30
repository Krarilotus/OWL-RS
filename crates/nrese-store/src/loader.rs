use std::fs::File;
use std::io::{self, BufReader, Read, Seek};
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

/// A reader that hashes what is read through it, where it has a digest.
struct Digesting<R>(R, Option<Sha256>);

impl<R: Read> Read for Digesting<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let read = self.0.read(out)?;
        if let Some(digest) = &mut self.1 {
            digest.update(&out[..read]);
        }
        Ok(read)
    }

    /// A file makes room for all of it at once here; the usual way would double a buffer.
    fn read_to_end(&mut self, out: &mut Vec<u8>) -> io::Result<usize> {
        let before = out.len();
        let read = self.0.read_to_end(out)?;
        if let Some(digest) = &mut self.1 {
            digest.update(&out[before..]);
        }
        Ok(read)
    }
}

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
    let mut file = File::open(&ontology_path)?;
    let mut key = Sha256::new().chain_update(format!("{base_iri} {} ", format.media_type()));
    // In these the nodes without a label are named from the key: where the file is, how it is read
    // and what it says. So in one store no two files share a name, nor a file before and after an
    // edit. The other formats' names need no key.
    let keyed = matches!(
        format,
        RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::N3 | RdfFormat::RdfXml
    );
    let again = keyed.then(|| key.clone());
    if keyed {
        // Read twice, not held: it can be a good part of what the store takes.
        io::copy(&mut BufReader::with_capacity(1 << 17, &file), &mut key)?;
        file.rewind()?;
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::BETWEEN_READINGS);
    }
    let mut file = Digesting(BufReader::new(file), again);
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
        &mut file,
        GraphName::DefaultGraph,
        key,
        (&repairs, &ontology_path.display().to_string()),
        |quad| {
            // A term nested past the store's limit fails the opening.
            tx.try_insert(quad)?;
            Ok(())
        },
    )?;
    // The names are made from what was read first: they are no names for anything else.
    if file.1.is_some_and(|again| again.finalize() != digest) {
        let what = format!("{} changed while it was read", ontology_path.display());
        return Err(io::Error::other(what).into());
    }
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

#[cfg(test)]
mod tests {
    use crate::service::hooks::BETWEEN_READINGS;

    /// Spec (docs/spec/02, blank nodes): a node's name comes from what its file says. A file
    /// that says something else by the time its statements are read fails the opening, and
    /// leaves nothing in the store: here one byte, in Turtle, and in RDF/XML far behind its end.
    #[test]
    fn a_file_that_changes_while_it_is_read_fails_the_opening() {
        let root = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"/>"#;
        let xml = format!("{root}{}<!--A-->", " ".repeat(1 << 18));
        for (name, before) in [
            ("o.ttl", "[] <http://e/p> \"A\" ."),
            ("o.rdf", xml.as_str()),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join(name);
            std::fs::write(&file, before).unwrap();
            let data = crate::StoreConfig::on_disk(temp.path().join("data"));
            let config = data.clone().with_ontology(&file);
            let after = before.replace('A', "B");
            let change = move || std::fs::write(&file, after).unwrap();
            BETWEEN_READINGS.set(Some(Box::new(change)));
            let Err(failed) = crate::StoreService::new(config) else {
                panic!("{name}: opened")
            };
            assert!(
                failed.to_string().contains("changed while"),
                "{name}: {failed}"
            );
            let store = crate::StoreService::new(data).unwrap();
            let all = crate::StatementPattern::default();
            let left = store.statements(&crate::ReadContext::all(), &all).unwrap();
            assert!(left.is_empty(), "{name}: {left:?}");
        }
    }
}
