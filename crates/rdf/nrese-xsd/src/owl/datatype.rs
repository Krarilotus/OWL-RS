//! The datatypes and facets of the OWL 2 datatype map (Structural Specification §4), by
//! IRI: the one table the other crates' lists are views of.

/// A namespace's IRI as a literal, so `concat!` joins IRIs at compile time.
macro_rules! namespace {
    (RDF) => {
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#"
    };
    (RDFS) => {
        "http://www.w3.org/2000/01/rdf-schema#"
    };
    (OWL) => {
        "http://www.w3.org/2002/07/owl#"
    };
    (XSD) => {
        "http://www.w3.org/2001/XMLSchema#"
    };
}

/// An enum of terms named by IRI, each IRI joined at compile time.
macro_rules! named {
    ($(#[$doc:meta])* $name:ident { $($variant:ident = $ns:ident $local:literal),* $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $($variant,)*
        }

        impl $name {
            /// Every one.
            pub const ALL: &'static [$name] = &[$($name::$variant,)*];

            /// Their IRIs, in [`Self::ALL`]'s order.
            pub const IRIS: &'static [&'static str] = &[$(concat!(namespace!($ns), $local),)*];

            /// The one an IRI names, if it is one of these.
            pub fn from_iri(iri: &str) -> Option<Self> {
                // One comparison written out for each: their lengths are known, so most end there.
                $(if iri == concat!(namespace!($ns), $local) {
                    return Some(Self::$variant);
                })*
                None
            }

            pub const fn as_iri(self) -> &'static str {
                Self::IRIS[self as usize]
            }

            pub fn iri(self) -> String {
                self.as_iri().to_owned()
            }
        }
    };
}

named! {
    /// A datatype of the OWL 2 datatype map, `rdfs:Literal`, or `rdf:langString`
    /// (RDF 1.1's datatype of language-tagged literals, read as the language-tagged
    /// part of `rdf:PlainLiteral`).
    Datatype {
        Literal = RDFS "Literal",
        Real = OWL "real",
        Rational = OWL "rational",
        Decimal = XSD "decimal",
        Integer = XSD "integer",
        NonNegativeInteger = XSD "nonNegativeInteger",
        NonPositiveInteger = XSD "nonPositiveInteger",
        PositiveInteger = XSD "positiveInteger",
        NegativeInteger = XSD "negativeInteger",
        Long = XSD "long",
        Int = XSD "int",
        Short = XSD "short",
        Byte = XSD "byte",
        UnsignedLong = XSD "unsignedLong",
        UnsignedInt = XSD "unsignedInt",
        UnsignedShort = XSD "unsignedShort",
        UnsignedByte = XSD "unsignedByte",
        Float = XSD "float",
        Double = XSD "double",
        String = XSD "string",
        NormalizedString = XSD "normalizedString",
        Token = XSD "token",
        Language = XSD "language",
        Name = XSD "Name",
        NcName = XSD "NCName",
        NmToken = XSD "NMTOKEN",
        PlainLiteral = RDF "PlainLiteral",
        LangString = RDF "langString",
        Boolean = XSD "boolean",
        HexBinary = XSD "hexBinary",
        Base64Binary = XSD "base64Binary",
        AnyUri = XSD "anyURI",
        DateTime = XSD "dateTime",
        DateTimeStamp = XSD "dateTimeStamp",
        XmlLiteral = RDF "XMLLiteral",
    }
}

impl Datatype {
    /// The bounds of an integer datatype (`None`: unbounded on that side); `None` for
    /// the others.
    pub fn integer_bounds(self) -> Option<(Option<i128>, Option<i128>)> {
        Some(match self {
            Self::Integer => (None, None),
            Self::NonNegativeInteger => (Some(0), None),
            Self::NonPositiveInteger => (None, Some(0)),
            Self::PositiveInteger => (Some(1), None),
            Self::NegativeInteger => (None, Some(-1)),
            Self::Long => (Some(i64::MIN.into()), Some(i64::MAX.into())),
            Self::Int => (Some(i32::MIN.into()), Some(i32::MAX.into())),
            Self::Short => (Some(i16::MIN.into()), Some(i16::MAX.into())),
            Self::Byte => (Some(i8::MIN.into()), Some(i8::MAX.into())),
            Self::UnsignedLong => (Some(0), Some(u64::MAX.into())),
            Self::UnsignedInt => (Some(0), Some(u32::MAX.into())),
            Self::UnsignedShort => (Some(0), Some(u16::MAX.into())),
            Self::UnsignedByte => (Some(0), Some(u8::MAX.into())),
            _ => return None,
        })
    }

    /// Whether its values are numbers of `owl:real`.
    pub fn is_real(self) -> bool {
        matches!(self, Self::Real | Self::Rational | Self::Decimal)
            || self.integer_bounds().is_some()
    }

    /// The first string region (`text::Region`) its values may be in, for the string
    /// types (each type is a union of the regions from it on).
    pub(crate) fn string_floor(self) -> Option<usize> {
        Some(match self {
            Self::String => 0,
            Self::NormalizedString => 1,
            Self::Token => 2,
            Self::NmToken => 3,
            Self::Name => 4,
            Self::NcName => 5,
            Self::Language => 6,
            _ => return None,
        })
    }
}

