//! `"x"^^rdf:langString` and `"x"^^rdf:dirLangString` are no literals: those datatypes need a
//! language tag (RDF 1.2 Concepts §3.3), so a reader refuses them. Earlier versions stored and
//! exported them. A reader that repairs ([`crate::RdfParser::repairing`]) lets one through where
//! it checks a datatype ([`LanguageStrings::check`]), and its statement leaves the parser with
//! the plain string `"x"` instead ([`nrese_rdf::TermRef::untagged_as_plain`]).
#![allow(clippy::disallowed_methods)] // a datatype already checked, or let through

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_rdf::{
    Datatype, DatatypeRef, LiteralRef, NamedNode, NamedNodeRef, QuadRef, Term, TermParseError,
    TermRef,
};

/// The refusal of the readers whose messages are fixed texts.
pub(crate) const UNTAGGED: &str = "a language-string datatype without a language tag";

/// Gets the [`start`] of each repaired statement, and the byte the reader had reached after it.
type Report = dyn Fn(String, Option<u64>) + Send + Sync;

/// What a document's readers do with a language string that has no tag: refuse it, or repair it.
#[derive(Debug, Clone, Default)]
pub(crate) struct LanguageStrings(Option<Arc<Repair>>);

struct Repair {
    report: Box<Report>,
    /// Whether a reader let one through: until then no statement is looked at.
    found: AtomicBool,
}

impl fmt::Debug for Repair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Repair").field(&self.found).finish()
    }
}

impl LanguageStrings {
    pub(crate) fn repaired_with(report: Box<Report>) -> Self {
        let found = AtomicBool::new(false);
        Self(Some(Arc::new(Repair { report, found })))
    }

    /// Whether `iri` may be the datatype of a literal without a tag: every reader asks here.
    pub(crate) fn check(&self, iri: &str) -> Result<(), TermParseError> {
        match (DatatypeRef::new(NamedNodeRef::new_unchecked(iri)), &self.0) {
            (Err(_), Some(repair)) => {
                repair.found.store(true, Ordering::Relaxed);
                Ok(())
            }
            (checked, _) => checked.map(drop),
        }
    }

    /// [`Self::check`] of an owned IRI, as the datatype.
    pub(crate) fn datatype(&self, iri: NamedNode) -> Result<Datatype, TermParseError> {
        self.check(iri.as_str())?;
        Ok(Datatype::stored(iri))
    }

    /// Whether a reader let one through, so that each statement from now on is looked at.
    pub(crate) fn found(&self) -> bool {
        let found = |repair: &Arc<Repair>| repair.found.load(Ordering::Relaxed);
        self.0.as_ref().is_some_and(found)
    }

    pub(crate) fn report(&self, start: String, end: Option<u64>) {
        if let Some(repair) = &self.0 {
            (repair.report)(start, end);
        }
    }
}

/// `quad` with the plain string for a language string without its tag, kept in `repaired`.
#[cold]
#[inline(never)]
pub(crate) fn as_plain<'q>(
    quad: QuadRef<'q>,
    repaired: &'q mut Option<(String, Term)>,
) -> QuadRef<'q> {
    let Some(object) = quad.object.untagged_as_plain() else {
        return quad;
    };
    let (_, object) = repaired.insert((start(&quad), object));
    let object = object.as_ref();
    QuadRef { object, ..quad }
}

/// What a report shows of a statement as it was read, whatever its size: up to 100 characters each
/// of its formatted subject, its formatted predicate and the literal's text, then the datatype (a
/// `…` before the literal: it is inside triple terms).
fn start(quad: &QuadRef<'_>) -> String {
    let (mut object, mut within) = (quad.object, "");
    while let TermRef::Triple(triple) = object {
        (object, within) = (triple.object.as_ref(), "… ");
    }
    let TermRef::Literal(literal) = object else {
        unreachable!("a language string was found")
    };
    let (subject, predicate) = (quad.subject.to_string(), quad.predicate.to_string());
    let text = format!("{:.100}", literal.value());
    let (text, datatype) = (LiteralRef::new_simple_literal(&text), literal.datatype());
    format!("{subject:.100} {predicate:.100} {within}{text}^^{datatype}")
}

/// The datatype of a literal already read, by its text in the reader's buffer: checked where it
/// was read ([`LanguageStrings::check`]), with its place in the document.
pub(crate) fn read_datatype(iri: &str) -> DatatypeRef<'_> {
    DatatypeRef::stored(NamedNodeRef::new_unchecked(iri))
}
