//! Full-text search in basic graph patterns, with Blazegraph's vocabulary (what
//! ResearchSpace and other Blazegraph clients send):
//!
//! ```sparql
//! PREFIX bds: <http://www.bigdata.com/rdf/search#>
//! SELECT ?s ?o ?score WHERE {
//!   ?o bds:search "tower bridge" ; bds:relevance ?score ; bds:matchAllTerms "true" .
//!   ?s rdfs:label ?o .
//! }
//! ```
//!
//! | Predicate | Object |
//! |---|---|
//! | `bds:search` | the words to find (a literal); a word ending in `*` matches as a prefix |
//! | `bds:relevance` | a variable: the relevance, an `xsd:double` in (0, 1] |
//! | `bds:rank` | a variable: the rank by relevance, from 1 |
//! | `bds:matchAllTerms` | `"true"`: every word must occur (else any) |
//! | `bds:prefixMatch` | `"true"`: every word matches as a prefix |
//! | `bds:minRelevance` | the least relevance to keep |
//! | `bds:minRank`, `bds:maxRank` | the ranks to keep |
//! | `bds:stem` | a language (`"en"`, `"de"`, ...): words match by their Snowball stem, so `"connect"` finds `connected` and `connection` (an NRESE extension; Blazegraph ignores it) |
//!
//! A value put in for the variable of `bds:relevance` or `bds:rank` (or written there), as
//! for one of `text:query`'s or `luc:score`'s below, keeps the matches whose value it is.
//!
//! The subject is the matched literal: a simple or language-tagged string that occurs as
//! the object of a statement in the graph the pattern reads. The matches start the
//! pattern's joins, so the other triple patterns are read for them only.
//!
//! Under `GRAPH ?g` the search is evaluated per named graph, as SPARQL 1.1 §18.6 evaluates
//! the pattern: a row per matched literal and named graph whose statements have it, `?g`
//! bound to that graph, at the same relevance. `bds:rank`, `bds:minRank` and `bds:maxRank`
//! count within each graph; so there `bds:maxRank` doesn't end the search early (every
//! match is read, for the graphs still below it), while `bds:minRelevance` does.
//!
//! Jena's `text:query` (what Fuseki users send) runs on the same index:
//!
//! ```sparql
//! PREFIX text: <http://jena.apache.org/text#>
//! SELECT ?s ?score ?label WHERE {
//!   (?s ?score ?label) text:query (rdfs:label "tower AND bridge" 10 "lang:en") .
//! }
//! ```
//!
//! The subject is `?s`, or a list of `?s`, the score, the matched literal, its graph and
//! its property (any prefix of them; the graph stays unbound, the property too where the
//! object names it). The object is the query string, or a list of an
//! optional property, the query string, an optional limit on the matched literals (objects
//! of the property, if one is given), and
//! `"lang:xx"` for the literals' language (other `name:value` options are ignored). The
//! query string is read as Lucene's syntax as far as the index goes: words, phrases in
//! double quotes, `word*` prefixes and fuzzy `word~` (two edits) or `word~1`; `AND` between
//! words makes every word needed (else any); words after `NOT` or `-` are excluded (a phrase
//! after them is dropped); `OR`, `+`, field names and boosts (`^`) are dropped. Without a
//! property, a literal matches as the
//! object of any property (Jena uses the index's default field). The score is the
//! relevance as for `bds:` (the best match has 1), not Lucene's.
//!
//! GraphDB's legacy Lucene predicates likewise: `?x luc:anyIndex "query"` finds the
//! resources with a literal matching the query (Lucene's syntax as above), and
//! `?x luc:score ?s` binds the relevance. The index name is not looked up: there is one
//! index, over every string literal.

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;

use std::collections::{HashMap, HashSet};

use nrese_engine::{GraphSelector, QuadPattern, TermId, TextQuery, TextScope};
use nrese_rdf::{Literal, NamedNode, Term, Variable, vocab::rdf};
use nrese_sparql_syntax::algebra::Expression;
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};

use nrese_exec::{IdTable, Reservation, UNDEF};

use crate::dataset::GraphSet;

use super::{Context, GraphScope, NativeResult, Solutions};

const BDS: &str = "http://www.bigdata.com/rdf/search#";
const JENA_QUERY: &str = "http://jena.apache.org/text#query";
const LUC: &str = "http://www.ontotext.com/owlim/lucene#";

/// A search: what its literal, relevance and rank are bound to, and its options. Each of
/// the three is a variable, or the value put in for one, which the match's must be.
#[derive(Debug, Clone)]
pub(super) struct Search {
    matched: TermPattern,
    query: TextQuery,
    relevance: Option<TermPattern>,
    rank: Option<TermPattern>,
    min_relevance: Option<f64>,
    min_rank: Option<usize>,
    max_rank: Option<usize>,
    /// Only literals in this language (`text:query`'s `"lang:xx"`).
    language: Option<String>,
    /// Only literals that are objects of this property (`text:query`'s property).
    property: Option<NamedNode>,
    /// What joins a `text:query`'s literal to its subject (`?s <property> ?literal`): read as
    /// stored statements, whatever the property.
    lookup: Option<TriplePattern>,
}

impl Search {
    fn new(matched: TermPattern, text: String) -> Self {
        Self {
            matched,
            query: TextQuery {
                text,
                all_words: false,
                prefix: false,
                stem: None,
            },
            relevance: None,
            rank: None,
            min_relevance: None,
            min_rank: None,
            max_rank: None,
            language: None,
            property: None,
            lookup: None,
        }
    }

    /// What the literal, the relevance and the rank are asked as.
    fn outputs(&self) -> [Option<&TermPattern>; 3] {
        [
            Some(&self.matched),
            self.relevance.as_ref(),
            self.rank.as_ref(),
        ]
    }

    /// The columns of its rows: the outputs' variables, each once.
    fn vars(&self) -> Vec<Variable> {
        let mut vars = Vec::new();
        for output in self.outputs().into_iter().flatten() {
            if let TermPattern::Variable(v) = output
                && !vars.contains(v)
            {
                vars.push(v.clone());
            }
        }
        vars
    }
}

/// The variable or value a search's output is asked as; `None` for a blank node.
fn output(term: &TermPattern) -> Option<TermPattern> {
    (!matches!(term, TermPattern::BlankNode(_))).then(|| term.clone())
}

