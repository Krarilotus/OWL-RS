//! The value spaces allowed in QL ranges, using the shared OWL value model.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use nrese_xsd::owl::{Datatype, Value, ValueSet};

pub(super) type QlDatatype = Datatype;

/// A datatype a QL range may name: one of QL's datatypes (the profile's own list).
pub(super) fn from_iri(iri: &str) -> Option<Datatype> {
    Datatype::from_iri(iri).filter(|&datatype| nrese_owl::profile::el_ql_datatype(datatype))
}

pub(super) fn within(narrower: Datatype, wider: Datatype) -> bool {
    static INCLUSION: LazyLock<BTreeMap<(Datatype, Datatype), bool>> = LazyLock::new(|| {
        let complements = RANGES
            .iter()
            .map(|(&datatype, set)| (datatype, set.complement()))
            .collect::<Vec<_>>();
        RANGES
            .iter()
            .flat_map(|(&narrower, set)| {
                complements.iter().map(move |(wider, outside)| {
                    ((narrower, *wider), set.intersection(outside).is_empty())
                })
            })
            .collect()
    });
    INCLUSION[&(narrower, wider)]
}

/// Two QL ranges are either nested or disjoint.
pub(super) fn meet(types: &[Datatype]) -> Option<Datatype> {
    let mut least = Datatype::Literal;
    for &datatype in types {
        if within(datatype, least) {
            least = datatype;
        } else if !within(least, datatype) {
            return None;
        }
    }
    Some(least)
}

static RANGES: LazyLock<BTreeMap<Datatype, ValueSet>> = LazyLock::new(|| {
    Datatype::ALL
        .iter()
        .copied()
        .map(|datatype| (datatype, ValueSet::of(datatype)))
        .collect()
});

pub(super) fn member(value: &Value, datatype: Datatype) -> bool {
    RANGES[&datatype].contains(value)
}
