//! The dataset of a query (`FROM`, `FROM NAMED`, the protocol's parameters), resolved
//! against a view (`ResolvedDataset`). The default graph of several `FROM` graphs is their
//! merge: a statement two of them hold counts once. Blank nodes keep their identity across
//! graphs, as in Jena, GraphDB and Oxigraph: a deliberate deviation from the RDF merge of
//! SPARQL 1.1 §13.2, which keeps them apart (docs/ops/http-api.md, the owner's decision).

use nrese_engine::{EncodedQuad, ReadModel, Snapshot, TermId};
use nrese_rdf::{GraphName, GraphNameRef, NamedOrBlankNodeRef, Term};
use nrese_sparql_syntax::algebra::QueryDataset;

use crate::results::QueryDatasetSpecification;
use crate::view::ReadView;

#[cfg(test)]
#[path = "dataset_tests.rs"]
mod tests;

/// The graphs a user may read (graph-level access control): named graphs by IRI or IRI
/// prefix, and whether the store's default graph. A query of such a user evaluates over
/// its dataset restricted to them: the others are absent, not forbidden (`GRAPH ?g` never
/// binds them, counts don't see them). Graphs named by blank nodes are never readable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphAccess {
    /// Graph IRIs readable as they are.
    pub graphs: Vec<String>,
    /// IRI prefixes: every graph whose IRI starts with one is readable.
    pub prefixes: Vec<String>,
    /// The store's default graph.
    pub default_graph: bool,
    /// The inferred statements (they live in the default graph; whether a user who may not
    /// read every graph sees them is the configuration's choice).
    pub inferred: bool,
    /// With `inferred`: only the inferred statements one of whose derivations uses
    /// readable graphs alone (their support graph sets); the store hides the others.
    pub inferred_by_support: bool,
    /// Graph IRIs excluded whatever `graphs` and `prefixes` say (an explicit deny).
    pub excluded: Vec<String>,
    /// IRI prefixes excluded the same way.
    pub excluded_prefixes: Vec<String>,
    /// Whether the requester may call other endpoints with `SERVICE` (a privilege of its
    /// own: it makes the server fetch URLs). An unrestricted requester may.
    pub service: bool,
}

impl GraphAccess {
    /// Whether the named graph `iri` is readable.
    pub fn allows(&self, iri: &str) -> bool {
        let matches = |graphs: &[String], prefixes: &[String]| {
            graphs.iter().any(|g| g == iri) || prefixes.iter().any(|p| iri.starts_with(p))
        };
        matches(&self.graphs, &self.prefixes) && !matches(&self.excluded, &self.excluded_prefixes)
    }

    /// Whether `graph` is in the set: the default graph, or a named graph by IRI (graphs
    /// named by blank nodes never).
    pub fn allows_graph(&self, graph: &GraphName) -> bool {
        match graph {
            GraphName::DefaultGraph => self.default_graph,
            GraphName::NamedNode(node) => self.allows(node.as_str()),
            GraphName::BlankNode(_) => false,
        }
    }

    /// Whether the graph `id` of `view` is in the set.
    pub fn allows_id<V: ReadView + ?Sized>(&self, view: &V, id: TermId) -> bool {
        if id == TermId::DEFAULT_GRAPH {
            return self.default_graph;
        }
        matches!(view.decode(id), Some(Term::NamedNode(node)) if self.allows(node.as_str()))
    }
}

/// The default graph merged from `ids` (sorted, each once): nothing, the store's default
/// graph, one graph, or their merge.
fn only(ids: Vec<TermId>) -> DefaultGraph {
    match ids[..] {
        [] => DefaultGraph::Empty,
        [id] if id == TermId::DEFAULT_GRAPH => DefaultGraph::Store,
        [id] => DefaultGraph::Graph(id),
        _ => DefaultGraph::Merge(Some(GraphSet::Only(ids))),
    }
}

/// The default graph of a query's dataset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DefaultGraph {
    /// The store's default graph.
    Store,
    /// One named graph.
    Graph(TermId),
    /// The merge of every graph (`None`) or of some ([`GraphSet`]): a statement counts once,
    /// however many of them hold it.
    Merge(Option<GraphSet>),
    /// No graph the store holds.
    Empty,
}

impl DefaultGraph {
    pub(crate) fn canonical_equality_in_scope(&self) -> bool {
        matches!(self, Self::Store | Self::Merge(None))
    }
}

