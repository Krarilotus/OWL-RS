//! The datatypes a literal without a language tag may have, and what a language string without
//! its tag, which earlier versions stored and exported, is read as.

use std::fmt;

use super::{
    Kind, KindRef, Literal, LiteralRef, NamedNode, NamedNodeRef, Term, TermParseError, TermRef,
};
use crate::triple::Triple;
use crate::vocab::rdf;

/// The datatype of a literal without a language tag: any IRI but `rdf:langString` and
/// `rdf:dirLangString`, which a literal has if and only if it has a tag (RDF 1.2 Concepts
/// §3.3). A typed literal is made of one, so [`Self::new`] keeps it from being of those two;
/// [`Self::stored`] doesn't.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Datatype {
    pub(super) iri: NamedNode,
}

/// A borrowed [`Datatype`]. It reads as its IRI; the constants of [`crate::vocab`] that name
/// datatypes are of this type.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct DatatypeRef<'a> {
    pub(super) iri: NamedNodeRef<'a>,
}

impl Datatype {
    /// `iri` unless it is a datatype literals have from their language tag.
    pub fn new(iri: NamedNode) -> Result<Self, TermParseError> {
        DatatypeRef::new(iri.as_ref())?;
        Ok(Self { iri })
    }

    /// Unchecked, for a literal a store already holds or a stored rule names: earlier versions
    /// took `"x"^^rdf:langString`, and it reads as it did. Only [`Self::new`] is for what comes
    /// in anew: `clippy.toml` holds this workspace's callers to that, nothing holds others.
    #[doc(hidden)]
    pub fn stored(iri: NamedNode) -> Self {
        Self { iri }
    }
}

/// Whether `iri` is a datatype literals have from their language tag: the one place that says.
#[inline]
fn needs_tag(iri: NamedNodeRef<'_>) -> bool {
    iri == rdf::LANG_STRING || iri == rdf::DIR_LANG_STRING
}

impl<'a> DatatypeRef<'a> {
    /// `iri` unless it is a datatype literals have from their language tag.
    pub fn new(iri: NamedNodeRef<'a>) -> Result<Self, TermParseError> {
        if needs_tag(iri) {
            return Err(TermParseError {
                what: "datatype of a literal without a language tag",
                text: iri.as_str().to_owned(),
            });
        }
        Ok(Self { iri })
    }

    /// [`Datatype::stored`], borrowed.
    #[doc(hidden)]
    pub const fn stored(iri: NamedNodeRef<'a>) -> Self {
        Self { iri }
    }

    /// Its IRI's text.
    pub const fn as_str(self) -> &'a str {
        self.iri.as_str()
    }

    /// A constant of [`crate::vocab`], which names no language datatype as one of these.
    pub(crate) const fn constant(iri: &'a str) -> Self {
        Self {
            iri: NamedNodeRef::new_unchecked(iri),
        }
    }
}

impl fmt::Display for DatatypeRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.iri.fmt(f)
    }
}

impl From<DatatypeRef<'_>> for Datatype {
    fn from(datatype: DatatypeRef<'_>) -> Self {
        Self {
            iri: datatype.iri.into_owned(),
        }
    }
}

impl<'a> From<DatatypeRef<'a>> for NamedNodeRef<'a> {
    fn from(datatype: DatatypeRef<'a>) -> Self {
        datatype.iri
    }
}

impl PartialEq<DatatypeRef<'_>> for NamedNodeRef<'_> {
    fn eq(&self, other: &DatatypeRef<'_>) -> bool {
        *self == other.iri
    }
}

impl PartialEq<NamedNodeRef<'_>> for DatatypeRef<'_> {
    fn eq(&self, other: &NamedNodeRef<'_>) -> bool {
        self.iri == *other
    }
}

