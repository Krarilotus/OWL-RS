//! Whether the dataset a request reads by leaves out the store's default graph
//! ([`super::omits_store_default_graph`]): the protocol's dataset over the query's own, and the
//! default graph named by its own name or by another store's.

use nrese_engine::{EncodedQuad, Engine, EngineConfig, QuadPattern, ReadModel, TermId};
use nrese_rdf::{GraphName, NamedNode, Quad};
use nrese_sparql_syntax::algebra::QueryDataset;

use super::omits_store_default_graph as omits;
use super::{DefaultGraph, GraphAccess, GraphSet, ReadableGraphs, ResolvedDataset};
use crate::GraphPatterns;
use crate::compat::JENA_DEFAULT_GRAPH;
use crate::results::QueryDatasetSpecification;

const G2: &str = "urn:ex:g2";

fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(name)
}

/// A query's own dataset: `FROM` each of `default`, `FROM NAMED` each of `named`.
fn from(default: &[&str], named: Option<&[&str]>) -> QueryDataset {
    QueryDataset {
        default: default.iter().map(|name| iri(name)).collect(),
        named: named.map(|named| named.iter().map(|name| iri(name)).collect()),
    }
}

/// A protocol dataset whose default graph is the merge of `default`.
fn protocol(default: Vec<GraphName>) -> QueryDatasetSpecification {
    let mut specification = QueryDatasetSpecification::new();
    specification.set_default_graph(default);
    specification
}

/// Spec: a request that names no dataset reads the store's, its default graph included.
#[test]
fn no_dataset_keeps_the_default_graph() {
    assert!(!omits(None, None));
}

/// Spec: without a protocol dataset the query's own decides: `FROM` named graphs alone, or
/// `FROM NAMED` alone (an empty default graph), leave the store's default graph out; naming it
/// by another store's name for it keeps it.
#[test]
fn the_querys_dataset_decides_without_a_protocol_one() {
    assert!(omits(None, Some(&from(&[G2], None))));
    assert!(omits(None, Some(&from(&[], Some(&[G2])))));
    assert!(!omits(None, Some(&from(&[G2, JENA_DEFAULT_GRAPH], None))));
}

/// Spec: the protocol's dataset takes precedence over the query's own, either way.
#[test]
fn the_protocol_dataset_takes_precedence_over_the_querys() {
    let only_g2 = protocol(vec![GraphName::NamedNode(iri(G2))]);
    assert!(omits(
        Some(&only_g2),
        Some(&from(&[JENA_DEFAULT_GRAPH], None))
    ));
    let with_default = protocol(vec![GraphName::NamedNode(iri(G2)), GraphName::DefaultGraph]);
    assert!(!omits(Some(&with_default), Some(&from(&[G2], None))));
}

/// Spec: a default graph merged from every graph but some leaves the store's default graph
/// out only where it is one of those.
#[test]
fn a_default_graph_of_every_graph_but_some_leaves_out_only_those() {
    let mut excluding = QueryDatasetSpecification::new();
    excluding.set_default_graph_excluding(vec![GraphName::DefaultGraph]);
    assert!(omits(Some(&excluding), None));
    excluding.set_default_graph_excluding(vec![GraphName::NamedNode(iri(G2))]);
    assert!(!omits(Some(&excluding), None));
}

/// Spec: a dataset with the scoped inferred layer has inferred statements of its own: it
/// leaves none out. The layer comes with a list of graphs only: a default graph of every graph
/// but the store's default graph leaves it out, scoped or not.
#[test]
fn a_dataset_of_scoped_inference_leaves_out_no_inferred_statements() {
    let mut scoped = protocol(vec![GraphName::NamedNode(iri(G2))]);
    scoped.include_scoped_inference();
    assert!(!omits(Some(&scoped), None));
    let mut excluding = QueryDatasetSpecification::new();
    excluding.include_scoped_inference();
    excluding.set_default_graph_excluding(vec![GraphName::DefaultGraph]);
    assert!(omits(Some(&excluding), None));
}

/// Whether the default graph `resolve` gives reads the store's inferred statements: the
/// store's default graph, a merge holding it, or the scoped inferred layer.
fn reads_inferred(resolved: &ResolvedDataset) -> bool {
    match &resolved.default {
        DefaultGraph::Store | DefaultGraph::Merge(None | Some(GraphSet::Scoped(_))) => true,
        DefaultGraph::Graph(_) | DefaultGraph::Empty => false,
        DefaultGraph::Merge(Some(GraphSet::Only(ids))) => ids.contains(&TermId::DEFAULT_GRAPH),
        DefaultGraph::Merge(Some(GraphSet::AllBut(ids))) => !ids.contains(&TermId::DEFAULT_GRAPH),
    }
}