/// The graphs of a merged default graph that isn't every graph: the listed ones (several
/// `FROM`), or every graph but the listed ones (SHACL's data graph, without the shapes).
/// Each list is sorted and holds a graph once.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum GraphSet {
    Only(Vec<TermId>),
    AllBut(Vec<TermId>),
    /// Named assertions with the scoped inferred layer in the default graph.
    Scoped(Vec<TermId>),
}

/// No graph at all: the merge of `GRAPH <g>` for a graph the store doesn't know.
pub(crate) static NO_GRAPHS: GraphSet = GraphSet::Only(Vec::new());

impl GraphSet {
    pub(crate) fn contains(
        &self,
        snapshot: &Snapshot,
        model: ReadModel,
        quad: &EncodedQuad,
    ) -> bool {
        match self {
            Self::Scoped(_) if quad.graph.is_default_graph() => {
                model != ReadModel::Asserted && snapshot.contains_in(ReadModel::Inferred, quad)
            }
            Self::Only(graphs) | Self::Scoped(graphs) => graphs.contains(&quad.graph),
            Self::AllBut(graphs) => !graphs.contains(&quad.graph),
        }
    }
}

/// The dataset a request reads by: the protocol's if there is one, else the query's own
/// (`FROM`, `FROM NAMED`; for an update `USING`, `WITH`); `None` where that leaves the
/// store's dataset as it is. [`ResolvedDataset::resolve`], [`omits_store_default_graph`] and
/// the store's preparation of scoped inference all take it from here.
pub fn effective(
    protocol: Option<&QueryDatasetSpecification>,
    own: Option<&QueryDataset>,
) -> Option<QueryDatasetSpecification> {
    protocol
        .cloned()
        .or_else(|| own.cloned().map(Into::into))
        .filter(|specification| !specification.is_default_dataset())
}

/// Whether the dataset a request reads by ([`effective`]) leaves the store's default graph,
/// where the inferred statements are kept, out of its default graph: names it neither by
/// its own name nor by another store's ([`crate::compat`]), as [`ResolvedDataset::resolve`]
/// reads them. A list of graphs with the scoped inferred layer has inferred statements of its
/// own: never (`resolve` adds the layer to a list of graphs alone).
pub fn omits_store_default_graph(
    protocol: Option<&QueryDatasetSpecification>,
    own: Option<&QueryDataset>,
) -> bool {
    let Some(specification) = effective(protocol, own) else {
        return false;
    };
    let names_it = |name: &GraphName| match name {
        GraphName::DefaultGraph => true,
        GraphName::NamedNode(n) => {
            matches!(crate::compat::graph_named(n), GraphNameRef::DefaultGraph)
        }
        GraphName::BlankNode(_) => false,
    };
    match specification.default_graph_graphs() {
        Some(_) if specification.scoped_inference => false,
        Some(graphs) => !graphs.iter().any(names_it),
        None => specification
            .excluded_default_graphs()
            .is_some_and(|left_out| left_out.iter().any(names_it)),
    }
}

/// Whether the default graph of an unrestricted dataset can use canonical equality.
/// Resolve graph names against the read's view, since an absent graph contributes nothing.
pub fn canonical_equality_in_scope(
    view: &impl ReadView,
    union_default_graph: bool,
    protocol: Option<&QueryDatasetSpecification>,
    own: Option<&QueryDataset>,
) -> bool {
    ResolvedDataset::resolve(view, union_default_graph, protocol, own)
        .default
        .canonical_equality_in_scope()
}

/// What a query reads (SPARQL 1.1 §13.2): its default graph, and the graphs `GRAPH` may
/// name (`None`: every named graph of the store).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedDataset {
    pub(crate) default: DefaultGraph,
    pub(crate) named: Option<Vec<TermId>>,
    /// Whether the store's default graph is in reach: what another store's name for it
    /// (`GRAPH <urn:x-arq:DefaultGraph>`, [`crate::compat`]) reads. Always, but for a reader
    /// who may not read it ([`Self::restricted`]): then it is absent, as an unreadable named
    /// graph is.
    pub(crate) store_default: bool,
}

impl ResolvedDataset {
    /// The store's own dataset: its default graph, or the merge of all graphs if the
    /// store is configured so, and every named graph.
    pub(crate) fn of_store(union_default_graph: bool) -> Self {
        Self {
            default: if union_default_graph {
                DefaultGraph::Merge(None)
            } else {
                DefaultGraph::Store
            },
            named: None,
            store_default: true,
        }
    }