/// The local name of a `bds:` predicate.
fn bds(triple: &TriplePattern) -> Option<&str> {
    match &triple.predicate {
        NamedNodePattern::NamedNode(n) => n.as_str().strip_prefix(BDS),
        NamedNodePattern::Variable(_) => None,
    }
}

/// The variable a pattern's subject is (a blank node is one too).
fn subject_variable(term: &TermPattern) -> Option<Variable> {
    match term {
        TermPattern::Variable(v) => Some(v.clone()),
        TermPattern::BlankNode(b) => Some(nrese_sparql_syntax::internal::blank_variable(b)),
        _ => None,
    }
}

/// Whether `triple` is part of a search: a `bds:` predicate whose subject some
/// `bds:search` in `triples` searches for, or a `text:query`.
pub(super) fn is_search(triple: &TriplePattern, triples: &[TriplePattern]) -> bool {
    is_jena(triple)
        || luc(triple) == Some("score")
        || (bds(triple).is_some()
            && triples.iter().any(|t| {
                bds_search(t).is_some_and(|(v, _)| Some(v) == subject_variable(&triple.subject))
            }))
}

/// Whether `iri` is a search vocabulary's: a predicate the query writes with it is a search
/// (or its option). Only the query, the request or evaluation puts one in a predicate:
/// preparation's rewrites (QL, canonical names) never make or unmake one.
pub(super) fn names_search(iri: &str) -> bool {
    iri == JENA_QUERY || iri.starts_with(BDS) || iri.starts_with(LUC)
}

/// Whether `iri` is a search's call, not its option: `bds:search`, `text:query` or an index.
pub(super) fn names_call(iri: &str) -> bool {
    let option = iri.strip_prefix(BDS).is_some_and(|name| name != "search");
    names_search(iri) && !option && iri.strip_prefix(LUC) != Some("score")
}

/// Whether `triple` is a statement's though it names an option: no search gives its score to a blank node.
pub(super) fn is_stated(triple: &TriplePattern) -> bool {
    luc(triple) == Some("score") && matches!(triple.object, TermPattern::BlankNode(_))
}

/// Whether a pattern with the predicate `iri` finds a literal as its subject: a text search's
/// `bds:search`, or a vector search's `nrv:near`. (`text:query` and `luc:` find resources.)
pub fn finds_literal(iri: &str) -> bool {
    iri.strip_prefix(BDS) == Some("search")
        || iri.strip_prefix(nrese_engine::vector::NAMESPACE) == Some("near")
}

/// Whether a query is evaluated as written: asked so in `options`, or its pattern may hold a
/// search anywhere, in an `EXISTS` too. A search reads the group it is written in whole,
/// which the rewrites and routes that move triple patterns between groups don't know.
/// "May": a triple pattern whose predicate is a search vocabulary's IRI, whatever its
/// object, or a variable a value is put in for at evaluation, whatever that value's source
/// (the query, the data, an expression): a pre-bound one, or one in a `LATERAL`'s right
/// side or an `EXISTS` that evaluation substitutes ([`joined`]: not one it joins; with OWL 2
/// QL rewriting on, which reshapes an `EXISTS` after this is decided, any `EXISTS`).
/// Elsewhere a variable predicate is joined, never put in, so it reads stored statements
/// however the query is planned.
pub(super) fn as_written(
    pattern: &nrese_sparql_syntax::algebra::GraphPattern,
    options: &crate::QueryOptions,
) -> bool {
    use nrese_sparql_syntax::{algebra::GraphPattern, visit::Node};
    let pre_bound = options.pre_bound.as_deref();
    let may_search = |patterns: &[TriplePattern], substituted: bool| {
        patterns.iter().any(|t| match &t.predicate {
            NamedNodePattern::NamedNode(n) => names_search(n.as_str()),
            NamedNodePattern::Variable(v) => {
                substituted || pre_bound.is_some_and(|values| values.contains_key(v))
            }
        })
    };
    let substituted = |inner: &GraphPattern| {
        inner.find(&mut |node| {
            matches!(node, Node::Pattern(GraphPattern::Bgp { patterns }) if may_search(patterns, true))
        })
    };
    options.as_written
        || super::sideways::root(pattern).find(&mut |node| match node {
            Node::Pattern(GraphPattern::Bgp { patterns }) => may_search(patterns, false),
            Node::Pattern(GraphPattern::Lateral { right, .. }) => substituted(right),
            Node::Expression(Expression::Exists(inner)) => {
                (options.ql.is_some() || !joined(inner)) && substituted(inner)
            }
            _ => false,
        })
}

/// Whether `pattern`, as evaluation reads it (what the request puts in is in it), may hold a
/// search ([`as_written`]'s "may").
pub(crate) fn may_hold(pattern: &nrese_sparql_syntax::algebra::GraphPattern) -> bool {
    as_written(pattern, &crate::QueryOptions::default())
}

/// Whether evaluation joins `EXISTS { pattern }` to its rows, whatever they bind, instead of
/// putting each row's values in: below its filters only triple patterns, paths, `VALUES`,
/// joins, unions and `GRAPH`, which `exists::correlation_safe` always passes, and which the
/// rewrites keep so. Not one that draws, which is evaluated for each row; nor a triple term
/// with variables, which preparation takes apart into a `BIND` and a `FILTER` after this is
/// decided.
fn joined(pattern: &nrese_sparql_syntax::algebra::GraphPattern) -> bool {
    use nrese_sparql_syntax::algebra::GraphPattern;
    if super::triple_terms::has_open(pattern) || pattern.find(&mut super::pushdown::draw) {
        return false;
    }
    fn plain(pattern: &GraphPattern) -> bool {
        match pattern {
            GraphPattern::Bgp { .. } | GraphPattern::Path { .. } | GraphPattern::Values { .. } => {
                true
            }
            GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
                inputs.iter().all(plain)
            }
            GraphPattern::Graph { inner, .. } => plain(inner),
            _ => false,
        }
    }
    match pattern {
        GraphPattern::Filter { inner, .. } => joined(inner),
        pattern => plain(pattern),
    }
}

/// A `text:query`, or a GraphDB `luc:` search (`?x luc:index "query"`).
pub(super) fn is_jena(triple: &TriplePattern) -> bool {
    matches!(&triple.predicate, NamedNodePattern::NamedNode(n) if n.as_str() == JENA_QUERY)
        || (luc(triple).is_some_and(|name| !matches!(name, "score" | "snippet"))
            && matches!(triple.object, TermPattern::Literal(_)))
}

