//! The value spaces allowed in QL ranges, using the shared OWL value model.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use nrese_xsd::owl::{Datatype, Value, ValueSet};

pub(super) type QlDatatype = Datatype;

fn parent(datatype: Datatype) -> Option<Datatype> {
    use Datatype::*;
    Some(match datatype {
        PlainLiteral | XmlLiteral | Real | HexBinary | Base64Binary | AnyUri | DateTime => Literal,
        Rational => Real,
        Decimal => Rational,
        Integer => Decimal,
        NonNegativeInteger => Integer,
        String => PlainLiteral,
        NormalizedString => String,
        Token => NormalizedString,
        NmToken => Token,
        Name => NmToken,
        NcName => Name,
        DateTimeStamp => DateTime,
        _ => return None,
    })
}

fn range(datatype: Datatype) -> bool {
    datatype == Datatype::Literal || parent(datatype).is_some()
}

pub(super) fn from_iri(iri: &str) -> Option<Datatype> {
    Datatype::from_iri(iri).filter(|&datatype| range(datatype))
}

pub(super) fn within(narrower: Datatype, wider: Datatype) -> bool {
    std::iter::successors(Some(narrower), |&datatype| parent(datatype)).any(|dt| dt == wider)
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

pub(super) fn member(value: &Value, datatype: Datatype) -> bool {
    static RANGES: LazyLock<BTreeMap<Datatype, ValueSet>> = LazyLock::new(|| {
        Datatype::ALL
            .iter()
            .copied()
            .filter(|&datatype| range(datatype))
            .map(|datatype| (datatype, ValueSet::of(datatype)))
            .collect()
    });
    RANGES[&datatype].contains(value)
}
