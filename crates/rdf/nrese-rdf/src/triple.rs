//! Triples and quads, owned and borrowed. They print as N-Triples / N-Quads statements
//! without the final ` .`.

use std::fmt;

use crate::term::{
    GraphName, GraphNameRef, NamedNode, NamedNodeRef, NamedOrBlankNode, NamedOrBlankNodeRef, Term,
    TermRef,
};

/// The deepest a triple term may nest: a triple term's depth is one more than its object's,
/// any other term's is 0 (a subject or predicate holds no triple term). Every walker that
/// takes a term level by level (clone, comparison, hash, drop, the writers, canonical
/// forms) is shown to pass this depth on a thread of 2 MiB of stack in the test profile; a
/// store's own setting may only lower it.
pub const MAX_TRIPLE_TERM_DEPTH: usize = 128;

/// A triple term nested deeper than a store's limit: refused before it is stored or built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a triple term nested {depth} levels deep is deeper than the limit of {limit}")]
pub struct TermTooDeep {
    /// How deep the term nests; where it is counted by reading stored keys, the count stops
    /// one past the limit.
    pub depth: usize,
    pub limit: usize,
}

/// `depth` within `limit`, or the refusal.
pub fn check_triple_depth(depth: usize, limit: usize) -> Result<(), TermTooDeep> {
    match depth <= limit {
        true => Ok(()),
        false => Err(TermTooDeep { depth, limit }),
    }
}

/// How deep `term` nests: 0 for a term that isn't a triple term, else one more than its
/// object's (a subject or predicate holds no triple term). Counted along the objects, without
/// recursion, so a term of any depth is measured on any stack.
pub fn triple_depth(term: TermRef<'_>) -> usize {
    let mut depth = 0;
    let mut term = term;
    while let TermRef::Triple(triple) = term {
        depth += 1;
        term = triple.object.as_ref();
    }
    depth
}

/// [`triple_depth`] of `term` within `limit`, or the refusal.
pub fn check_term_depth(term: TermRef<'_>, limit: usize) -> Result<(), TermTooDeep> {
    check_triple_depth(triple_depth(term), limit)
}

/// An RDF triple (RDF 1.1 Concepts §3.1).
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Triple {
    pub subject: NamedOrBlankNode,
    pub predicate: NamedNode,
    pub object: Term,
}

/// A borrowed [`Triple`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct TripleRef<'a> {
    pub subject: NamedOrBlankNodeRef<'a>,
    pub predicate: NamedNodeRef<'a>,
    pub object: TermRef<'a>,
}

/// A triple in a graph of a dataset (RDF 1.1 Concepts §4).
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Quad {
    pub subject: NamedOrBlankNode,
    pub predicate: NamedNode,
    pub object: Term,
    pub graph_name: GraphName,
}

/// A borrowed [`Quad`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct QuadRef<'a> {
    pub subject: NamedOrBlankNodeRef<'a>,
    pub predicate: NamedNodeRef<'a>,
    pub object: TermRef<'a>,
    pub graph_name: GraphNameRef<'a>,
}

impl Triple {
    pub fn new(
        subject: impl Into<NamedOrBlankNode>,
        predicate: impl Into<NamedNode>,
        object: impl Into<Term>,
    ) -> Self {
        Self {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.into(),
        }
    }

    pub fn in_graph(self, graph_name: impl Into<GraphName>) -> Quad {
        Quad {
            subject: self.subject,
            predicate: self.predicate,
            object: self.object,
            graph_name: graph_name.into(),
        }
    }

    pub fn as_ref(&self) -> TripleRef<'_> {
        TripleRef {
            subject: self.subject.as_ref(),
            predicate: self.predicate.as_ref(),
            object: self.object.as_ref(),
        }
    }
}

impl<'a> TripleRef<'a> {
    pub fn new(
        subject: impl Into<NamedOrBlankNodeRef<'a>>,
        predicate: impl Into<NamedNodeRef<'a>>,
        object: impl Into<TermRef<'a>>,
    ) -> Self {
        Self {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.into(),
        }
    }

