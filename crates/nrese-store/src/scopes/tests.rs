//! What a query's own dataset may rest on ([`of_dataset`]).

use super::*;
use crate::ReadScope;

/// Spec: `inference-scope=dataset` rests on the dataset's graphs the reader may read, under
/// every policy on inferences: one it can't read is never a premise.
#[test]
fn a_dataset_never_rests_on_a_graph_its_reader_cannot_read() {
    let asked = || {
        vec![
            "urn:g".to_owned(),
            "urn:hidden".to_owned(),
            "urn:g".to_owned(),
        ]
    };
    for (inferred, inferred_by_support) in [(true, true), (true, false), (false, false)] {
        let reader = ReadScope::Graphs(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                graphs: vec!["urn:g".to_owned()],
                default_graph: true,
                ..GraphPatterns::default()
            },
            inferred,
            inferred_by_support,
            ..GraphAccess::default()
        }));
        let premises = of_dataset(asked(), &reader).patterns;
        assert_eq!(
            premises.graphs,
            ["urn:g"],
            "{inferred} {inferred_by_support}"
        );
        assert!(!premises.default_graph, "only the graphs the query names");
    }
    let everyone = of_dataset(asked(), &ReadScope::All).patterns;
    assert_eq!(everyone.graphs, ["urn:g", "urn:hidden"]);
}
