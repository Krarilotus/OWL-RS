//! The dataset of a query (`FROM`, `FROM NAMED`, the protocol's parameters), resolved
//! against a view (`ResolvedDataset`). The default graph of several `FROM` graphs is their
//! merge: a statement two of them hold counts once. Blank nodes keep their identity across
//! graphs, as in Jena, GraphDB and Oxigraph: a deliberate deviation from the RDF merge of
//! SPARQL 1.1 §13.2, which keeps them apart (docs/ops/http-api.md, the owner's decision).

use nrese_engine::{EncodedQuad, GraphSelector, QuadPattern, ReadModel, Snapshot, TermId};
use nrese_rdf::{GraphName, GraphNameRef, NamedNodeRef, NamedOrBlankNodeRef};
use nrese_sparql_syntax::algebra::QueryDataset;

use crate::graph_patterns::GraphPatterns;
use crate::results::QueryDatasetSpecification;
use crate::view::ReadView;

#[cfg(test)]
#[path = "dataset_tests.rs"]
mod tests;

/// What a user may read (graph-level access control): the graphs, and three rights beside
/// them. A query of such a user evaluates over its dataset restricted to the graphs: the
/// others are absent, not forbidden (`GRAPH ?g` never binds them, counts don't see them).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct GraphAccess {
    /// The readable graphs.
    pub patterns: GraphPatterns,
    /// The inferred statements (they live in the default graph; whether a user who may not
    /// read every graph sees them is the configuration's choice).
    pub inferred: bool,
    /// With `inferred`: only the inferred statements one of whose derivations uses
    /// readable graphs alone (their support graph sets); the store hides the others.
    pub inferred_by_support: bool,
    /// Whether the requester may call other endpoints with `SERVICE` (a privilege of its
    /// own: it makes the server fetch URLs). An unrestricted requester may.
    pub service: bool,
}

impl std::fmt::Debug for GraphAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Part of the result cache's key: no `..`, so that a new field is printed or doesn't compile.
        let Self {
            patterns,
            inferred,
            inferred_by_support,
            service,
        } = self;
        let GraphPatterns {
            graphs,
            prefixes,
            default_graph,
            excluded,
            excluded_prefixes,
        } = patterns;
        f.debug_struct("GraphAccess")
            .field("graphs", graphs)
            .field("prefixes", prefixes)
            .field("default_graph", default_graph)
            .field("inferred", inferred)
            .field("inferred_by_support", inferred_by_support)
            .field("excluded", excluded)
            .field("excluded_prefixes", excluded_prefixes)
            .field("service", service)
            .finish()
    }
}

/// The graphs of a snapshot in a user's `access`, and what they hold of the statements of a
/// scan over every graph. Such a scan is read for a few statements of other graphs and some more
/// for each of these; then each of these is sought in. So what the other graphs
/// hold decides no more of the cost than that. Graphs given by a prefix are found among every
/// stored graph's name: they are listed once, where a question first needs them.
pub struct ReadableGraphs<'a> {
    pub access: &'a GraphAccess,
    snapshot: &'a Snapshot,
    /// What the list is charged to, and the stop that ends its making and the seeks.
    resources: crate::Resources,
    /// Sorted, each once, with its charge; `None` where the request was stopped or has no room
    /// for it.
    list: std::cell::OnceCell<Option<(Vec<TermId>, nrese_exec::Reservation)>>,
    /// How often [`Self::has`] was asked.
    asked: std::cell::Cell<usize>,
}

/// So many statements are read, or graphs asked for, before the readable graphs are listed.
const FEW: usize = 16;

impl<'a> ReadableGraphs<'a> {
    pub fn new(
        snapshot: &'a Snapshot,
        access: &'a GraphAccess,
        resources: crate::Resources,
    ) -> Self {
        Self {
            access,
            snapshot,
            resources,
            list: std::cell::OnceCell::new(),
            asked: std::cell::Cell::new(0),
        }
    }

    fn stopped(&self) -> bool {
        self.resources.check().is_err()
    }

