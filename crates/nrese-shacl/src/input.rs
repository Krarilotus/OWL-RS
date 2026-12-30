//! The two ways the validator reads data.

use std::borrow::Borrow;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_engine::{EncodedQuad, QuadPattern, ReadModel, Snapshot, TermId};
use nrese_rdf::{Quad, Term, TermRef};
use nrese_sparql::{QueryEvaluationError, ReadView, Resources};

use crate::compile::compile_with;
use crate::{Selection, ShapeError, Shapes, compile_within};

/// Compiled shapes without SHACL-SPARQL constraints, including in nested shapes.
pub struct SparqlFreeShapes(Shapes);

impl SparqlFreeShapes {
    /// Certifies compiled shapes for use with a stored read.
    pub fn new(shapes: Shapes) -> Option<Self> {
        (!shapes.uses_sparql()).then_some(Self(shapes))
    }
}

impl Borrow<Shapes> for SparqlFreeShapes {
    fn borrow(&self) -> &Shapes {
        &self.0
    }
}

/// Asserted rows as stored, optionally filtered by the caller's graph access.
///
/// A stored read cannot enter unrestricted validation, including SHACL-SPARQL.
///
/// ```compile_fail,E0277
/// use nrese_engine::Snapshot;
/// use nrese_shacl::{Selection, Shapes, StoredRead, validate};
/// use nrese_sparql::Resources;
///
/// fn validate_stored(snapshot: &Snapshot, shapes: &Shapes, data: Selection) {
///     let stored = StoredRead::new(snapshot, &|_| true, &|| false);
///     let _ = validate(&stored, shapes, data, &Resources::default());
/// }
/// ```
pub struct StoredRead<'a>(StoredReadView<'a>);

struct StoredReadView<'a> {
    snapshot: &'a Snapshot,
    allows: &'a (dyn Fn(TermId) -> bool + Sync),
    stopped: &'a (dyn Fn() -> bool + Sync),
    /// Whether `stopped` ended a read.
    cut: AtomicBool,
}

impl StoredReadView<'_> {
    fn stops(&self) -> bool {
        let stops = (self.stopped)();
        if stops {
            self.cut.store(true, Ordering::Relaxed);
        }
        stops
    }
}

impl<'a> StoredRead<'a> {
    /// Reads the snapshot's asserted rows in graphs admitted by `allows` until `stopped`. A
    /// validation or a compilation that rests on a read it ended is
    /// [`QueryEvaluationError::Cancelled`], and so is every later one with the same stored
    /// read: give each a new one.
    pub fn new(
        snapshot: &'a Snapshot,
        allows: &'a (dyn Fn(TermId) -> bool + Sync),
        stopped: &'a (dyn Fn() -> bool + Sync),
    ) -> Self {
        Self(StoredReadView {
            snapshot,
            allows,
            stopped,
            cut: AtomicBool::new(false),
        })
    }
}

impl<'v> ReadView for StoredReadView<'v> {
    fn quads_for_pattern_in<'a>(
        &'a self,
        _model: ReadModel,
        pattern: &QuadPattern,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a, 'v> {
        (!self.stops())
            .then(|| {
                self.snapshot
                    .quads_for_pattern_in(ReadModel::Asserted, pattern)
            })
            .into_iter()
            .flatten()
            .take_while(|_| !self.stops())
            .filter(|quad| (self.allows)(quad.graph))
    }

    fn named_graphs<'a>(&'a self) -> impl Iterator<Item = TermId> + use<'a, 'v> {
        self.snapshot
            .named_graphs()
            .take_while(|_| !self.stops())
            .filter(|&graph| (self.allows)(graph))
    }

    fn contains_named_graph(&self, graph: TermId) -> bool {
        !graph.is_default_graph()
            && !self.stops()
            && (self.allows)(graph)
            && self
                .snapshot
                .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::in_graph(graph))
                .next()
                .is_some()
    }

    fn lookup(&self, term: TermRef<'_>) -> Option<TermId> {
        self.snapshot.lookup(term)
    }

    fn decode(&self, id: TermId) -> Option<Term> {
        self.snapshot.decode(id)
    }

    fn decode_quad(&self, quad: EncodedQuad) -> Option<Quad> {
        self.snapshot.decode_quad(quad)
    }

    fn cut_short(&self) -> Option<QueryEvaluationError> {
        (self.cut.load(Ordering::Relaxed))
            .then_some(QueryEvaluationError::Cancelled)
            .or_else(|| self.snapshot.cut_short())
    }

    fn evaluation_snapshot(&self) -> Result<Cow<'_, Snapshot>, QueryEvaluationError> {
        Err(QueryEvaluationError::Unsupported(
            "SPARQL evaluation over readable assertions".into(),
        ))
    }
}

// Only this module can grant access to the underlying ReadView.
pub struct Access(());

mod sealed {
    use super::{Access, ReadView, Snapshot, StoredRead};

    pub trait Sealed {
        fn reader(&self, access: Access) -> &(impl ReadView + Sync);

        fn engine_snapshot(&self) -> Option<&Snapshot> {
            None
        }
    }

    impl Sealed for Snapshot {
        fn reader(&self, _: Access) -> &(impl ReadView + Sync) {
            self
        }

        fn engine_snapshot(&self) -> Option<&Snapshot> {
            Some(self)
        }
    }

    impl Sealed for StoredRead<'_> {
        fn reader(&self, _: Access) -> &(impl ReadView + Sync) {
            &self.0
        }
    }
}

/// A validation input is an engine snapshot or a [`StoredRead`] with [`SparqlFreeShapes`].
pub trait ValidationView: Sync + sealed::Sealed {
    /// The compiled shapes this kind of view can validate.
    type Compiled: Borrow<Shapes>;
}

impl ValidationView for Snapshot {
    type Compiled = Shapes;
}

impl ValidationView for StoredRead<'_> {
    type Compiled = SparqlFreeShapes;
}

pub(crate) fn reader(view: &impl ValidationView) -> &(impl ReadView + Sync) {
    view.reader(Access(()))
}

/// Compiles shapes from a change input ([`compile_within`]).
pub fn compile_change_shapes_within(
    view: &impl ValidationView,
    shapes_graph: Selection,
    resources: &Resources,
) -> Result<Result<Shapes, Vec<ShapeError>>, QueryEvaluationError> {
    compile_within(reader(view), shapes_graph, resources)
}

/// Compiles shapes from a change input on the resources `shapes` were compiled on, and shares
/// their patterns. Shapes that don't compile leave nothing charged.
pub fn compile_change_shapes_beside(
    view: &impl ValidationView,
    shapes_graph: Selection,
    shapes: &Shapes,
) -> Result<Result<Shapes, Vec<ShapeError>>, QueryEvaluationError> {
    let compiled = compile_with(reader(view), shapes_graph, Arc::clone(&shapes.patterns));
    if !matches!(compiled, Ok(Ok(_))) {
        shapes.patterns.forget_unused();
    }
    compiled
}