/// Spec: for each dataset, the store's default graph is left out exactly where the default
/// graph [`ResolvedDataset::resolve`] builds for it reads no inferred statement.
#[test]
fn it_says_what_resolve_reads() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let g2 = GraphName::NamedNode(iri(G2));
    tx.insert(
        Quad::new(
            iri("urn:ex:a"),
            iri("urn:ex:p"),
            iri("urn:ex:b"),
            g2.clone(),
        )
        .as_ref(),
    );
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let excluding = |graphs: Vec<GraphName>, scoped: bool| {
        let mut specification = QueryDatasetSpecification::new();
        if scoped {
            specification.include_scoped_inference();
        }
        specification.set_default_graph_excluding(graphs);
        specification
    };
    let scoped = |graphs: Vec<GraphName>| {
        let mut specification = protocol(graphs);
        specification.include_scoped_inference();
        specification
    };
    let cases = [
        ("none", None, None),
        ("FROM g2", None, Some(from(&[G2], None))),
        ("FROM NAMED g2", None, Some(from(&[], Some(&[G2])))),
        (
            "FROM g2 and the alias",
            None,
            Some(from(&[G2, JENA_DEFAULT_GRAPH], None)),
        ),
        (
            "protocol g2 over FROM the alias",
            Some(protocol(vec![g2.clone()])),
            Some(from(&[JENA_DEFAULT_GRAPH], None)),
        ),
        (
            "protocol g2 and default over FROM g2",
            Some(protocol(vec![g2.clone(), GraphName::DefaultGraph])),
            Some(from(&[G2], None)),
        ),
        (
            "all but the default graph",
            Some(excluding(vec![GraphName::DefaultGraph], false)),
            None,
        ),
        ("all but g2", Some(excluding(vec![g2.clone()], false)), None),
        ("scoped g2", Some(scoped(vec![g2.clone()])), None),
        (
            "scoped, all but the default graph",
            Some(excluding(vec![GraphName::DefaultGraph], true)),
            None,
        ),
    ];
    for (name, protocol, own) in &cases {
        let resolved = ResolvedDataset::resolve(&snapshot, false, protocol.as_ref(), own.as_ref());
        assert_eq!(
            omits(protocol.as_ref(), own.as_ref()),
            !reads_inferred(&resolved),
            "{name}: {resolved:?}"
        );
    }
}

/// Spec (docs/spec/reasoning-semantics.md, a restricted reader's status): whether a reader's
/// graphs hold one of some statements, and at what cost. The reader's are the default graph and
/// three under `urn:mine:`, by prefix or by list, one more excluded. By hand: a scan is read for
/// at most 16 statements and four for each of the four graphs, then the four are sought in; a
/// scan that ends within that answers without a seek. The list of the graphs is charged to the
/// request: where that has no room for it, the scan answers alone, and the same.
#[test]
fn a_readers_graphs_are_asked_within_their_number() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let term = |name: &str| tx.intern(iri(name).as_ref().into());
    let node = term("urn:ex:s");
    let mine = ["urn:mine:1", "urn:mine:2", "urn:mine:3"].map(term);
    let [excluded, theirs] = ["urn:mine:no", "urn:theirs"].map(term);
    for graph in mine.into_iter().chain([excluded, theirs]) {
        tx.insert_encoded(EncodedQuad::new(node, node, node, graph));
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let own = GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            excluded: vec!["urn:mine:no".to_owned()],
            ..GraphPatterns::default()
        },
        ..GraphAccess::default()
    };
    let by_prefix = GraphAccess {
        patterns: GraphPatterns {
            prefixes: vec!["urn:mine:".to_owned()],
            ..own.patterns.clone()
        },
        ..own.clone()
    };
    let by_list = GraphAccess {
        patterns: GraphPatterns {
            graphs: ["1", "2", "3", "no", "absent"]
                .map(|g| format!("urn:mine:{g}"))
                .to_vec(),
            ..own.patterns.clone()
        },
        ..own
    };
    let default = TermId::DEFAULT_GRAPH;
    // The graphs of a scan's statements, in its order; whether one is the reader's; the most
    // statements read and graphs sought in.
    let cases = [
        (vec![], false, 0, 0),
        (vec![mine[1]], true, 1, 0),
        (vec![theirs, excluded], false, 2, 0),
        ([vec![theirs; 31], vec![mine[2]]].concat(), true, 32, 0),
        ([vec![theirs; 1000], vec![mine[2]]].concat(), true, 32, 4),
        ([vec![theirs; 1000], vec![default]].concat(), true, 32, 4),
        (vec![theirs; 1000], false, 32, 4),
    ];
    for (access, room) in [&by_prefix, &by_list]
        .into_iter()
        .flat_map(|access| [(access, true), (access, false)])
    {
        for (graphs, holds, reads, seeks) in &cases {
            let (reads, seeks) = if room {
                (*reads, *seeks)
            } else {
                (graphs.len(), 0)
            };
            let resources = crate::Resources {
                memory: nrese_exec::Envelope::new((!room).then_some(8), None),
                ..Default::default()
            };
            let (mut read, mut sought) = (0, 0);
            let scan = (graphs.iter())
                .map(|&graph| EncodedQuad::new(node, node, node, graph))
                .inspect(|_| read += 1);
            let held = ReadableGraphs::new(&snapshot, access, resources).hold(scan, |graph| {
                sought += 1;
                graphs.contains(&graph)
            });
            let told = format!("{} statements, room {room}, {access:?}", graphs.len());
            assert_eq!(held, *holds, "{told}");
            assert!(read <= reads && sought <= seeks, "{told}: {read}, {sought}");
        }
    }
}