pub(super) fn invokes_search(triples: &[TriplePattern]) -> bool {
    jena(triples, 0).is_some() || triples.iter().any(|triple| bds_search(triple).is_some())
}

fn bds_search(triple: &TriplePattern) -> Option<(Variable, &Literal)> {
    let (Some("search"), TermPattern::Literal(text)) = (bds(triple), &triple.object) else {
        return None;
    };
    Some((subject_variable(&triple.subject)?, text))
}

/// The local name of a `luc:` predicate.
fn luc(triple: &TriplePattern) -> Option<&str> {
    match &triple.predicate {
        NamedNodePattern::NamedNode(n) => n.as_str().strip_prefix(LUC),
        NamedNodePattern::Variable(_) => None,
    }
}

/// The searches among `triples`, the other triple patterns, and the variables made here for
/// what a search leaves unnamed, which are no variables of the query; `None` if there is no
/// search.
pub(super) fn split(triples: &[TriplePattern]) -> Option<Parts> {
    split_from(triples, 0)
}

/// The name and the term that `conjunct` holds together: `sameTerm(?x, term)`, or `!BOUND(?x)` or that.
pub(super) fn held(conjunct: &Expression) -> Option<(&Variable, TermPattern)> {
    let (same, asked) = match conjunct {
        Expression::Or(unbound, same) => match &**unbound {
            Expression::Not(bound) => match &**bound {
                Expression::Bound(v) => (&**same, Some(v)),
                _ => return None,
            },
            _ => return None,
        },
        same => (same, None),
    };
    let Expression::SameTerm(x, term) = same else {
        return None;
    };
    let (Expression::Variable(x), term) = (&**x, &**term) else {
        return None;
    };
    let term = match term {
        Expression::Variable(v) => TermPattern::Variable(v.clone()),
        Expression::NamedNode(n) if !internal::is_constant(n.as_str()) => n.clone().into(),
        _ => return None,
    };
    asked.is_none_or(|v| v == x).then_some((x, term))
}

/// Whether a conjunct of `expression` holds two names together ([`held`]).
pub(super) fn holds(expression: &Expression) -> bool {
    let mut conjuncts = Vec::new();
    super::pushdown::conjuncts_of(expression, &mut conjuncts);
    conjuncts.into_iter().any(|c| held(c).is_some())
}

/// Writes one name for each two that `filters` hold together, in the lookups of `searches` and in
/// `triples`, which bind both; those conditions are done. Each name that is gone, with its term. One
/// that a search itself or `seed` gives, or that stands as a predicate, stays.
fn one_name(
    searches: &mut [Search],
    triples: &mut [TriplePattern],
    seed: Option<&Solutions>,
    filters: &mut Vec<(&Expression, Vec<Variable>)>,
) -> Vec<(Variable, TermPattern)> {
    if filters.is_empty() {
        return Vec::new();
    }
    let mut stays: HashSet<Variable> = searches.iter().flat_map(Search::vars).collect();
    stays.extend(seed.into_iter().flat_map(|rows| rows.vars.iter().cloned()));
    let lookups = searches.iter_mut().filter_map(|s| s.lookup.as_mut());
    let mut all: Vec<_> = lookups.chain(triples.iter_mut()).collect();
    let mut bound = HashSet::new();
    for triple in &all {
        bound.extend([&triple.subject, &triple.object].into_iter().cloned());
        if let NamedNodePattern::Variable(v) = &triple.predicate {
            stays.insert(v.clone());
        }
    }
    let (mut names, mut order) = (HashMap::<TermPattern, TermPattern>::new(), Vec::new());
    // The term that stands for `term` in the end: a step for each name that went before it.
    fn last<'a>(
        names: &'a HashMap<TermPattern, TermPattern>,
        mut term: &'a TermPattern,
    ) -> &'a TermPattern {
        while let Some(next) = names.get(term) {
            term = next;
        }
        term
    }
    filters.retain(|(conjunct, _)| {
        let Some((x, term)) = held(conjunct) else {
            return true;
        };
        let gone = TermPattern::from(x.clone());
        let known = !matches!(term, TermPattern::Variable(_)) || bound.contains(&term);
        let term = last(&names, &term).clone();
        if stays.contains(x)
            || !known
            || !bound.contains(&gone)
            || names.contains_key(&gone)
            || term == gone
        {
            return true;
        }
        names.insert(gone, term);
        order.push(x.clone());
        false
    });
    for end in (all.iter_mut()).flat_map(|t| [&mut t.subject, &mut t.object]) {
        if names.contains_key(end) {
            *end = last(&names, end).clone();
        }
    }
    let term = |x: &Variable| last(&names, &TermPattern::from(x.clone())).clone();
    order.into_iter().map(|x| (x.clone(), term(&x))).collect()
}

/// What [`split`] gives.
type Parts = (Vec<Search>, Vec<TriplePattern>, Vec<Variable>);

/// The searches among `patterns` and the other triples of all of them, each pattern [`split`]
/// on its own: a search reads the options and lists of the pattern it is written in only.
pub(super) fn split_each(patterns: &[&[TriplePattern]]) -> Parts {
    let mut all = Parts::default();
    for triples in patterns {
        match split_from(triples, all.0.len()) {
            Some((searches, rest, private)) => {
                all.0.extend(searches);
                all.1.extend(rest);
                all.2.extend(private);
            }
            None => all.1.extend_from_slice(triples),
        }
    }
    all
}