    pub fn in_graph(self, graph_name: impl Into<GraphNameRef<'a>>) -> QuadRef<'a> {
        QuadRef {
            subject: self.subject,
            predicate: self.predicate,
            object: self.object,
            graph_name: graph_name.into(),
        }
    }

    pub fn into_owned(self) -> Triple {
        Triple {
            subject: self.subject.into_owned(),
            predicate: self.predicate.into_owned(),
            object: self.object.into_owned(),
        }
    }
}

impl Quad {
    pub fn new(
        subject: impl Into<NamedOrBlankNode>,
        predicate: impl Into<NamedNode>,
        object: impl Into<Term>,
        graph_name: impl Into<GraphName>,
    ) -> Self {
        Self {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.into(),
            graph_name: graph_name.into(),
        }
    }

    pub fn as_ref(&self) -> QuadRef<'_> {
        QuadRef {
            subject: self.subject.as_ref(),
            predicate: self.predicate.as_ref(),
            object: self.object.as_ref(),
            graph_name: self.graph_name.as_ref(),
        }
    }
}

impl<'a> QuadRef<'a> {
    pub fn new(
        subject: impl Into<NamedOrBlankNodeRef<'a>>,
        predicate: impl Into<NamedNodeRef<'a>>,
        object: impl Into<TermRef<'a>>,
        graph_name: impl Into<GraphNameRef<'a>>,
    ) -> Self {
        Self {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.into(),
            graph_name: graph_name.into(),
        }
    }

    pub fn into_owned(self) -> Quad {
        Quad {
            subject: self.subject.into_owned(),
            predicate: self.predicate.into_owned(),
            object: self.object.into_owned(),
            graph_name: self.graph_name.into_owned(),
        }
    }
}

impl From<Quad> for Triple {
    fn from(quad: Quad) -> Self {
        Self {
            subject: quad.subject,
            predicate: quad.predicate,
            object: quad.object,
        }
    }
}

impl<'a> From<QuadRef<'a>> for TripleRef<'a> {
    fn from(quad: QuadRef<'a>) -> Self {
        Self {
            subject: quad.subject,
            predicate: quad.predicate,
            object: quad.object,
        }
    }
}

impl<'a> From<&'a Triple> for TripleRef<'a> {
    fn from(triple: &'a Triple) -> Self {
        triple.as_ref()
    }
}

impl From<TripleRef<'_>> for Triple {
    fn from(triple: TripleRef<'_>) -> Self {
        triple.into_owned()
    }
}

impl<'a> From<&'a Quad> for QuadRef<'a> {
    fn from(quad: &'a Quad) -> Self {
        quad.as_ref()
    }
}

impl From<QuadRef<'_>> for Quad {
    fn from(quad: QuadRef<'_>) -> Self {
        quad.into_owned()
    }
}

impl fmt::Display for TripleRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.subject, self.predicate, self.object)
    }
}

impl fmt::Display for Triple {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_ref().fmt(f)
    }
}

impl fmt::Display for QuadRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.subject, self.predicate, self.object)?;
        if !self.graph_name.is_default_graph() {
            write!(f, " {}", self.graph_name)?;
        }
        Ok(())
    }
}

impl fmt::Display for Quad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_ref().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{BlankNode, Literal};

    #[test]
    fn statements_print_as_n_quads() {
        let triple = Triple::new(
            BlankNode::new_unchecked("s"),
            NamedNode::new_unchecked("http://e/p"),
            Literal::new_simple_literal("o"),
        );
        assert_eq!(triple.to_string(), "_:s <http://e/p> \"o\"");
        let quad = triple
            .clone()
            .in_graph(NamedNode::new_unchecked("http://e/g"));
        assert_eq!(quad.to_string(), "_:s <http://e/p> \"o\" <http://e/g>");
        assert_eq!(Triple::from(quad.clone()), triple);
        assert_eq!(quad.as_ref().into_owned(), quad);
        assert_eq!(
            triple.in_graph(GraphName::DefaultGraph).to_string(),
            "_:s <http://e/p> \"o\""
        );
    }
}
