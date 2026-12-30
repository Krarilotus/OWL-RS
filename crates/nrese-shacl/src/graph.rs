//! One graph selection of a [`ReadView`], read the way SHACL reads it: as sets of nodes.
//!
//! A statement asserted in several graphs, or asserted and inferred, is one statement
//! here: every accessor returns a sorted set of ids.

use nrese_engine::{EncodedQuad, GraphSelector, QuadPattern, ReadModel, TermId};
use nrese_rdf::{GraphName, NamedNodeRef, Term};
use nrese_sparql::{
    CancellationToken, QueryDatasetSpecification, QueryEvaluationError, QueryOptions, ReadView,
};

/// Which statements a validation reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub graphs: GraphSelector,
    /// Graphs left out of `graphs`: shapes graphs, when every graph is validated.
    pub excluded: [Option<TermId>; 2],
    pub model: ReadModel,
}

impl Selection {
    /// `graphs`, asserted and inferred statements.
    pub const fn of(graphs: GraphSelector) -> Self {
        Self {
            graphs,
            excluded: [None; 2],
            model: ReadModel::Materialised,
        }
    }

    /// Only what was asserted: shapes graphs are read this way.
    pub const fn asserted(graphs: GraphSelector) -> Self {
        Self {
            graphs,
            excluded: [None; 2],
            model: ReadModel::Asserted,
        }
    }

    /// Leaves `graph` out. Two graphs can be left out (the stored shapes graph and the
    /// shapes of the request); a third replaces the second.
    pub const fn excluding(mut self, graph: TermId) -> Self {
        let slot = if self.excluded[0].is_none() { 0 } else { 1 };
        self.excluded[slot] = Some(graph);
        self
    }

    /// Sets `options` to read, as the query's default graph, the statements Core reads
    /// ([`GraphView`]): the selected graphs without the excluded ones, in the selection's read
    /// model. The named graphs stay the store's, so `GRAPH $shapesGraph` still reads the
    /// shapes; only the default graph, which SHACL-SPARQL's data graph is, leaves them out.
    /// Every selection sets the dataset, as a protocol request does: a constraint's own `FROM`
    /// and `FROM NAMED` are replaced whatever form the selection takes, so the answer depends
    /// only on the statements selected.
    pub(crate) fn query_dataset<V: ReadView>(
        &self,
        view: &V,
        options: &mut QueryOptions,
    ) -> Result<(), String> {
        let name = |graph: TermId| -> Result<GraphName, String> {
            if graph.is_default_graph() {
                return Ok(GraphName::DefaultGraph);
            }
            match view.decode(graph) {
                Some(Term::NamedNode(name)) => Ok(GraphName::NamedNode(name)),
                Some(Term::BlankNode(name)) => Ok(GraphName::BlankNode(name)),
                _ => Err(format!("graph #{} isn't a graph name", graph.raw())),
            }
        };
        let excluded: Vec<TermId> = self.excluded.iter().flatten().copied().collect();
        let names = |graphs: &[TermId]| -> Result<Vec<GraphName>, String> {
            graphs.iter().map(|&graph| name(graph)).collect()
        };
        options.read_model = self.model;
        let mut dataset = QueryDatasetSpecification::new();
        match self.graphs {
            // A graph left out of itself: nothing.
            GraphSelector::Exact(graph) if excluded.contains(&graph) => {
                dataset.set_default_graph(Vec::new());
            }
            GraphSelector::Exact(graph) => dataset.set_default_graph(vec![name(graph)?]),
            GraphSelector::Any => dataset.set_default_graph_excluding(names(&excluded)?),
            GraphSelector::AnyNamed => {
                let mut left_out = names(&excluded)?;
                left_out.push(GraphName::DefaultGraph);
                dataset.set_default_graph_excluding(left_out);
            }
        }
        options.dataset = Some(dataset);
        Ok(())
    }
}

pub(crate) struct GraphView<'a, V: ReadView> {
    view: &'a V,
    selection: Selection,
    cancellation: Option<&'a CancellationToken>,
}

impl<V: ReadView> Clone for GraphView<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V: ReadView> Copy for GraphView<'_, V> {}

fn sorted_set(mut ids: Vec<TermId>) -> Vec<TermId> {
    ids.sort_unstable();
    ids.dedup();
    ids
}

impl<'a, V: ReadView> GraphView<'a, V> {
    pub(crate) fn new(view: &'a V, selection: Selection) -> Self {
        Self {
            view,
            selection,
            cancellation: None,
        }
    }