/// [`split`] after `before` other searches, whose made variables these don't share.
fn split_from(triples: &[TriplePattern], before: usize) -> Option<Parts> {
    if !triples
        .iter()
        .any(|t| is_jena(t) || bds_search(t).is_some())
    {
        return None;
    }
    let (mut searches, triples, private) = match jena(triples, before) {
        Some((searches, rest, private)) => (searches, std::borrow::Cow::Owned(rest), private),
        None => (Vec::new(), std::borrow::Cow::Borrowed(triples), Vec::new()),
    };
    let jena_searches = searches.len();
    for triple in triples.iter() {
        if let Some((matched, text)) = bds_search(triple) {
            let matched = TermPattern::Variable(matched);
            searches.push(Search::new(matched, text.value().to_owned()));
        }
    }
    if searches.is_empty() {
        return None;
    }
    let mut rest = Vec::new();
    for triple in triples.iter() {
        let search = subject_variable(&triple.subject).and_then(|v| {
            searches[jena_searches..]
                .iter_mut()
                .find(|s| s.matched == TermPattern::Variable(v.clone()))
        });
        let (Some(name), Some(search)) = (bds(triple), search) else {
            rest.push(triple.clone());
            continue;
        };
        let literal = match &triple.object {
            TermPattern::Literal(l) => Some(l.value()),
            _ => None,
        };
        let yes = literal.is_some_and(|l| l.eq_ignore_ascii_case("true"));
        match name {
            "search" => {}
            "relevance" => search.relevance = output(&triple.object),
            "rank" => search.rank = output(&triple.object),
            "matchAllTerms" => search.query.all_words = yes,
            "prefixMatch" => search.query.prefix = yes,
            "minRelevance" => search.min_relevance = literal.and_then(|l| l.parse().ok()),
            "minRank" => search.min_rank = literal.and_then(|l| l.parse().ok()),
            "maxRank" => search.max_rank = literal.and_then(|l| l.parse().ok()),
            "stem" => search.query.stem = literal.map(str::to_owned),
            // Options this implementation doesn't have are ignored, as Blazegraph ignores
            // what it doesn't know.
            _ => {}
        }
    }
    Some((searches, rest, private))
}

/// Which of `triples` their searches take ([`split`]: calls, options, lists), by place; and the
/// variables the searches bind in every row, a blank node as the one it stands for.
pub(super) fn taken(triples: &[TriplePattern]) -> (Vec<bool>, Vec<Variable>) {
    let Some((searches, left, _)) = split(triples) else {
        return (vec![false; triples.len()], Vec::new());
    };
    let mut left = left.iter().peekable();
    let own = triples.iter().map(|t| left.next_if_eq(&t).is_none());
    let lookups = searches.iter().filter_map(|s| s.lookup.as_ref());
    let bound = lookups.flat_map(super::triple_variables);
    let bound = bound.chain(searches.iter().flat_map(Search::vars));
    (own.collect(), bound.collect())
}

/// The items of the RDF list `head` as the parser writes `( ... )` in a pattern
/// (`rdf:first` and `rdf:rest` triples on blank nodes), and the indexes of those triples;
/// `None` if `head` isn't such a list.
fn list(head: &TermPattern, triples: &[TriplePattern]) -> Option<(Vec<TermPattern>, Vec<usize>)> {
    let (mut items, mut used) = (Vec::new(), Vec::new());
    let mut node = head.clone();
    loop {
        match &node {
            TermPattern::NamedNode(n) if n.as_str() == rdf::NIL.as_str() => {
                return Some((items, used));
            }
            TermPattern::BlankNode(_) => {}
            _ => return None,
        }
        let link = |property: &str| {
            triples.iter().position(|t| {
                t.subject == node
                    && matches!(&t.predicate, NamedNodePattern::NamedNode(p) if p.as_str() == property)
            })
        };
        let (first, rest) = (link(rdf::FIRST.as_str())?, link(rdf::REST.as_str())?);
        // A node met again closes a cycle (`_:a rdf:rest _:a`): not a list, as one
        // without `rdf:nil` isn't.
        if used.contains(&rest) {
            return None;
        }
        items.push(triples[first].object.clone());
        used.extend([first, rest]);
        node = triples[rest].object.clone();
    }
}

/// Jena's query string as this index's query (module docs), and whether every word is
/// needed.
fn lucene(text: &str) -> (String, bool) {
    let (mut out, mut all_words, mut negate_next) = (Vec::new(), false, false);
    // Phrases stay whole: split outside double quotes only.
    for (i, part) in text.split('"').enumerate() {
        if i % 2 == 1 {
            // A phrase after `-` or `NOT` is dropped: the index excludes words only.
            if !std::mem::take(&mut negate_next) {
                out.push(format!("\"{part}\""));
            }
            continue;
        }
        for token in part.split_whitespace() {
            match token {
                "AND" | "&&" => all_words = true,
                "OR" | "||" => {}
                "NOT" | "!" | "-" => negate_next = true,
                _ => {
                    let negated = std::mem::take(&mut negate_next) || token.starts_with('-');
                    let token = token.trim_start_matches(['+', '-']);
                    // A field name and boosts go; fuzziness stays.
                    let token = token.rsplit_once(':').map_or(token, |(_, word)| word);
                    let token = token.split('^').next().unwrap_or_default();
                    if !token.is_empty() {
                        out.push(match negated {
                            true => format!("-{token}"),
                            false => token.to_owned(),
                        });
                    }
                }
            }
        }
        // A `-` right before a phrase.
        if part.ends_with('-') {
            negate_next = true;
        }
    }
    (out.join(" "), all_words)
}

