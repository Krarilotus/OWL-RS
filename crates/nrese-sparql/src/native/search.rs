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

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use nrese_engine::{GraphSelector, QuadPattern, TermId, TextQuery, TextScope};
use nrese_rdf::{Literal, NamedNode, Term, Variable, vocab::rdf};
use nrese_sparql_syntax::algebra::{Expression, GraphPattern};
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::{Node, NodeMut};

use nrese_exec::{IdTable, Reservation, UNDEF};

use crate::dataset::GraphSet;

use partners::Partners;

use super::{Context, GraphScope, NativeResult, Solutions};

mod names;
mod partners;

pub(super) use names::{held_apart, held_names, hold, holds, settle, unmark};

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

/// Whether a pattern with the predicate `iri` may be computed, not read as statements: a text or
/// vector search's, or a GeoSPARQL relation (answered from the geometries too).
pub fn may_be_computed(iri: &str) -> bool {
    names_search(iri)
        || iri.starts_with(nrese_engine::vector::NAMESPACE)
        || iri.starts_with(super::spatial::GEO)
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
pub(super) fn as_written(pattern: &GraphPattern, options: &crate::QueryOptions) -> bool {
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
pub(crate) fn may_hold(pattern: &GraphPattern) -> bool {
    as_written(pattern, &crate::QueryOptions::default())
}

/// Whether evaluation joins `EXISTS { pattern }` to its rows, whatever they bind, instead of
/// putting each row's values in: below its filters only triple patterns, paths, `VALUES`,
/// joins, unions and `GRAPH`, which `exists::correlation_safe` always passes, and which the
/// rewrites keep so. Not one that draws, which is evaluated for each row; nor a triple term
/// with variables, which preparation takes apart into a `BIND` and a `FILTER` after this is
/// decided.
fn joined(pattern: &GraphPattern) -> bool {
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

/// The node `triple` is about: its subject, or the first item of the list there, which a `luc:` call finds.
fn node(triple: &TriplePattern, triples: &[TriplePattern]) -> TermPattern {
    let items = list(&triple.subject, triples).map_or(Vec::new(), |(items, _)| items);
    let node = items.first().unwrap_or(&triple.subject);
    subject_variable(node).map_or(node.clone(), Into::into)
}

fn calls(triple: &TriplePattern) -> bool {
    is_jena(triple) || bds_search(triple).is_some()
}

/// Which `call` of its vocabulary, on its node, each option among `triples` belongs to, by their places: the rule of
/// docs/ops/http-api.md, Full-text search. One before every search counts as right behind the first.
fn owned(triples: &[TriplePattern], call: fn(&TriplePattern) -> bool) -> HashMap<usize, usize> {
    let (mut places, mut owned) = (HashMap::<_, Vec<usize>>::new(), HashMap::new());
    for (at, triple) in triples.iter().enumerate() {
        let (lucene, kind) = match (bds(triple), luc(triple)) {
            (Some(name), _) => (false, (!call(triple)).then_some(name)),
            (_, Some(_)) if call(triple) => (true, None),
            (_, Some("score")) if output(&triple.object).is_some() => (true, Some("score")),
            _ => continue,
        };
        let lists = [&[][..], triples][usize::from(lucene && kind.is_none())];
        let key = (node(triple, lists), lucene, kind);
        places.entry(key).or_default().push(at);
    }
    for ((node, lucene, _), options) in places.iter().filter(|((.., kind), _)| kind.is_some()) {
        let calls = places.get(&(node.clone(), *lucene, None));
        let Some(calls) = calls else { continue };
        let before = |at: &usize| calls.partition_point(|call| call < at).max(1);
        let mut start = 0;
        for together in options.chunk_by(|a, b| before(a) == before(b)) {
            let end = before(&together[0]);
            let first = end.saturating_sub(together.len()).max(start);
            for (n, option) in (first..).zip(together) {
                owned.insert(*option, calls[n.min(end - 1)]);
            }
            start = end;
        }
    }
    owned
}

/// Whether the text of `triples` says what each search asks for, whatever values come from outside: no word, limit or property is
/// a name; and in each vocabulary all searches and their scores and options are on one node, or there are none of one of both,
/// for two names may be one node, which decides whose an option is. A predicate from outside may be a search's.
pub(super) fn one_node(triples: &[TriplePattern]) -> bool {
    let written =
        |term: &TermPattern| !matches!(term, TermPattern::Variable(_) | TermPattern::BlankNode(_));
    // A score or a rank is what a search gives, whatever its name.
    let asks = |t: &TriplePattern| match (luc(t), bds(t)) {
        (Some("score" | "snippet"), _) | (_, Some("relevance" | "rank")) => false,
        (luc, bds) => luc.is_some() || bds.is_some() || is_jena(t),
    };
    let whole = |t: &TriplePattern| match list(&t.object, triples) {
        Some((items, _)) => items.iter().all(written),
        None => written(&t.object),
    };
    triples.iter().all(|t| !asks(t) || whole(t))
        && [true, false].into_iter().all(|lucene| {
            let option = |t: &TriplePattern| match (&t.predicate, luc(t), bds(t)) {
                (NamedNodePattern::Variable(_), ..) => Some(false),
                (_, Some(name), _) => (lucene && name != "snippet").then_some(name == "score"),
                (_, _, Some(name)) => (!lucene).then_some(name != "search"),
                _ => (lucene && is_jena(t)).then_some(false),
            };
            let on = |options: bool| {
                let lists: &[TriplePattern] = if options { &[] } else { triples };
                triples
                    .iter()
                    .filter(move |t| option(t) == Some(options))
                    .map(move |t| node(t, lists))
            };
            let Some(search) = on(false).next() else {
                return true;
            };
            on(true).next().is_none() || on(false).chain(on(true)).all(|node| node == search)
        })
}

/// Puts each option right behind its search: a value put in may give two nodes one name, and then only the order says
/// which is whose ([`owned`]). Not beside a statement that a value may make an option, nor where a search has two alike:
/// then none of that vocabulary's.
pub(super) fn in_place(pattern: &mut Cow<'_, GraphPattern>, ctx: &Context<'_>) {
    fn named(t: &TriplePattern) -> bool {
        let index = |name: &str| !matches!(name, "score" | "snippet");
        let call = bds(t) == Some("search") || luc(t).is_some_and(index);
        call && matches!(t.object, TermPattern::Literal(_) | TermPattern::Variable(_)) // may come
    }
    fn place(part: NodeMut<'_>, ctx: &Context<'_>) {
        let children = match part {
            NodeMut::Pattern(GraphPattern::Service { .. }) => return,
            NodeMut::Pattern(GraphPattern::Bgp { patterns }) => {
                let mut owned = owned(patterns, named);
                owned.retain(|&at, _| bds(&patterns[at]) != Some("search")); // an IRI's: no option
                let other = |n: &NamedNode| !names_search(n.as_str()) || names_call(n.as_str());
                for lucene in [false, true] {
                    let of = |t: &TriplePattern| luc(t).is_some() == lucene;
                    let kind = |(&at, &call): (&usize, &usize)| (call, &patterns[at].predicate);
                    let own = owned.iter().filter(|(at, _)| of(&patterns[**at]));
                    let sole = own.map(kind).collect::<HashSet<_>>().len();
                    let may = |t: &&TriplePattern| !matches!(&t.predicate, NamedNodePattern::NamedNode(n) if other(n) || !of(t));
                    if patterns.iter().filter(may).count() != sole {
                        owned.retain(|&at, _| !of(&patterns[at]));
                    }
                }
                let mut all: Vec<_> = (0..).zip(std::mem::take(patterns)).collect();
                all.sort_by_key(|(at, _)| owned.get(at).map_or((*at, false), |n| (*n, true)));
                patterns.extend(all.into_iter().map(|(_, triple)| triple));
                return;
            }
            NodeMut::Pattern(pattern) => pattern.children_mut(),
            NodeMut::Expression(expression) => expression.children_mut(),
        };
        let going = children.into_iter().take_while(|_| ctx.go_on().is_ok());
        going.for_each(|child| place(child, ctx));
    }
    let calls = |all: &[TriplePattern]| all.iter().filter(|t| named(t)).count();
    // Whether an option may have to move. Most stand alone of their kind right behind their searches, and keep them there.
    let loose = |all: &[TriplePattern]| {
        let vocabulary = |t: &TriplePattern| (bds(t).is_some(), luc(t).is_some());
        let mut call = 0;
        all.iter().enumerate().any(|(at, t)| {
            if named(t) || vocabulary(t) == (false, false) {
                call = at;
                return false;
            }
            let (own, before) = (&all[call], &all[call..at]);
            let its = named(own) && own.subject == t.subject && vocabulary(own) == vocabulary(t);
            !its || before.len() > 8 || before.iter().any(|o| o.predicate == t.predicate)
        })
    };
    let mut several = |node: Node<'_>| matches!(node, Node::Pattern(GraphPattern::Bgp { patterns }) if calls(patterns) > 1 && loose(patterns));
    if ctx.as_written && pattern.find(&mut several) {
        place(NodeMut::Pattern(pattern.to_mut()), ctx);
    }
}

/// [`split`] after `before` other searches, whose made variables these don't share.
fn split_from(triples: &[TriplePattern], before: usize) -> Option<Parts> {
    if !triples.iter().any(calls) {
        return None;
    }
    let (mut searches, triples, private) = match jena(triples, before) {
        Some((searches, rest, private)) => (searches, Cow::Owned(rest), private),
        None => (Vec::new(), Cow::Borrowed(triples), Vec::new()),
    };
    let (mut called, base) = (Vec::new(), searches.len());
    for (at, triple) in triples.iter().enumerate() {
        if let Some((matched, text)) = bds_search(triple) {
            called.push(at);
            let matched = TermPattern::Variable(matched);
            searches.push(Search::new(matched, text.value().to_owned()));
        }
    }
    if searches.is_empty() {
        return None;
    }
    let owned = std::cell::LazyCell::new(|| owned(&triples, calls));
    let mut rest = Vec::new();
    for (at, triple) in triples.iter().enumerate() {
        let call = called.binary_search(&at);
        let Err(_) = call else { continue };
        let node = bds(triple).map(|_| node(triple, &[]));
        let on_node = |n: &usize| Some(&searches[base + n].matched) == node.as_ref();
        let mut own = (0..called.len()).filter(on_node);
        let search = match (own.next(), own.next()) {
            (_, Some(_)) => (owned.get(&at)).and_then(|call| called.binary_search(call).ok()),
            (call, None) => call,
        };
        let (Some(name), Some(search)) = (bds(triple), search) else {
            rest.push(triple.clone());
            continue;
        };
        let search = &mut searches[base + search];
        let literal = match &triple.object {
            TermPattern::Literal(l) => Some(l.value()),
            _ => None,
        };
        let yes = literal.is_some_and(|l| l.eq_ignore_ascii_case("true"));
        match name {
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
        #[cfg(test)]
        tests::STEPS.set(tests::STEPS.get() + 1);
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
    let owned = std::cell::LazyCell::new(|| owned(triples, calls));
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
        // GraphDB: the score is a statement on the subject; [`owned`] if others may search that node.
        let list = |t: &TriplePattern| matches!(t.subject, TermPattern::BlankNode(_));
        let near = |t: &TriplePattern| list(t) || list(triple) || t.subject == triple.subject;
        let mut calls = triples.iter().filter(|t| is_jena(t) && near(t));
        let alone = std::cell::LazyCell::new(|| calls.nth(1).is_none());
        if luc(triple).is_some()
            && let Some(score) = triples.iter().enumerate().position(|(at, t)| {
                let score = luc(t) == Some("score") && output(&t.object).is_some();
                score && t.subject == subject && (*alone || owned.get(&at) == Some(&index))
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

/// The most spare room, in bytes, a search's rows keep: three rows of four columns, the most a
/// search has. Moving the columns for less costs a search of a few hits more than the room is
/// worth.
const SPARE_KEPT: usize = 3 * 4 * size_of::<u64>();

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
    /// holds together are one here ([`names::one_name`]).
    pub(super) fn searched(
        &self,
        (searches, mut triples, private): (Vec<Search>, Vec<TriplePattern>, Vec<Variable>),
        seed: Option<Solutions>,
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
    ) -> NativeResult<Solutions> {
        let mut tables = Vec::with_capacity(searches.len() + 1);
        for search in &searches {
            let start = std::time::Instant::now();
            let mut found = self.search(search)?;
            // Its rows grew by doubling: the steps after it have the room they don't need.
            let bytes = found.table.memory_bytes();
            if bytes - found.table.bytes_for_rows(found.table.len()) > SPARE_KEPT {
                self.take_table_charge(bytes);
                let mut held = Reservation::adopt(&*self.budget, bytes);
                super::fitted(&mut found.table, &mut held, SPARE_KEPT);
                self.transfer_table_charge(held);
            }
            if self.trace.is_some() {
                let rows = found.table.len();
                self.note("text search", format!("{search:?}"), None, rows, start);
            }
            tables.push(found);
            triples.extend(search.lookup.clone());
        }
        tables.extend(seed);
        // A name held to an IRI is asked for in its own table, before that meets the others.
        let mut at = 0;
        while let Some((conjunct, _)) = filters.get(at) {
            let holds = |t: &Solutions| names::held_to_iri(conjunct).and_then(|x| t.column(x));
            let Some(own) = tables.iter().position(|t| holds(t).is_some()) else {
                at += 1;
                continue;
            };
            let conjunct = filters.remove(at);
            let table = self.filled(tables.remove(own), std::slice::from_ref(&conjunct))?;
            tables.insert(own, self.filter(table, conjunct.0)?);
        }
        let full = |tables: &[Solutions]| tables.iter().all(|t| !t.table.is_empty());
        if !full(&tables) {
            filters.clear();
            let vars = triples.iter().flat_map(super::triple_variables).collect();
            let why = "a table before them is empty";
            return Ok(self.unread(tables, triples.len(), vars, why, &private));
        }
        let named = names::one_name(&mut triples, &tables, filters);
        // One table meets no other: its triples are read as they stand.
        let mut rest = Vec::new();
        if tables.len() == 1 {
            std::mem::swap(&mut rest, &mut triples);
        }
        let touches =
            |rows: &Solutions, vars: &[Variable]| vars.iter().any(|v| rows.column(v).is_some());
        // Whether each lies beside the tables, not between them, its statements and variables; and as it is read.
        let mut patterns: Vec<_> = (triples.into_iter())
            .map(|t| ((false, 0), super::triple_variables(&t), t, None))
            .collect();
        if tables.len() > 1 {
            for (order, _, triple, scan) in &mut patterns {
                *scan = self.scan_pattern(triple);
                order.1 = scan.as_ref().map_or(0, |s| self.counted(s));
            }
            if patterns.iter().any(|((_, count), ..)| *count == 0) {
                filters.clear();
                let held = patterns.iter().flat_map(|(_, vars, ..)| vars.clone());
                let vars = held.chain(named.into_iter().map(|(x, _)| x)).collect();
                let why = "one matches no statement";
                return Ok(self.unread(tables, patterns.len(), vars, why, &private));
            }
            // Beside them: at most one variable is a table's or another pattern's between them.
            // Each variable with how many hold it, a table as two, a pattern once; and the places
            // of each pattern's own, three at most.
            let mut held: Vec<(&Variable, usize)> = Vec::with_capacity(4 * patterns.len());
            held.extend(tables.iter().flat_map(|t| &t.vars).map(|v| (v, 2)));
            let mut own = Vec::with_capacity(patterns.len());
            for (_, vars, ..) in &patterns {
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
                for ((order, ..), (count, places)) in patterns.iter_mut().zip(&own) {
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
            let (_, vars, next, scan) = patterns.remove(next);
            let at = tables.iter().position(|t| touches(t, &vars)).expect("one");
            let mut from = at + 1;
            while let Some(other) = (from..tables.len()).find(|&i| touches(&tables[i], &vars)) {
                let most = tables[other].table.len();
                from = other + usize::from(!self.meet(&mut tables, at, other, most)?);
            }
            let table = tables.remove(at);
            let scan = scan.into_iter().collect();
            tables.push(self.stated_from(table, &[next], scan, &mut Vec::new())?);
        }
        // An empty table first, then those that share the most variables, the fewest pairs. While
        // a third can restrict them, two are joined only for no more rows than the larger has;
        // where none can be, for twice as many, and so on: the least growth first.
        let rank = |tables: &[Solutions], a: usize, b: usize| {
            let (one, other) = (&tables[a], &tables[b]);
            // The few names of one looked up in the many of the other, which the join grew.
            let (few, many) = if one.vars.len() < other.vars.len() {
                (one, other)
            } else {
                (other, one)
            };
            let shared = few.vars.iter().filter(|v| many.column(v).is_some());
            let (rows, others) = (one.table.len(), other.table.len());
            let all = rows.saturating_mul(others);
            let key = (all > 0, std::cmp::Reverse(shared.count()), all);
            (key, rows.max(others))
        };
        let pairs = |tables: &[Solutions]| Partners::new(tables.len(), |a, b| rank(tables, a, b));
        let (mut partners, mut times) = (pairs(&tables), 1usize);
        while tables.len() > 1 {
            let Some((((_, _, all), larger), a, b)) = partners.next(|a, b| rank(&tables, a, b))
            else {
                (partners, times) = (pairs(&tables), times.saturating_mul(2));
                continue;
            };
            let most = larger.saturating_mul(times);
            let bound = tables.len() > 2 && all > most;
            if self.meet(&mut tables, a, b, if bound { most } else { usize::MAX })? {
                partners.joined(a, b, |a, b| rank(&tables, a, b));
                times = 1;
            } else {
                partners.refused(b, |a, b| rank(&tables, a, b));
            }
        }
        let last = tables.pop().expect("a search's table");
        let mut scans = Vec::with_capacity(patterns.len());
        for (_, _, triple, scan) in patterns {
            rest.push(triple);
            scans.extend(scan);
        }
        // One without a scan has a constant nobody knows: the places would be others'.
        if scans.len() < rest.len() {
            scans.clear();
        }
        // The conditions left wait for the whole pattern: a search may leave what they read unbound.
        let mut result = self.stated_from(last, &rest, scans, &mut Vec::new())?;
        for (x, term) in named {
            let column = match term {
                TermPattern::Variable(v) => {
                    let at = result.column(&v).expect("a triple binds it");
                    result.table.column(at).to_vec()
                }
                TermPattern::NamedNode(n) => vec![self.id(&n.into())?; result.table.len()],
                _ => unreachable!("a name is held to a variable or an IRI"),
            };
            result = self.with_column(result, &x, column)?;
        }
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

    /// No row comes of `tables` and the `patterns` beside them over `vars`, whatever the others hold: they
    /// aren't read, nor is a condition asked.
    fn unread(
        &self,
        tables: Vec<Solutions>,
        patterns: usize,
        vars: Vec<Variable>,
        why: &str,
        private: &[Variable],
    ) -> Solutions {
        if self.trace.is_some() {
            let detail = format!("{patterns} pattern(s): {why}");
            self.note("not read", detail, None, 0, std::time::Instant::now());
        }
        let own: Vec<Variable> = tables.iter().flat_map(|t| t.vars.clone()).collect();
        tables.into_iter().for_each(|table| self.consumed(table));
        super::none_over(own.into_iter().chain(vars), private)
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
        let bytes = solutions.table.memory_bytes();
        debug_assert!(charged >= bytes, "its charge");
        self.budget.release(charged.saturating_sub(bytes));
        self.returned_table_charge(bytes);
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
