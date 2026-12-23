//! `"x"^^rdf:langString` and `"x"^^rdf:dirLangString` are no literals: those datatypes need a
//! language tag (RDF 1.2 Concepts §3.3), so a reader refuses them. Earlier versions stored and
//! exported them. A reader that repairs ([`crate::RdfParser::repairing`]) lets one through where
//! it checks a datatype ([`LanguageStrings::check`]), and its statement leaves the parser with
//! the plain string `"x"` instead ([`nrese_rdf::TermRef::untagged_as_plain`]).
#![allow(clippy::disallowed_methods)] // a datatype already checked, or let through

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_rdf::{Datatype, DatatypeRef, NamedNode, NamedNodeRef, Quad, TermParseError};

/// Gets each repaired statement as it was read, and where: `("line", 12)`, `("byte", 318)`.
type Report = dyn Fn(&Quad, Option<(&'static str, u64)>) + Send + Sync;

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

    pub(crate) fn report(&self, was: &Quad, place: Option<(&'static str, u64)>) {
        if let Some(repair) = &self.0 {
            (repair.report)(was, place);
        }
    }
}

/// The datatype of a literal already read, by its text in the reader's buffer: checked where it
/// was read ([`LanguageStrings::check`]), with its place in the document.
pub(crate) fn read_datatype(iri: &str) -> DatatypeRef<'_> {
    DatatypeRef::stored(NamedNodeRef::new_unchecked(iri))
}
