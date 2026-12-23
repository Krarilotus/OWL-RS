//! The commands that read a store (`query`, `print-query`, `backup`) change nothing of one that
//! holds `"x"^^rdf:langString`, a literal RDF doesn't have: they answer as it is stored and say
//! on standard error how many such literals there are, and that opening the store for writing
//! converts them.

use std::path::Path;
use std::process::Command;

use nrese_engine::{Engine, EngineConfig, QuadPattern, ReadModel};
use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, NamedNodeRef, Quad};

fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("urn:{name}"))
}

/// `value` of a language datatype without its tag, as an earlier version stored it.
#[allow(clippy::disallowed_methods)]
fn untagged(value: &str, datatype: NamedNodeRef<'_>) -> Literal {
    Literal::new_typed_literal(value, Datatype::stored(datatype.into_owned()))
}

/// Asserts `quad` by its terms' ids, unchecked: how a store comes to hold what no way of writing
/// takes any more.
fn assert_by_id(tx: &mut nrese_engine::Transaction<'_>, quad: &Quad) -> bool {
    let encoded = nrese_engine::EncodedQuad {
        subject: tx.intern(quad.subject.as_ref().into()),
        predicate: tx.intern(quad.predicate.as_ref().into()),
        object: tx.intern(quad.object.as_ref()),
        graph: match &quad.graph_name {
            GraphName::NamedNode(graph) => tx.intern(graph.as_ref().into()),
            _ => nrese_engine::TermId::DEFAULT_GRAPH,
        },
    };
    tx.insert_encoded(encoded)
}

/// The store's revision and its statements, sorted.
fn held(data: &Path) -> Result<(u64, Vec<String>), Box<dyn std::error::Error>> {
    let engine = Engine::open(data, EngineConfig::default())?;
    let snapshot = engine.snapshot();
    let mut quads: Vec<String> = snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(|quad| snapshot.decode_quad(quad).expect("a statement").to_string())
        .collect();
    quads.sort_unstable();
    Ok((snapshot.revision(), quads))
}

/// Spec: over three statements with two such literals and one with a tagged string, each command
/// succeeds, says "2 literals", and leaves the store at its revision with its statements; the
/// query's answer is the stored literal.
#[test]
fn a_reading_command_counts_the_literals_and_changes_nothing()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    {
        let engine = Engine::open(&data, EngineConfig::default())?;
        let mut tx = engine.transaction();
        for (subject, object) in [
            ("s1", untagged("x", rdf::LANG_STRING)),
            ("s2", untagged("x", rdf::LANG_STRING)),
            ("s3", untagged("y", rdf::DIR_LANG_STRING)),
            ("s4", Literal::new_language_tagged_literal("x", "en")?),
        ] {
            let quad = Quad::new(iri(subject), iri("p"), object, GraphName::DefaultGraph);
            assert!(assert_by_id(&mut tx, &quad));
        }
        tx.commit()?;
    }
    let before = held(&data)?;
    let image = dir.path().join("image");
    let image = image.to_str().ok_or("a UTF-8 path")?;
    let select = "SELECT ?o WHERE { <urn:s1> <urn:p> ?o }";
    for arguments in [
        &["query", "--format", "tsv", select][..],
        &["print-query", select],
        &["backup", image],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nrese-server"))
            .current_dir(dir.path())
            .env_remove("RUST_LOG")
            .env("NO_COLOR", "1")
            .env("NRESE_STORE_MODE", "on-disk")
            .env("NRESE_DATA_DIR", &data)
            .env("NRESE_REASONING_MODE", "disabled")
            .args(arguments)
            .output()?;
        let (stdout, stderr) = (
            String::from_utf8(output.stdout)?,
            String::from_utf8(output.stderr)?,
        );
        assert!(output.status.success(), "{arguments:?}: {stderr}");
        assert_eq!(held(&data)?, before, "{arguments:?}");
        assert!(
            stderr.contains("2 literals of a form RDF doesn't have"),
            "{arguments:?}: {stderr}"
        );
        if arguments[0] == "query" {
            let expected = format!("?o\n\"x\"^^{}\n", rdf::LANG_STRING);
            assert_eq!(stdout, expected);
        }
    }
    Ok(())
}