    /// The protocol's dataset if there is one, else the query's own (`FROM`, `FROM
    /// NAMED`; for an update `USING`, `WITH`), else the store's.
    pub(crate) fn resolve<V: ReadView>(
        view: &V,
        union_default_graph: bool,
        protocol: Option<&QueryDatasetSpecification>,
        own: Option<&QueryDataset>,
    ) -> Self {
        let Some(specification) = effective(protocol, own) else {
            return Self::of_store(union_default_graph);
        };
        // A graph the store doesn't hold contributes nothing.
        let graph = |name: NamedOrBlankNodeRef<'_>| {
            view.lookup(name.into())
                .filter(|&id| view.contains_named_graph(id))
        };
        let ids_of = |graphs: &[GraphName]| -> Vec<TermId> {
            let mut ids: Vec<TermId> = graphs
                .iter()
                .filter_map(|name| match name {
                    GraphName::DefaultGraph => Some(TermId::DEFAULT_GRAPH),
                    // Another store's name for the default graph names it (`compat`).
                    GraphName::NamedNode(n) => match crate::compat::graph_named(n) {
                        GraphNameRef::DefaultGraph => Some(TermId::DEFAULT_GRAPH),
                        _ => graph(n.as_ref().into()),
                    },
                    GraphName::BlankNode(b) => graph(b.as_ref().into()),
                })
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        let default = match specification.default_graph_graphs() {
            None => match ids_of(specification.excluded_default_graphs().unwrap_or_default()) {
                left_out if left_out.is_empty() => DefaultGraph::Merge(None),
                left_out => DefaultGraph::Merge(Some(GraphSet::AllBut(left_out))),
            },
            Some(graphs) if specification.scoped_inference => {
                DefaultGraph::Merge(Some(GraphSet::Scoped(ids_of(graphs))))
            }
            Some(graphs) => only(ids_of(graphs)),
        };
        let named = specification.available_named_graphs().map(|graphs| {
            let mut ids: Vec<TermId> = graphs
                .iter()
                .filter_map(|name| graph(name.as_ref()))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        });
        Self {
            default,
            named,
            store_default: !specification.scoped_inference,
        }
    }

    /// This dataset restricted to what `access` lets its user read: the default graph
    /// merged from the readable graphs among its own, the readable named graphs.
    pub(crate) fn restricted<V: ReadView>(self, view: &V, access: &GraphAccess) -> Self {
        let readable_named = || -> Vec<TermId> {
            view.named_graphs()
                .filter(|&g| access.allows_id(view, g))
                .collect()
        };
        let merge = |mut ids: Vec<TermId>| {
            ids.sort_unstable();
            ids.dedup();
            only(ids)
        };
        let default = match self.default {
            DefaultGraph::Store if access.default_graph => DefaultGraph::Store,
            DefaultGraph::Store | DefaultGraph::Empty => DefaultGraph::Empty,
            DefaultGraph::Graph(g) if access.allows_id(view, g) => DefaultGraph::Graph(g),
            DefaultGraph::Graph(_) => DefaultGraph::Empty,
            DefaultGraph::Merge(None) => {
                let mut ids = readable_named();
                if access.default_graph {
                    ids.push(TermId::DEFAULT_GRAPH);
                }
                merge(ids)
            }
            DefaultGraph::Merge(Some(GraphSet::Only(ids))) => merge(
                ids.into_iter()
                    .filter(|&g| access.allows_id(view, g))
                    .collect(),
            ),
            DefaultGraph::Merge(Some(GraphSet::Scoped(ids))) => {
                DefaultGraph::Merge(Some(GraphSet::Scoped(
                    ids.into_iter()
                        .filter(|&g| access.allows_id(view, g))
                        .collect(),
                )))
            }
            DefaultGraph::Merge(Some(GraphSet::AllBut(left_out))) => {
                let mut ids = readable_named();
                if access.default_graph {
                    ids.push(TermId::DEFAULT_GRAPH);
                }
                ids.retain(|g| left_out.binary_search(g).is_err());
                merge(ids)
            }
        };
        let named = Some(match self.named {
            None => readable_named(),
            Some(graphs) => graphs
                .into_iter()
                .filter(|&g| access.allows_id(view, g))
                .collect(),
        });
        Self {
            default,
            named,
            store_default: self.store_default && access.default_graph,
        }
    }
}