    fn list(&self) -> Option<&[TermId]> {
        let made = self.list.get_or_init(|| {
            let (access, snapshot) = (&self.access.patterns, self.snapshot);
            let stored: Box<dyn Iterator<Item = TermId>> = if access.prefixes.is_empty() {
                // Checked against the exclusions alone: `allows` would scan the list again.
                let named = access.graphs.iter().filter(|g| !access.excludes(g));
                Box::new(
                    named.filter_map(|g| snapshot.lookup(NamedNodeRef::new_unchecked(g).into())),
                )
            } else {
                let named = snapshot.named_graphs().take_while(|_| !self.stopped());
                Box::new(named.filter(|&g| access.allows_id(snapshot, g)))
            };
            let mut graphs = Vec::new();
            // Optional: without the list, a scan is read as far as it goes.
            let budget = std::sync::Arc::new(self.resources.memory.optional_part());
            let mut held = nrese_exec::Reservation::new(budget);
            for graph in stored.chain(access.default_graph.then_some(TermId::DEFAULT_GRAPH)) {
                if graphs.len() == graphs.capacity() {
                    let more = graphs.len().max(16);
                    held.charge(more * std::mem::size_of::<TermId>()).ok()?;
                    graphs.reserve_exact(more);
                }
                graphs.push(graph);
            }
            graphs.sort_unstable();
            graphs.dedup();
            (!self.stopped()).then_some((graphs, held))
        });
        made.as_ref().map(|(graphs, _)| &graphs[..])
    }

