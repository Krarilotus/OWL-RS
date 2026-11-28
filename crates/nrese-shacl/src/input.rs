//! The two ways the validator reads data.

use std::borrow::Borrow;

use nrese_engine::{ReadModel, Snapshot};
use nrese_sparql::{QueryEvaluationError, ReadView};

use crate::{Selection, Shapes};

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
/// The underlying reader must supply stored rows for [`ReadModel::Asserted`].
pub struct StoredRead<'a, V>(&'a V);

impl<'a, V: ReadView + Sync> StoredRead<'a, V> {
    pub fn new(view: &'a V) -> Self {
        Self(view)
    }
}

mod sealed {
    use nrese_engine::Snapshot;
    use nrese_sparql::ReadView;

    pub trait Sealed {
        fn engine_snapshot(&self) -> Option<&Snapshot> {
            None
        }
    }

    impl Sealed for Snapshot {
        fn engine_snapshot(&self) -> Option<&Snapshot> {
            Some(self)
        }
    }

    impl<V: ReadView> Sealed for super::StoredRead<'_, V> {}
}

/// A validation input is an engine snapshot or a [`StoredRead`] with [`SparqlFreeShapes`].
pub trait ValidationView: sealed::Sealed {
    /// The compiled shapes this kind of view can validate.
    type Compiled: Borrow<Shapes>;
    /// The reader that also supplies the dictionary for compiling shapes.
    type Reader: ReadView + Sync;

    fn reader(&self) -> &Self::Reader;
}

impl ValidationView for Snapshot {
    type Compiled = Shapes;
    type Reader = Self;

    fn reader(&self) -> &Self::Reader {
        self
    }
}

impl<V: ReadView + Sync> ValidationView for StoredRead<'_, V> {
    type Compiled = SparqlFreeShapes;
    type Reader = V;

    fn reader(&self) -> &Self::Reader {
        self.0
    }
}

pub(crate) fn validation_selection(
    mut data: Selection,
    before: Option<&Snapshot>,
    after: Option<&Snapshot>,
) -> Result<Selection, QueryEvaluationError> {
    if [before, after]
        .into_iter()
        .flatten()
        .any(Snapshot::reads_canonically)
    {
        return Err(QueryEvaluationError::Unsupported(
            "SHACL validation of canonical equality views".into(),
        ));
    }
    if before.is_none() {
        data.model = ReadModel::Asserted;
    }
    Ok(data)
}
