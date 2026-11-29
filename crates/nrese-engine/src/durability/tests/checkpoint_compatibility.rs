use std::path::Path;

use super::super::fault;
use super::{commit, config, quad};
use crate::{BulkMode, EncodedTriple, Engine, TermId};

const CASES: [&str; 5] = [
    "built-heap",
    "built-mapped",
    "streamed",
    "spilled",
    "rebuild",
];

fn each_image(mut check: impl FnMut(&str, &Path)) {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config();
        config.durability.map_checkpoints = case != "built-heap";
        if case == "spilled" {
            config.durability.bulk_load_memory = Some(1);
        }
        let engine = Engine::open(dir.path(), config).unwrap();
        fault::CLOCK.set(Some(10));
        commit(&engine, 1).unwrap();
        fault::CLOCK.set(Some(20));
        let summary = if case == "rebuild" {
            let q = engine.snapshot().lookup_quad(quad(1).as_ref()).unwrap();
            engine
                .rematerialisation()
                .finish(vec![EncodedTriple {
                    subject: q.subject,
                    predicate: q.predicate,
                    object: TermId::inline_integer(9876).unwrap(),
                }])
                .unwrap()
        } else {
            let mode = if case.starts_with("built") {
                BulkMode::Append
            } else {
                BulkMode::Replace
            };
            let load = engine.bulk_load(mode);
            let mut named = quad(11);
            named.graph_name = nrese_rdf::GraphName::NamedNode(
                nrese_rdf::NamedNode::new_unchecked("http://example.com/graph"),
            );
            load.add(&[quad(10), named]);
            load.finish().unwrap()
        };
        fault::CLOCK.set(None);
        assert_eq!(summary.revision, 2);
        check(
            case,
            &dir.path().join("checkpoint-00000000000000000002.nck"),
        );
    }
}

/// Spec: unchained publication writes the same image as the prior checkpoint
/// writer for the fixed inputs and clock. The fixtures came from the prior
/// writer's public load and rebuild routes.
#[test]
fn prepared_publications_match_base_images() {
    each_image(|case, image| {
        let expected: &[u8] = match case {
            "built-heap" => include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/checkpoint-format-12-built-heap.nck"
            )),
            "built-mapped" => include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/checkpoint-format-12-built-mapped.nck"
            )),
            "streamed" => include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/checkpoint-format-12-streamed.nck"
            )),
            "spilled" => include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/checkpoint-format-12-spilled.nck"
            )),
            "rebuild" => include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/checkpoint-format-12-rebuild.nck"
            )),
            _ => unreachable!(),
        };
        let actual = std::fs::read(image).unwrap();
        assert!(
            actual == expected,
            "{case}: checkpoint bytes differ from the base fixture"
        );
    });
}