    fn each(&self) -> impl Iterator<Item = TermId> + '_ {
        self.list().into_iter().flatten().copied()
    }

    /// Whether a scan that passed `others` statements of other graphs is read no further, for a
    /// seek in each of these. Never without their list.
    fn past(&self, others: usize) -> bool {
        // A seek costs as much as passing some statements. With so many read for each graph
        // first, a scan that would have ended just past the bound costs no more than read on.
        const FOR_EACH: usize = 4;
        others >= FEW
            && self
                .list()
                .is_some_and(|own| others >= FEW + FOR_EACH * own.len())
    }

    fn has(&self, graph: TermId) -> bool {
        self.asked.set(self.asked.get() + 1);
        // `allows` compares each name a reader lists: asked often, they are looked up once.
        let named = self.access.patterns.prefixes.is_empty() && self.asked.get() > FEW;
        if (named || self.list.get().is_some())
            && let Some(own) = self.list()
        {
            return own.binary_search(&graph).is_ok();
        }
        self.access.patterns.allows_id(self.snapshot, graph)
    }

    /// Whether one of these graphs holds one of `statements`, a scan over every graph;
    /// `holds` seeks one in a graph. For a stopped request, whose run ends with its error,
    /// perhaps `true`.
    pub fn hold(
        &self,
        statements: impl Iterator<Item = EncodedQuad>,
        mut holds: impl FnMut(TermId) -> bool,
    ) -> bool {
        for (others, statement) in statements.enumerate() {
            if self.stopped() || self.has(statement.graph) {
                return true;
            }
            if self.past(others + 1) {
                return self.each().any(|graph| self.stopped() || holds(graph));
            }
        }
        false
    }

    /// [`Self::hold`] of the asserted statements that match `pattern`, its graph left aside.
    pub fn asserts(&self, pattern: &QuadPattern) -> bool {
        let every = self.scan(pattern, GraphSelector::Any);
        self.hold(every, |g| self.holds(pattern, g))
    }

    fn holds(&self, pattern: &QuadPattern, graph: TermId) -> bool {
        let graph = GraphSelector::Exact(graph);
        (self.snapshot).exists_in(ReadModel::Asserted, &QuadPattern { graph, ..*pattern })
    }

    fn scan(
        &self,
        pattern: &QuadPattern,
        graph: GraphSelector,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a> {
        let pattern = QuadPattern { graph, ..*pattern };
        (self.snapshot).quads_for_pattern_in(ReadModel::Asserted, &pattern)
    }

    /// The asserted statements of `pattern` in each of these graphs in turn. Most hold none, and
    /// are asked that first: opening a scan costs several times as much.
    fn sought(&self, pattern: QuadPattern) -> impl Iterator<Item = EncodedQuad> + '_ {
        self.each()
            .filter(move |&g| self.holds(&pattern, g))
            .flat_map(move |g| self.scan(&pattern, GraphSelector::Exact(g)))
    }

    /// The asserted statements in these graphs that match `pattern`, its graph left aside, some
    /// perhaps twice.
    pub fn stated(&self, pattern: QuadPattern) -> impl Iterator<Item = EncodedQuad> + '_ {
        let mut every = self.scan(&pattern, GraphSelector::Any);
        let (mut others, mut sought) = (0, None);
        std::iter::from_fn(move || {
            while sought.is_none() {
                let statement = every.next()?;
                if self.has(statement.graph) {
                    return Some(statement);
                }
                others += 1;
                if self.past(others) {
                    sought = Some(self.sought(pattern));
                }
            }
            sought.as_mut()?.next()
        })
    }

    /// The first `wanted` one of the asserted statements in these graphs with `predicate`, by
    /// object, as a scan over every graph has them.
    pub fn first(
        &self,
        predicate: TermId,
        mut wanted: impl FnMut(&EncodedQuad) -> bool,
    ) -> Option<EncodedQuad> {
        let mut pattern = QuadPattern::all();
        pattern.predicate = Some(predicate);
        let mut others = 0;
        for statement in self.scan(&pattern, GraphSelector::Any) {
            if self.has(statement.graph) {
                if wanted(&statement) {
                    return Some(statement);
                }
                continue;
            }
            others += 1;
            if self.past(others) {
                // Each graph's own first, read no further than the least found before it.
                let own = self.each().filter(|&g| self.holds(&pattern, g));
                return own.fold(None, |least: Option<EncodedQuad>, g| {
                    (self.scan(&pattern, GraphSelector::Exact(g)))
                        .take_while(|q| least.is_none_or(|least| q.object < least.object))
                        .find(&mut wanted)
                        .or(least)
                });
            }
        }
        None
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
/// store's dataset as it is. `ResolvedDataset::resolve`, [`omits_store_default_graph`] and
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
/// its own name nor by another store's ([`crate::compat`]), as `ResolvedDataset::resolve`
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

    /// This dataset restricted to the graphs `readable`: the default graph
    /// merged from the readable graphs among its own, the readable named graphs.
    pub(crate) fn restricted<V: ReadView>(self, view: &V, readable: &GraphPatterns) -> Self {
        let readable_named = || -> Vec<TermId> {
            if !readable.prefixes.is_empty() {
                let stored = view.named_graphs();
                return stored.filter(|&g| readable.allows_id(view, g)).collect();
            }
            // Given by name, each is asked for, of the asserted statements, as the listing is.
            let holds = |g: &TermId| {
                let of = QuadPattern::in_graph(*g);
                (view.quads_for_pattern_in(ReadModel::Asserted, &of).next()).is_some()
            };
            let names = readable.graphs.iter().filter(|g| !readable.excludes(g));
            let known = names.filter_map(|g| view.lookup(NamedNodeRef::new_unchecked(g).into()));
            let mut named: Vec<_> = known.filter(holds).collect();
            named.sort_unstable();
            named.dedup();
            named
        };
        let merge = |mut ids: Vec<TermId>| {
            ids.sort_unstable();
            ids.dedup();
            only(ids)
        };
        let default = match self.default {
            DefaultGraph::Store if readable.default_graph => DefaultGraph::Store,
            DefaultGraph::Store | DefaultGraph::Empty => DefaultGraph::Empty,
            DefaultGraph::Graph(g) if readable.allows_id(view, g) => DefaultGraph::Graph(g),
            DefaultGraph::Graph(_) => DefaultGraph::Empty,
            DefaultGraph::Merge(None) => {
                let mut ids = readable_named();
                if readable.default_graph {
                    ids.push(TermId::DEFAULT_GRAPH);
                }
                merge(ids)
            }
            DefaultGraph::Merge(Some(GraphSet::Only(ids))) => merge(
                ids.into_iter()
                    .filter(|&g| readable.allows_id(view, g))
                    .collect(),
            ),
            DefaultGraph::Merge(Some(GraphSet::Scoped(ids))) => {
                DefaultGraph::Merge(Some(GraphSet::Scoped(
                    ids.into_iter()
                        .filter(|&g| readable.allows_id(view, g))
                        .collect(),
                )))
            }
            DefaultGraph::Merge(Some(GraphSet::AllBut(left_out))) => {
                let mut ids = readable_named();
                if readable.default_graph {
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
                .filter(|&g| readable.allows_id(view, g))
                .collect(),
        });
        Self {
            default,
            named,
            store_default: self.store_default && readable.default_graph,
        }
    }
}