named! {
    /// A constraining facet of the datatype map.
    Facet {
        MinInclusive = XSD "minInclusive",
        MaxInclusive = XSD "maxInclusive",
        MinExclusive = XSD "minExclusive",
        MaxExclusive = XSD "maxExclusive",
        Length = XSD "length",
        MinLength = XSD "minLength",
        MaxLength = XSD "maxLength",
        Pattern = XSD "pattern",
        LangRange = RDF "langRange",
    }
}

/// The IRIs of the datatypes and the facets: those a source's ids are looked up by when it
/// can't give an IRI's text, joined at compile time. XML Schema's first, the numbers before all:
/// the ontology reader asks for them one by one.
pub const DATA_IRIS: [&str; Datatype::ALL.len() + Facet::ALL.len()] = {
    let mut out = [""; Datatype::ALL.len() + Facet::ALL.len()];
    let mut i = 0;
    while i < out.len() {
        out[i] = match i.checked_sub(Datatype::IRIS.len()) {
            None => Datatype::IRIS[(i + Datatype::Decimal as usize) % Datatype::IRIS.len()],
            Some(k) => Facet::IRIS[k],
        };
        i += 1;
    }
    out
};

/// The datatypes of XML Schema 1.1 and RDF outside the map whose values XML Schema or RDF fix,
/// so each has a value under every reading: the one list of them. An impossible literal of the
/// XML Schema ones is noticed ([`super::is_ill_typed_outside_map`]).
/// `rdf:langString` is here too: as a datatype of its own it is outside the map, which reads it
/// as part of `rdf:PlainLiteral`.
pub const VALUED_DATATYPES: &[&str] = &[
    concat!(namespace!(XSD), "date"),
    concat!(namespace!(XSD), "time"),
    concat!(namespace!(XSD), "gYearMonth"),
    concat!(namespace!(XSD), "gYear"),
    concat!(namespace!(XSD), "gMonthDay"),
    concat!(namespace!(XSD), "gDay"),
    concat!(namespace!(XSD), "gMonth"),
    concat!(namespace!(XSD), "QName"),
    concat!(namespace!(XSD), "duration"),
    concat!(namespace!(XSD), "yearMonthDuration"),
    concat!(namespace!(XSD), "dayTimeDuration"),
    concat!(namespace!(XSD), "ID"),
    concat!(namespace!(XSD), "IDREF"),
    concat!(namespace!(XSD), "IDREFS"),
    concat!(namespace!(XSD), "NMTOKENS"),
    concat!(namespace!(RDF), "HTML"),
    concat!(namespace!(RDF), "langString"),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether a form that no datatype outside the map has is told ill-typed.
    fn judged(iri: &str) -> bool {
        super::super::is_ill_typed_outside_map(iri, "@@")
    }

    /// Spec (XML Schema 1.1 Part 2 §3.3 and §3.4, the primitive and the other built-in
    /// datatypes, in the specification's order): each has a lexical space, so each is a datatype
    /// of the map, which reads its forms, or is judged beside it.
    #[test]
    fn every_built_in_datatype_is_of_the_map_or_judged() {
        const BUILT_IN: &str = "string boolean decimal float double duration dateTime \
            time date gYearMonth gYear gMonthDay gDay gMonth hexBinary base64Binary anyURI QName NOTATION \
            normalizedString token language NMTOKEN NMTOKENS Name NCName ID IDREF IDREFS \
            ENTITY ENTITIES integer nonPositiveInteger negativeInteger long int short byte \
            nonNegativeInteger unsignedLong unsignedInt unsignedShort unsignedByte \
            positiveInteger yearMonthDuration dayTimeDuration dateTimeStamp";
        assert_eq!(BUILT_IN.split(' ').count(), 19 + 28);
        let missing: Vec<_> = BUILT_IN
            .split(' ')
            .filter(|name| {
                let iri = format!("{}{name}", namespace!(XSD));
                Datatype::from_iri(&iri).is_none() && !judged(&iri)
            })
            .collect();
        assert!(missing.is_empty(), "neither: {missing:?}");
    }

    /// Each XML Schema name of the list is judged, and `xsd:error`, which has no form. A user's
    /// own datatype isn't.
    #[test]
    fn every_valued_xml_schema_datatype_is_judged() {
        for &iri in VALUED_DATATYPES {
            assert_eq!(judged(iri), iri.starts_with(namespace!(XSD)), "{iri}");
        }
        assert!(judged(concat!(namespace!(XSD), "error")));
        assert!(!judged("http://example.com/T"));
    }

    #[test]
    fn iris_round_trip() {
        for &d in Datatype::ALL {
            assert_eq!(Datatype::from_iri(d.as_iri()), Some(d));
        }
        for &f in Facet::ALL {
            assert_eq!(Facet::from_iri(f.as_iri()), Some(f));
        }
        assert_eq!(Datatype::from_iri(concat!(namespace!(XSD), "date")), None);
        assert_eq!(
            Facet::LangRange.as_iri(),
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#langRange"
        );
        assert_eq!(
            Datatype::Integer.as_iri(),
            "http://www.w3.org/2001/XMLSchema#integer"
        );
    }
}