/// The `text:query` patterns among `triples` as searches with their lookups, the other triple
/// patterns, and the variables made for a literal or property without a name; `None` if
/// there is none.
fn jena(triples: &[TriplePattern], before: usize) -> Option<Parts> {
    let (mut searches, mut consumed) = (Vec::new(), Vec::new());
    let mut private = Vec::new();
    for (index, triple) in triples.iter().enumerate().filter(|(_, t)| is_jena(t)) {
        let n = before + searches.len();
        let mut fresh = |what: &str| {
            let made = nrese_sparql_syntax::internal::variable(&format!("text-{what}"), n);
            private.push(made.clone());
            made
        };
        // The subject: ?s, or (?s ?score ?literal ?graph ?property).
        let (outputs, used) = list(&triple.subject, triples)
            .unwrap_or_else(|| (vec![triple.subject.clone()], Vec::new()));
        consumed.extend(used);
        let subject = outputs.first().cloned()?;
        // The object: "query", or (property? "query" limit? "name:value"*).
        let (arguments, used) = list(&triple.object, triples)
            .unwrap_or_else(|| (vec![triple.object.clone()], Vec::new()));
        consumed.extend(used);
        let mut arguments = arguments.into_iter();
        let (property, query) = match arguments.next()? {
            TermPattern::NamedNode(property) => (Some(property), arguments.next()?),
            query => (None, query),
        };
        let TermPattern::Literal(text) = query else {
            return None;
        };
        let (text, all_words) = lucene(text.value());
        let literal = outputs
            .get(2)
            .and_then(output)
            .unwrap_or_else(|| TermPattern::Variable(fresh("literal")));
        let mut search = Search::new(literal.clone(), text);
        search.query.all_words = all_words;
        search.relevance = outputs.get(1).and_then(output);
        search.property = property.clone();
        // GraphDB: the score is a statement on the subject.
        if luc(triple).is_some()
            && let Some(score) = triples.iter().position(|t| {
                luc(t) == Some("score") && t.subject == subject && output(&t.object).is_some()
            })
        {
            search.relevance = output(&triples[score].object);
            consumed.push(score);
        }
        for argument in arguments {
            let TermPattern::Literal(value) = argument else {
                continue;
            };
            let value = value.value();
            if let Ok(limit) = value.parse::<usize>() {
                search.max_rank = Some(limit);
            } else if let Some(language) = value.strip_prefix("lang:") {
                search.language = Some(language.to_owned());
            }
        }
        // The property: given, or any (bound to the fifth output if asked for).
        let predicate: NamedNodePattern = match (property, outputs.get(4).and_then(output)) {
            (Some(p), _) | (None, Some(TermPattern::NamedNode(p))) => {
                NamedNodePattern::NamedNode(p)
            }
            (None, Some(TermPattern::Variable(v))) => NamedNodePattern::Variable(v),
            // A value put in that is no IRI: no property.
            (None, Some(_)) => {
                NamedNodePattern::NamedNode(nrese_sparql_syntax::internal::no_term())
            }
            (None, None) => NamedNodePattern::Variable(fresh("property")),
        };
        search.lookup = Some(TriplePattern {
            subject,
            predicate,
            object: literal,
        });
        consumed.push(index);
        searches.push(search);
    }
    let searches = (!searches.is_empty()).then_some(searches)?;
    let rest = triples
        .iter()
        .enumerate()
        .filter(|(i, _)| !consumed.contains(i))
        .map(|(_, t)| t.clone())
        .collect();
    Some((searches, rest, private))
}

/// What a search ranks or selects among ([`crate::SearchScope`]): the dictionary's whole
/// index, or the corpus of these graphs as the reader sees them (`None`: no graph is in
/// scope, nothing matches). A list of graphs is a copy charged to the query's budget, with
/// its reservation (bound before the scope, so that it goes after the copy).
pub(super) enum SearchIn {
    Global,
    Reader(Option<(Option<Reservation>, TextScope)>),
}

/// An output's number, and its column or the value put in ([`Context::places`]).
type Place = (usize, Result<usize, Option<u64>>);