impl TermRef<'_> {
    /// This term with the plain string `"x"` for `"x"^^rdf:langString` or
    /// `"x"^^rdf:dirLangString` without its language tag, itself or inside triple terms at any
    /// depth: no literals, but earlier versions stored and exported them. `None`: it holds
    /// none ([`Self::holds_untagged`]), and stays as it is.
    #[inline]
    pub fn untagged_as_plain(self) -> Option<Term> {
        self.untagged().map(|value| self.around(value))
    }

    /// Whether this term is or holds such a literal. Asked of every new statement.
    #[inline]
    pub fn holds_untagged(&self) -> bool {
        self.untagged().is_some()
    }

    /// The text of the literal without its tag that this term is or holds.
    #[inline]
    fn untagged(&self) -> Option<&str> {
        match self {
            TermRef::Literal(LiteralRef {
                value,
                kind: KindRef::Typed(datatype),
            }) if needs_tag(*datatype) => Some(value),
            TermRef::Triple(triple) => {
                let mut object = &triple.object;
                while let Term::Triple(triple) = object {
                    object = &triple.object;
                }
                match object {
                    Term::Literal(Literal {
                        value,
                        kind: Kind::Typed(datatype),
                    }) if needs_tag(datatype.as_ref()) => Some(value),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// This term's triple terms around the plain string `value`.
    #[cold]
    fn around(self, value: &str) -> Term {
        let (mut innermost, mut around) = (self, Vec::new());
        while let TermRef::Triple(triple) = innermost {
            around.push(triple);
            innermost = triple.object.as_ref();
        }
        let plain = Literal::new_simple_literal(value).into();
        around.into_iter().rev().fold(plain, |object, triple| {
            Triple::new(triple.subject.clone(), triple.predicate.clone(), object).into()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{BaseDirection, BlankNode};
    use crate::vocab::xsd;

    /// Spec (RDF 1.2 Concepts §3.3): a literal has one of the two language datatypes if and
    /// only if it has a language tag, so neither is a datatype to type a literal with; any
    /// other IRI is, one that differs in letter case too.
    #[test]
    fn a_language_datatype_types_no_literal() {
        for iri in [rdf::LANG_STRING, rdf::DIR_LANG_STRING] {
            assert!(DatatypeRef::new(iri).is_err(), "{iri}");
            assert!(Datatype::new(iri.into_owned()).is_err(), "{iri}");
        }
        let other = NamedNode::new_unchecked(format!("{}langstring", rdf::NAMESPACE));
        let literal = Literal::new_typed_literal("a", Datatype::new(other.clone()).unwrap());
        assert_eq!(literal.datatype(), other.as_ref());
    }

    /// Spec ([`TermRef::untagged_as_plain`]): a literal of either language datatype without its
    /// tag is the plain string of its text, alone and as the innermost object of triple terms up
    /// to the deepest; every other term is left as it is, one that only names such a datatype or
    /// has it in its text too.
    #[test]
    #[allow(clippy::disallowed_methods)] // what an earlier version stored
    fn a_language_string_without_its_tag_is_the_plain_string() {
        let node = |name: &str| NamedNode::new_unchecked(format!("urn:{name}"));
        let within = |object: &Term, depth: usize| {
            (0..depth).fold(object.clone(), |object, level| {
                Triple::new(node(&format!("s{level}")), node("p"), object).into()
            })
        };
        let depths = [0, 1, 2, crate::MAX_TRIPLE_TERM_DEPTH];
        for value in ["x", "", "a\0b"] {
            let plain = Term::from(Literal::new_simple_literal(value));
            for datatype in [rdf::LANG_STRING, rdf::DIR_LANG_STRING] {
                let datatype = Datatype::stored(datatype.into_owned());
                let untagged = Term::from(Literal::new_typed_literal(value, datatype));
                for depth in depths {
                    let repaired = within(&untagged, depth).as_ref().untagged_as_plain();
                    assert_eq!(repaired, Some(within(&plain, depth)), "{value:?}, {depth}");
                    assert!(within(&untagged, depth).as_ref().holds_untagged());
                }
            }
        }
        let directed =
            Literal::new_directional_language_tagged_literal("x", "ar", BaseDirection::Rtl);
        for other in [
            Term::from(Literal::new_simple_literal("x")),
            Literal::new_simple_literal(format!("x\"^^{}", rdf::LANG_STRING)).into(),
            Literal::new_typed_literal("x", xsd::TOKEN).into(),
            Literal::new_language_tagged_literal("x", "en")
                .unwrap()
                .into(),
            directed.unwrap().into(),
            Term::from(rdf::LANG_STRING.into_owned()),
            BlankNode::new_unchecked("b").into(),
        ] {
            for depth in depths {
                let term = within(&other, depth);
                assert_eq!(term.as_ref().untagged_as_plain(), None, "{other}, {depth}");
                assert!(!term.as_ref().holds_untagged(), "{other}, {depth}");
            }
        }
    }
}