    pub(crate) fn with_cancellation(mut self, cancellation: Option<&'a CancellationToken>) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Why a read of the view ended early, if one did ([`ReadView::cut_short`]).
    pub(crate) fn cut_short(&self) -> Option<QueryEvaluationError> {
        self.view.cut_short()
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancellation
            .is_some_and(CancellationToken::is_cancelled)
    }

    pub(crate) fn scan(
        &self,
        subject: Option<TermId>,
        predicate: Option<TermId>,
        object: Option<TermId>,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a, V> {
        let pattern = QuadPattern {
            subject,
            predicate,
            object,
            graph: self.selection.graphs,
        };
        let excluded = self.selection.excluded;
        let cancellation = self.cancellation;
        self.view
            .quads_for_pattern_in(self.selection.model, &pattern)
            .take_while(move |_| !cancellation.is_some_and(CancellationToken::is_cancelled))
            .filter(move |quad| !excluded.contains(&Some(quad.graph)))
    }

    /// `pick` of each statement [`Self::scan`] gives, in a plain loop over the store's
    /// iterator, which wraps nothing around it. A view with a token reads it every 1,024
    /// statements, so a cancelled read stops within 1,024 statements.
    fn collect<T>(
        &self,
        (subject, predicate, object): (Option<TermId>, Option<TermId>, Option<TermId>),
        pick: impl Fn(&EncodedQuad) -> T,
    ) -> Vec<T> {
        let pattern = QuadPattern {
            subject,
            predicate,
            object,
            graph: self.selection.graphs,
        };
        let quads = self
            .view
            .quads_for_pattern_in(self.selection.model, &pattern);
        let (mut picked, mut seen) = (Vec::new(), 0_u32);
        for quad in quads {
            if let Some(token) = self.cancellation {
                if seen % 1024 == 0 && token.is_cancelled() {
                    break;
                }
                seen = seen.wrapping_add(1);
            }
            if !self.selection.excluded.contains(&Some(quad.graph)) {
                picked.push(pick(&quad));
            }
        }
        picked
    }

    /// The objects of `(subject predicate ?)`.
    pub(crate) fn objects(&self, subject: TermId, predicate: TermId) -> Vec<TermId> {
        sorted_set(self.collect((Some(subject), Some(predicate), None), |q| q.object))
    }

    /// The subjects of `(? predicate object)`.
    pub(crate) fn subjects(&self, predicate: TermId, object: TermId) -> Vec<TermId> {
        sorted_set(self.collect((None, Some(predicate), Some(object)), |q| q.subject))
    }

    /// Every subject of `predicate`.
    pub(crate) fn subjects_of(&self, predicate: TermId) -> Vec<TermId> {
        sorted_set(self.collect((None, Some(predicate), None), |q| q.subject))
    }

    /// Every object of `predicate`.
    pub(crate) fn objects_of(&self, predicate: TermId) -> Vec<TermId> {
        sorted_set(self.collect((None, Some(predicate), None), |q| q.object))
    }

    /// The `(predicate, object)` pairs of `subject`.
    pub(crate) fn edges(&self, subject: TermId) -> Vec<(TermId, TermId)> {
        let mut edges = self.collect((Some(subject), None, None), |q| (q.predicate, q.object));
        edges.sort_unstable();
        edges.dedup();
        edges
    }

    pub(crate) fn contains(&self, subject: TermId, predicate: TermId, object: TermId) -> bool {
        self.scan(Some(subject), Some(predicate), Some(object))
            .next()
            .is_some()
    }

    /// The id of `iri`, if any statement anywhere uses it.
    pub(crate) fn iri(&self, iri: &str) -> Option<TermId> {
        self.view.lookup(NamedNodeRef::new_unchecked(iri).into())
    }

    pub(crate) fn decode(&self, id: TermId) -> Option<Term> {
        self.view.decode(id)
    }

    pub(crate) fn lookup(&self, term: &Term) -> Option<TermId> {
        self.view.lookup(term.as_ref())
    }

    /// [`Self::lookup`] of `literal`, what it allocates charged first through `charge`: by
    /// the snapshot's own bound where the view is one (`Snapshot::lookup_charged`), else by
    /// [`literal_lookup_bound`].
    pub(crate) fn lookup_literal_charged<E>(
        &self,
        literal: &Term,
        charge: impl FnOnce(usize) -> Result<(), E>,
    ) -> Result<Option<TermId>, E> {
        match self.view.snapshot() {
            Some(snapshot) => snapshot.lookup_charged(literal.as_ref(), charge),
            None => {
                charge(literal_lookup_bound(literal))?;
                Ok(self.view.lookup(literal.as_ref()))
            }
        }
    }

    /// The view and the statements it reads: what SHACL-SPARQL queries run over.
    pub(crate) fn parts(&self) -> (&'a V, Selection) {
        (self.view, self.selection)
    }
}

/// The most bytes a dictionary lookup of `literal` allocates, by the engine's bound for a key
/// of its encoded length on a plain or a compressed base, whichever is larger (a key grown
/// by doubling from 64 bytes, and the compressor's buffers), with the key an overlay makes
/// first and probes with: `8 × encoded + 192` covers both `3 × max(encoded, 64)` and
/// `2 × max(encoded, 64) + 5 × encoded + 16`, each plus `encoded`. The encoded length is
/// taken as the text, the datatype IRI and the language tag, and 16 bytes of framing. For a
/// view that isn't a snapshot, whose lookup has no charged form, and a lookup through a
/// comparison's frontier (a caller's state after, which may be a private view and so an
/// overlay; a shared transaction's pending state looks up in the shared dictionary, within
/// `7 × encoded + 192`).
pub(crate) fn literal_lookup_bound(literal: &Term) -> usize {
    let encoded = match literal {
        Term::Literal(literal) => {
            literal.value().len()
                + literal.datatype().as_str().len()
                + literal.language().map_or(0, str::len)
                + 16
        }
        other => other.to_string().len() + 16,
    };
    8 * encoded + 192
}