impl Context<'_> {
    /// The rows of a basic graph pattern as [`split`] took it apart, joined to those
    /// of `seed`; the variables made for the searches are dropped at the end. The searches run
    /// first, whatever the seed, and their tables and the seed's are made one by a rule: what
    /// stands between two tables restricts them before they meet, and no join makes more rows
    /// than its two tables hold while another step is left. So the triple patterns between
    /// tables are read first, the fewest statements first, each from the longest waiting table
    /// it touches. Another table it touches is joined to that one before, if to no more rows
    /// than the other has: a table of one row meets one of many so, and one of many rows reads
    /// the pattern first. What nothing ties is joined last. Two searches a statement links
    /// read the link before they are paired; under `GRAPH ?g` both bind the graph, but their
    /// lookups still stand between them; a search on its own has no table to meet. The
    /// patterns are stored statements, a search's lookup too, whatever its property.
    ///
    /// Which triples are one search is decided by now, so two names that a condition of `filters`
    /// holds together are one here ([`one_name`]).
    pub(super) fn searched(
        &self,
        (mut searches, mut triples, private): (Vec<Search>, Vec<TriplePattern>, Vec<Variable>),
        seed: Option<Solutions>,
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
    ) -> NativeResult<Solutions> {
        let named = one_name(&mut searches, &mut triples, seed.as_ref(), filters);
        // The other conditions wait for the whole pattern: a search may leave what they read unbound.
        let found = self.found_together((searches, triples, private), seed)?;
        named.into_iter().try_fold(found, |rows, (x, term)| {
            let id = match &term {
                TermPattern::NamedNode(n) => Some(self.id(&Term::from(n.clone()))?),
                _ => None,
            };
            let growth = rows.table.len().saturating_mul(8);
            self.reshaped(rows, growth, |mut rows| {
                let column = match (&term, id) {
                    (_, Some(id)) => vec![id; rows.table.len()],
                    (TermPattern::Variable(v), _) => {
                        let at = rows.column(v).expect("a triple binds it");
                        rows.table.column(at).to_vec()
                    }
                    _ => unreachable!("a name is held to a variable or an IRI"),
                };
                rows.table.push_column(column);
                rows.vars.push(x);
                rows
            })
        })
    }

    fn found_together(
        &self,
        (searches, mut triples, private): (Vec<Search>, Vec<TriplePattern>, Vec<Variable>),
        seed: Option<Solutions>,
    ) -> NativeResult<Solutions> {
        let mut tables = Vec::with_capacity(searches.len() + 1);
        for search in &searches {
            let start = std::time::Instant::now();
            let found = self.search(search)?;
            if self.trace.is_some() {
                let rows = found.table.len();
                self.note("text search", format!("{search:?}"), None, rows, start);
            }
            tables.push(found);
            triples.extend(search.lookup.clone());
        }
        tables.extend(seed);
        // One table meets no other: its triples are read as they stand.
        let mut rest = Vec::new();
        if tables.len() == 1 {
            std::mem::swap(&mut rest, &mut triples);
        }
        let touches =
            |rows: &Solutions, vars: &[Variable]| vars.iter().any(|v| rows.column(v).is_some());
        // Whether each lies beside the tables, not between them, its statements and variables.
        let mut patterns: Vec<_> = (triples.into_iter())
            .map(|t| ((false, 0), super::triple_variables(&t), t))
            .collect();
        let full = |tables: &[Solutions]| tables.iter().all(|t| !t.table.is_empty());
        if tables.len() > 1 && full(&tables) {
            for (order, _, triple) in &mut patterns {
                order.1 = self.scan_pattern(triple).map_or(0, |s| {
                    self.snapshot.estimate_in(self.model, &s.quad_pattern())
                });
            }
            // Beside them: at most one variable is a table's or another pattern's between them.
            // Each variable with how many hold it, a table as two, a pattern once; and the places
            // of each pattern's own, three at most.
            let mut held: Vec<(&Variable, usize)> = Vec::with_capacity(4 * patterns.len());
            held.extend(tables.iter().flat_map(|t| &t.vars).map(|v| (v, 2)));
            let mut own = Vec::with_capacity(patterns.len());
            for (_, vars, _) in &patterns {
                let (mut count, mut places) = (0, [0; 3]);
                for v in vars {
                    let known = held.iter().position(|(other, _)| *other == v);
                    let at = known.unwrap_or(held.len());
                    if known.is_none() {
                        held.push((v, 0));
                    }
                    if !places[..count].contains(&at) {
                        places[count] = at;
                        count += 1;
                        held[at].1 += 1;
                    }
                }
                own.push((count, places));
            }
            let mut held: Vec<usize> = held.into_iter().map(|(_, holders)| holders).collect();
            let mut left = usize::MAX;
            while left != patterns.iter().filter(|p| !p.0.0).count() {
                self.check()?;
                left = patterns.iter().filter(|p| !p.0.0).count();
                for ((order, _, _), (count, places)) in patterns.iter_mut().zip(&own) {
                    let places = &places[..*count];
                    if !order.0 && places.iter().filter(|&&at| held[at] > 1).count() < 2 {
                        order.0 = true;
                        places.iter().for_each(|&at| held[at] -= 1);
                    }
                }
            }
        }
        while tables.len() > 1 && full(&tables) {
            let next = (0..patterns.len())
                .filter(|&at| tables.iter().any(|t| touches(t, &patterns[at].1)))
                .min_by_key(|&at| patterns[at].0);
            let Some(next) = next else { break };
            let (_, vars, next) = patterns.remove(next);
            let at = tables.iter().position(|t| touches(t, &vars)).expect("one");
            let mut from = at + 1;
            while let Some(other) = (from..tables.len()).find(|&i| touches(&tables[i], &vars)) {
                let most = tables[other].table.len();
                from = other + usize::from(!self.meet(&mut tables, at, other, most)?);
            }
            let table = tables.remove(at);
            tables.push(self.stated_from(table, &[next], &mut Vec::new())?);
        }
        // An empty table first, then those that share the most variables, the fewest pairs. While
        // a third can restrict them, two are joined only for no more rows than the larger has;
        // where none can be, for twice as many, and so on: the least growth first.
        let mut times = 1usize;
        while tables.len() > 1 {
            let two = (1..tables.len()).flat_map(|b| (0..b).map(move |a| (a, b)));
            let mut pairs: Vec<_> = two
                .map(|(a, b)| {
                    let shared = super::shared_columns(&tables[a], &tables[b]).0.len();
                    let (rows, others) = (tables[a].table.len(), tables[b].table.len());
                    let (all, larger) = (rows.saturating_mul(others), rows.max(others));
                    ((all > 0, std::cmp::Reverse(shared), all), larger, a, b)
                })
                .collect();
            pairs.sort_unstable();
            let mut met = false;
            for &((_, _, all), larger, a, b) in &pairs {
                let most = larger.saturating_mul(times);
                let bound = pairs.len() > 1 && all > most;
                let most = if bound { most } else { usize::MAX };
                if self.meet(&mut tables, a, b, most)? {
                    met = true;
                    break;
                }
            }
            times = if met { 1 } else { times.saturating_mul(2) };
        }
        let last = tables.pop().expect("a search's table");
        rest.extend(patterns.into_iter().map(|(_, _, triple)| triple));
        let result = self.stated_from(last, &rest, &mut Vec::new())?;
        if private.is_empty() {
            return Ok(result);
        }
        let named: Vec<Variable> = result
            .vars
            .iter()
            .filter(|v| !private.contains(v))
            .cloned()
            .collect();
        self.project(result, &named)
    }

    /// Joins the table at `b` to the one at `a`, before it, if that makes no more than `most`
    /// rows; else both stay as they were, and it answers `false`.
    fn meet(
        &self,
        tables: &mut Vec<Solutions>,
        a: usize,
        b: usize,
        most: usize,
    ) -> NativeResult<bool> {
        let Some(joined) = self.joined(&tables[a], &tables[b], most)? else {
            return Ok(false);
        };
        self.consumed(tables.remove(b));
        self.consumed(tables.remove(a));
        tables.insert(a, self.produced(joined)?);
        Ok(true)
    }

    /// Where each output of `search` goes in a row over `vars` ([`Search::vars`]), once for all
    /// its matches: its number, and its column or else the value put in (`None`: no literal,
    /// so no match's). None unless something is `found`: a value put in is held for matches.
    fn places(&self, search: &Search, vars: &[Variable], found: bool) -> NativeResult<Vec<Place>> {
        let mut places = Vec::with_capacity(3);
        for (at, output) in search.outputs().into_iter().enumerate() {
            let Some(output) = output.filter(|_| found) else {
                continue;
            };
            let place = match output {
                TermPattern::Variable(v) => {
                    let column = vars.iter().position(|named| named == v);
                    Ok(column.expect("an output's column"))
                }
                TermPattern::Literal(given) => Err(Some(self.id(&Term::from(given.clone()))?)),
                _ => Err(None),
            };
            places.push((at, place));
        }
        Ok(places)
    }

    /// Writes a match's row by `places` ([`Self::places`]); false where a variable would have
    /// two values, or a value put in is another one, as a join drops it.
    fn hit(
        &self,
        places: &[Place],
        found: &nrese_engine::TextMatch,
        rank: usize,
        row: &mut [u64],
    ) -> NativeResult<bool> {
        row.fill(UNDEF);
        for &(at, place) in places {
            let value = match at {
                0 => found.id,
                1 => self.id(&Term::from(Literal::from(found.relevance)))?,
                _ => self.id(&Term::from(Literal::from(rank as i64)))?,
            };
            let before = match place {
                Ok(column) => std::mem::replace(&mut row[column], value),
                Err(Some(given)) => given,
                Err(None) => return Ok(false),
            };
            if before != UNDEF && before != value {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The literals `search`'s query matches, best first, ranked over what the query's
    /// [`crate::SearchScope`] says: the dictionary's whole index, or the reader's corpus of
    /// the active graphs (under `GRAPH ?g`, the named graphs it may read, merged). Decided
    /// once per search, before its scan; both [`Self::search`] and the per-graph search read
    /// it.
    fn found(&self, search: &Search, known: bool) -> NativeResult<Vec<nrese_engine::TextMatch>> {
        if !known {
            return Ok(Vec::new());
        }
        Ok(match self.search_in()? {
            SearchIn::Global => self
                .snapshot
                .text_search(&search.query)
                .map_err(crate::QueryEvaluationError::from)?,
            SearchIn::Reader(None) => Vec::new(),
            SearchIn::Reader(Some((_charge, scope))) => self
                .snapshot
                .text_search_in(self.model, &scope, &search.query, Some(&self.budget))
                .map_err(crate::QueryEvaluationError::from)?,
        })
    }

    /// What this context's searches rank and select among: decided once per search, before
    /// its scan, from the query's [`crate::SearchScope`].
    pub(super) fn search_in(&self) -> NativeResult<SearchIn> {
        if matches!(self.merge_set, Some(GraphSet::Scoped(_))) {
            return Err(crate::QueryEvaluationError::ScopedInferenceUnavailable(
                "store.search_scope",
            )
            .into());
        }
        match self.search_scope {
            crate::SearchScope::Global => Ok(SearchIn::Global),
            crate::SearchScope::Reader => self.text_scope().map(SearchIn::Reader),
        }
    }

    /// The graphs whose terms a reader's search in the active graph ranks among: the active
    /// graph, the merge the default graph is, or the named graphs `GRAPH ?g` may bind
    /// (`None`: none). A merge of every graph but some (SHACL's data graph without its
    /// shapes) is listed: the default graph and every named graph the snapshot holds but
    /// those, charged as the list grows.
    #[allow(clippy::type_complexity)]
    fn text_scope(&self) -> NativeResult<Option<(Option<Reservation>, TextScope)>> {
        let memory = crate::QueryEvaluationError::MemoryLimit;
        let charged = |graphs: nrese_exec::ChargedVec<TermId>| {
            let (graphs, charge) = graphs.into_parts();
            (Some(charge), TextScope::Merge(graphs))
        };
        let copy = |graphs: &[TermId]| -> NativeResult<(Option<Reservation>, TextScope)> {
            let copy = nrese_exec::ChargedVec::collect(
                std::sync::Arc::clone(&self.budget),
                graphs.len(),
                graphs.iter().copied(),
            )
            .map_err(memory)?;
            Ok(charged(copy))
        };
        let all_but = |left_out: &[TermId]| -> NativeResult<(Option<Reservation>, TextScope)> {
            let mut graphs = nrese_exec::ChargedVec::new(std::sync::Arc::clone(&self.budget));
            for graph in std::iter::once(TermId::DEFAULT_GRAPH).chain(self.snapshot.named_graphs())
            {
                if !left_out.contains(&graph) {
                    graphs.push(graph).map_err(memory)?;
                }
            }
            Ok(charged(graphs))
        };
        let plain = |scope| Ok(Some((None, scope)));
        match (&*self.graph.borrow(), &self.merge_set) {
            (_, Some(GraphSet::Scoped(_))) => Err(
                crate::QueryEvaluationError::ScopedInferenceUnavailable("store.search_scope")
                    .into(),
            ),
            (GraphScope::Default, _) => plain(TextScope::Graphs(GraphSelector::Exact(
                TermId::DEFAULT_GRAPH,
            ))),
            (GraphScope::Named(g), _) => plain(TextScope::Graphs(GraphSelector::Exact(*g))),
            (GraphScope::Variable(_), _) => match &self.named {
                Some(named) => copy(named).map(Some),
                None => plain(TextScope::Graphs(GraphSelector::AnyNamed)),
            },
            (GraphScope::Union, Some(GraphSet::Only(graphs))) => copy(graphs).map(Some),
            (GraphScope::Union, Some(GraphSet::AllBut(left_out))) => all_but(left_out).map(Some),
            (GraphScope::Union, None) => plain(TextScope::Graphs(GraphSelector::Any)),
            (GraphScope::Missing, _) => Ok(None),
        }
    }

    /// Whether `id` is the object of a statement in the active graph ([`Self::used_as_object_of`]
    /// with any predicate).
    pub(super) fn used_as_object(&self, id: TermId) -> bool {
        self.used_as_object_of(id, None)
    }

    /// Whether `id` is the object of a statement in the active graph, with `property` as its
    /// predicate if given: under `GRAPH ?g`, in one of the dataset's named graphs where it
    /// lists them (`FROM NAMED`, and of those only the graphs the reader may read:
    /// `ResolvedDataset::restricted`). The graph and the property hold for the same
    /// statement.
    fn used_as_object_of(&self, id: TermId, property: Option<TermId>) -> bool {
        let graph = match &*self.graph.borrow() {
            GraphScope::Default => GraphSelector::Exact(TermId::DEFAULT_GRAPH),
            GraphScope::Named(g) => GraphSelector::Exact(*g),
            GraphScope::Variable(_) => GraphSelector::AnyNamed,
            GraphScope::Union => GraphSelector::Any,
            GraphScope::Missing => return false,
        };
        let pattern = QuadPattern {
            subject: None,
            predicate: property,
            object: Some(id),
            graph,
        };
        let merge_set = matches!(*self.graph.borrow(), GraphScope::Union)
            .then_some(self.merge_set.as_ref())
            .flatten();
        let named = matches!(*self.graph.borrow(), GraphScope::Variable(_))
            .then_some(self.named.as_deref())
            .flatten();
        self.snapshot
            .quads_for_pattern_in(self.model, &pattern)
            .any(|quad| {
                merge_set.is_none_or(|graphs| graphs.contains(&self.snapshot, self.model, &quad))
                    && named.is_none_or(|graphs| graphs.contains(&quad.graph))
            })
    }

    /// The literals `search` matches, with their relevance and rank.
    pub(super) fn search(&self, search: &Search) -> NativeResult<Solutions> {
        self.check()?;
        // The property restricts the literals before the rank limits count them, so the
        // join with `?s <property> ?literal` drops none they counted. A property the
        // store doesn't know: no literal.
        let property = search
            .property
            .as_ref()
            .map(|p| self.snapshot.lookup(p.as_ref().into()));
        let graph_variable = match &*self.graph.borrow() {
            GraphScope::Variable(variable) => Some(variable.clone()),
            _ => None,
        };
        if let Some(variable) = graph_variable {
            return self.search_per_graph(search, variable, property);
        }
        let vars = search.vars();
        let mut table = IdTable::new(vars.len());
        let mut rank = 0usize;
        let found = self.found(search, property != Some(None))?;
        let places = self.places(search, &vars, !found.is_empty())?;
        let mut row = vec![UNDEF; vars.len()];
        for found in found {
            if search
                .min_relevance
                .is_some_and(|min| found.relevance < min)
            {
                break;
            }
            let id = TermId::from_raw(found.id);
            if !self.in_language(search, id) {
                continue;
            }
            if !self.used_as_object_of(id, property.flatten()) {
                continue;
            }
            rank += 1;
            if search.max_rank.is_some_and(|max| rank > max) {
                break;
            }
            if search.min_rank.is_some_and(|min| rank < min) {
                continue;
            }
            if self.hit(&places, &found, rank, &mut row)? {
                table.push_row(&row);
            }
        }
        self.produced(Solutions {
            vars,
            table,
            ordered: false,
        })
    }

    /// [`Self::search`] under `GRAPH ?g`, as SPARQL 1.1 §18.6 evaluates the pattern: in each
    /// named graph of the dataset, with `graph` bound to it. A literal in several graphs
    /// gives a row per graph, at the index's relevance; ranks count within each graph, so
    /// `bds:rank`, `bds:minRank` and `bds:maxRank` are a graph's own. `bds:maxRank` can't end
    /// the pass early (another graph may not have reached it yet); `bds:minRelevance` can
    /// (relevance descends). One pass over the matches, and per match its statements in the
    /// named graphs: no search per graph.
    ///
    /// `property` is the search's property as [`Self::search`] looked it up (`Some(None)`: one
    /// the store doesn't know, so no literal): in each graph only literals that are objects
    /// of it there are ranked.
    fn search_per_graph(
        &self,
        search: &Search,
        graph: Variable,
        property: Option<Option<TermId>>,
    ) -> NativeResult<Solutions> {
        let memory = crate::QueryEvaluationError::MemoryLimit;
        let vars = search.vars();
        // The rows, and each row's graph, charged to the query's budget before they grow:
        // the rows a literal in many graphs fans out to are refused before they outgrow it.
        // Each charge declared before what it covers: on an error the buffer is freed first,
        // then its charge released.
        let mut held = nrese_exec::Reservation::new(&*self.budget);
        let mut table = IdTable::new(vars.len());
        let mut graph_of_row = nrese_exec::ChargedVec::new(std::sync::Arc::clone(&self.budget));
        // Each graph's rank so far, kept only where a rank decides anything; its table is
        // charged before it grows (`spatial::map_room`), even where no row passes.
        let ranked =
            search.rank.is_some() || search.min_rank.is_some() || search.max_rank.is_some();
        let mut ranks_held = nrese_exec::Reservation::new(&*self.budget);
        let mut ranks: HashMap<TermId, usize> = HashMap::new();
        let mut graphs = nrese_exec::ChargedVec::new(std::sync::Arc::clone(&self.budget));
        let found = self.found(search, property != Some(None))?;
        let places = self.places(search, &vars, !found.is_empty())?;
        let mut row = vec![UNDEF; vars.len()];
        for found in found {
            self.check()?;
            if search
                .min_relevance
                .is_some_and(|min| found.relevance < min)
            {
                break;
            }
            let id = TermId::from_raw(found.id);
            if !self.in_language(search, id) {
                continue;
            }
            self.named_graphs_using(id, property.flatten(), &mut graphs)?;
            for &in_graph in graphs.iter() {
                let rank = match ranked {
                    true => {
                        if !ranks.contains_key(&in_graph) {
                            super::spatial::map_room(&mut ranks_held, &mut ranks)
                                .map_err(memory)?;
                        }
                        let rank = ranks.entry(in_graph).or_default();
                        *rank += 1;
                        *rank
                    }
                    false => 0,
                };
                if search.max_rank.is_some_and(|max| rank > max)
                    || search.min_rank.is_some_and(|min| rank < min)
                {
                    continue;
                }
                if !self.hit(&places, &found, rank, &mut row)? {
                    continue;
                }
                super::reserve_rows(&mut table, &mut held, 1, usize::MAX).map_err(memory)?;
                table.push_row(&row);
                graph_of_row.push(in_graph.raw()).map_err(memory)?;
            }
        }
        self.check()?;
        // Both stay charged to the query as its result, as `produced` charges one; the
        // graph binding then follows the one rule (`bind_graph`).
        let charged = held.transfer() + graph_of_row.charged();
        let (graph_of_row, charge) = graph_of_row.into_parts();
        charge.transfer();
        let solutions = Solutions {
            vars,
            table,
            ordered: false,
        };
        let solutions = super::bind_graph(solutions, &graph, super::RowGraphs::Each(graph_of_row));
        // Where the search bound the graph variable itself, its column was replaced: what
        // the result no longer holds is released.
        self.budget
            .release(charged.saturating_sub(solutions.table.memory_bytes()));
        self.returned_table_charge(solutions.table.memory_bytes());
        Ok(solutions)
    }

    /// Whether the literal `id` is in `search`'s language, where it names one.
    fn in_language(&self, search: &Search, id: TermId) -> bool {
        let Some(language) = &search.language else {
            return true;
        };
        matches!(
            self.term(id.raw()),
            Some(Term::Literal(l)) if l.language().is_some_and(|l| l.eq_ignore_ascii_case(language))
        )
    }

    /// The named graphs of the dataset (those it lists, where it lists them) whose
    /// statements have `id` as their object, with `property` as their predicate if given,
    /// sorted and each once, into `out`.
    fn named_graphs_using(
        &self,
        id: TermId,
        property: Option<TermId>,
        out: &mut nrese_exec::ChargedVec<TermId>,
    ) -> NativeResult<()> {
        out.clear();
        let pattern = QuadPattern {
            subject: None,
            predicate: property,
            object: Some(id),
            graph: GraphSelector::AnyNamed,
        };
        let named = self.named.as_deref();
        // Each graph once as it is met: what is held is bounded by the graphs, not by the
        // literal's statements; their scan stops at a cancellation.
        for (read, quad) in self
            .snapshot
            .quads_for_pattern_in(self.model, &pattern)
            .enumerate()
        {
            if read % 4096 == 4095 {
                self.check()?;
            }
            let graph = quad.graph;
            if out.last() == Some(&graph)
                || out.contains(&graph)
                || named.is_some_and(|graphs| !graphs.contains(&graph))
            {
                continue;
            }
            out.push(graph)
                .map_err(crate::QueryEvaluationError::MemoryLimit)?;
        }
        out.sort_unstable();
        Ok(())
    }
}
