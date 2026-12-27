//! Which graphs a set names ([`GraphPatterns`]): graph IRIs, IRI prefixes and the store's
//! default graph, less exclusions, and how an entry of such a set is written.

use nrese_engine::TermId;
use nrese_rdf::{GraphName, Term};

use crate::view::ReadView;

/// A set of graphs: named graphs by IRI or IRI prefix, and whether the store's default
/// graph. Graphs named by blank nodes are never in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphPatterns {
    /// Graph IRIs in the set as they are.
    pub graphs: Vec<String>,
    /// IRI prefixes: every graph whose IRI starts with one is in the set.
    pub prefixes: Vec<String>,
    /// The store's default graph.
    pub default_graph: bool,
    /// Graph IRIs excluded whatever `graphs` and `prefixes` say (an explicit deny).
    pub excluded: Vec<String>,
    /// IRI prefixes excluded the same way.
    pub excluded_prefixes: Vec<String>,
}

fn matches(iri: &str, graphs: &[String], prefixes: &[String]) -> bool {
    graphs.iter().any(|g| g == iri) || prefixes.iter().any(|p| iri.starts_with(p))
}

impl GraphPatterns {
    /// Checks a graph entry: an IRI, or an IRI prefix ending in `*`. The error says what is
    /// wrong with it.
    pub fn check(entry: &str) -> Result<(), String> {
        let iri = entry.strip_suffix('*').unwrap_or(entry);
        let bad = iri.is_empty()
            || iri
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '{' | '}' | '\\'))
            || !iri.contains(':');
        match bad {
            true => Err(format!(
                "'{entry}' is neither a graph IRI nor a prefix ending in '*'"
            )),
            false => Ok(()),
        }
    }

    /// Adds a graph entry to the set.
    pub fn include(&mut self, entry: &str) {
        match entry.strip_suffix('*') {
            Some(prefix) => self.prefixes.push(prefix.to_owned()),
            None => self.graphs.push(entry.to_owned()),
        }
    }

    /// Excludes a graph entry from the set, whatever else it holds.
    pub fn exclude(&mut self, entry: &str) {
        match entry.strip_suffix('*') {
            Some(prefix) => self.excluded_prefixes.push(prefix.to_owned()),
            None => self.excluded.push(entry.to_owned()),
        }
    }

    /// Whether the named graph `iri` is in the set.
    pub fn allows(&self, iri: &str) -> bool {
        matches(iri, &self.graphs, &self.prefixes) && !self.excludes(iri)
    }

    /// Whether the named graph `iri` is excluded, whatever else grants it.
    pub(crate) fn excludes(&self, iri: &str) -> bool {
        matches(iri, &self.excluded, &self.excluded_prefixes)
    }

    /// Whether `graph` is in the set: the default graph, or a named graph by IRI (graphs
    /// named by blank nodes never).
    pub fn allows_graph(&self, graph: &GraphName) -> bool {
        match graph {
            GraphName::DefaultGraph => self.default_graph,
            GraphName::NamedNode(node) => self.allows(node.as_str()),
            GraphName::BlankNode(_) => false,
        }
    }

    /// Whether the graph `id` of `view` is in the set.
    pub fn allows_id<V: ReadView + ?Sized>(&self, view: &V, id: TermId) -> bool {
        if id == TermId::DEFAULT_GRAPH {
            return self.default_graph;
        }
        matches!(view.decode(id), Some(Term::NamedNode(node)) if self.allows(node.as_str()))
    }
}
