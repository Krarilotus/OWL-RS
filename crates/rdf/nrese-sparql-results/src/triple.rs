//! A triple term being read where its parts come in any order (JSON and XML). Its object may
//! be a triple term again, as deep as a store may hold one
//! ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`]): a reader keeps the triples around the one it reads
//! in a vector, so reading a term takes the same stack at any depth.

use nrese_rdf::{NamedOrBlankNode, Term, Triple};

/// A part of a triple.
#[derive(Clone, Copy, Default)]
pub(crate) enum Part {
    #[default]
    Subject,
    Predicate,
    Object,
}

/// A triple whose end hasn't come: the parts read so far, and the one that comes next.
#[derive(Default)]
pub(crate) struct OpenTriple {
    parts: [Option<Term>; 3],
    pub(crate) next: Part,
}

impl OpenTriple {
    /// `term` as the part that came next.
    pub(crate) fn put(&mut self, term: Term) {
        self.parts[self.next as usize] = Some(term);
    }

    /// The triple term, at its end.
    pub(crate) fn close(self) -> Result<Term, String> {
        let [subject, predicate, object] = self.parts;
        // Not by writing the term out: that nests as the term does.
        let subject: NamedOrBlankNode = match subject.ok_or("a triple without subject")? {
            Term::NamedNode(node) => node.into(),
            Term::BlankNode(node) => node.into(),
            _ => return Err("a triple's subject must be an IRI or a blank node".to_owned()),
        };
        let Some(Term::NamedNode(predicate)) = predicate else {
            return Err("a triple's predicate must be an IRI".to_owned());
        };
        let object = object.ok_or("a triple without object")?;
        Ok(Triple::new(subject, predicate, object).into())
    }
}