/// Spec (SPARQL 1.1 Query §13.3: `GRAPH ?g` ranges over the dataset's named graphs; a graph no
/// statement is in is none of the store's, docs/spec): a graph whose first statements a commit
/// deletes is still a reader's while it holds one, and one it deletes every statement of isn't,
/// for graphs given by a prefix and by a list, before the store merges the deletions away.
#[test]
fn a_graph_is_listed_while_it_holds_a_statement() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let [thinned, emptied, whole, theirs] =
        ["urn:mine:1", "urn:mine:2", "urn:mine:3", "urn:theirs"]
            .map(|name| tx.intern(iri(name).as_ref().into()));
    let node = |i| tx.intern(iri(&format!("urn:ex:{i}")).as_ref().into());
    let nodes: Vec<_> = (0..200).map(node).collect();
    let quad = |i: usize, graph| EncodedQuad::new(nodes[i], nodes[0], nodes[0], graph);
    for i in 0..5 {
        for graph in [thinned, emptied, whole] {
            tx.insert_encoded(quad(i, graph));
        }
    }
    // So many that the deletions stay a run of their own.
    for i in 0..200 {
        tx.insert_encoded(quad(i, theirs));
    }
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    (0..4).for_each(|i| assert!(tx.remove_encoded(quad(i, thinned))));
    (0..5).for_each(|i| assert!(tx.remove_encoded(quad(i, emptied))));
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    #[cfg(debug_assertions)]
    {
        use nrese_engine::witness::{Site, get};
        let before = get(Site::TombstoneWords);
        assert!(snapshot.exists_in(ReadModel::Asserted, &QuadPattern::in_graph(thinned)));
        let read = get(Site::TombstoneWords) > before;
        assert!(read, "setup: the deletions were merged away");
    }
    let by_prefix = GraphAccess {
        patterns: GraphPatterns {
            prefixes: vec!["urn:mine:".to_owned()],
            ..GraphPatterns::default()
        },
        ..GraphAccess::default()
    };
    let by_list = GraphAccess {
        patterns: GraphPatterns {
            graphs: ["1", "2", "3"].map(|g| format!("urn:mine:{g}")).to_vec(),
            ..GraphPatterns::default()
        },
        ..GraphAccess::default()
    };
    for access in [&by_prefix, &by_list] {
        let dataset = ResolvedDataset::of_store(false).restricted(&snapshot, &access.patterns);
        assert_eq!(dataset.named, Some(vec![thinned, whole]), "{access:?}");
        let own = ReadableGraphs::new(&snapshot, access, crate::Resources::default());
        let mut left = QuadPattern::all();
        left.subject = Some(nodes[4]);
        assert!(own.asserts(&left), "{access:?}");
    }
}
