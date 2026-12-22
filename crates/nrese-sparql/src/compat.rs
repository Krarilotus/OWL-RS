//! Parsing with the rewrites that make queries written for other stores mean here what
//! they mean there. Each rewrite turns a query into standard SPARQL algebra, so both
//! executors evaluate it without knowing about the extension. An update's `WHERE` clauses
//! are read as a query's pattern is ([`parse_update_charged`]): the same text means the same
//! as a query and as an update's `WHERE`.
//!
//! **`HAVING` on a `SELECT` alias.** `SELECT (SUM(?x) AS ?total) … HAVING (?total > 0)`:
//! in the standard, `HAVING` is evaluated before the `SELECT` expressions, so `?total` is
//! unbound there and no group passes. Jena and QLever read the alias as its expression,
//! and queries in the wild rely on it. [`parse_query`] writes each alias the `HAVING`
//! reads out as the expression it names, at each mention, each alias in that written out
//! in turn: the `HAVING` evaluates what it would evaluate written so, where it would. A
//! `HAVING` whose aliases written out would nest deeper than a parse allows is refused, and
//! so is one a charged parse has no room for, before anything is written out.
//!
//! **Blazegraph's query hints.** `hint:Query hint:optimizer "None" .` and the like
//! (namespace `http://www.bigdata.com/queryHints#`) are triple patterns that tell
//! Blazegraph's planner what to do; ResearchSpace's and other Blazegraph clients' queries
//! carry them. Read as data they match nothing, and the query with them. They are dropped:
//! NRESE plans on its own.
//!
//! **Other stores' names for the default graph.** `urn:x-arq:DefaultGraph` names the
//! default graph in Jena and Fuseki ([`JENA_DEFAULT_GRAPH`]), and clients written for them
//! use it: rdflib's SPARQL store writes a graph so named into
//! `GRAPH <urn:x-arq:DefaultGraph> { … }`. rdflib names its own default graph
//! `urn:x-rdflib:default` ([`RDFLIB_DEFAULT_GRAPH`]) and asks for it as the query's
//! `default-graph-uri` while writing its triples into the default graph. Here both are the
//! default graph: in `GRAPH` patterns of queries and updates, in the data and templates of
//! updates, as the graph of `CLEAR`, `DROP`, `CREATE`, `ADD`, `MOVE` and `COPY`, in a query's
//! dataset (`FROM`, `default-graph-uri`), and as the Graph Store Protocol's `?graph=`; with the
//! default graph's access rules. [`graph_named`] is that one resolution.

use std::hash::{Hash, Hasher};

use nrese_rdf::charge::{Charge, Refused};
use nrese_rdf::{GraphNameRef, NamedNode, Variable};
use nrese_sparql_syntax::algebra::{
    Expression, GraphPattern, OrderExpression, PropertyPathExpression,
};
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::Node;
use nrese_sparql_syntax::{
    DEFAULT_MAX_NESTING, GraphUpdateOperation, Query, SparqlParser, SparqlSyntaxError, Update,
};

/// Jena's and Fuseki's name for the default graph (module docs).
pub const JENA_DEFAULT_GRAPH: &str = "urn:x-arq:DefaultGraph";

/// rdflib's name for the default graph of a dataset (module docs).
pub const RDFLIB_DEFAULT_GRAPH: &str = "urn:x-rdflib:default";

/// Whether `iri` names the default graph by another store's convention.
pub fn names_default_graph(iri: &str) -> bool {
    iri == JENA_DEFAULT_GRAPH || iri == RDFLIB_DEFAULT_GRAPH
}

/// The store graph `name` names: the default graph for another store's name for it, else the
/// named graph. Every graph name of a query or an update resolves here (module docs).
pub fn graph_named(name: &NamedNode) -> GraphNameRef<'_> {
    match names_default_graph(name.as_str()) {
        true => GraphNameRef::DefaultGraph,
        false => GraphNameRef::NamedNode(name.as_ref()),
    }
}

/// Parses a query and applies the compatibility rewrites.
pub fn parse_query(
    text: &str,
    prefixes: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Query, SparqlSyntaxError> {
    #[allow(clippy::disallowed_methods)] // for its callers' own text
    let parser = SparqlParser::new();
    parse_query_by(parser, text, prefixes, None)
}

/// [`parse_query`] of a request's text, what the parse holds charged to `charge`
/// ([`SparqlParser::charged`]), the rewrites' bindings included.
pub fn parse_query_charged(
    text: &str,
    prefixes: Option<&std::collections::BTreeMap<String, String>>,
    charge: std::sync::Arc<dyn Charge>,
) -> Result<Query, SparqlSyntaxError> {
    let parser = SparqlParser::charged(std::sync::Arc::clone(&charge));
    parse_query_by(parser, text, prefixes, Some(&*charge))
}

/// Parses an update, its `WHERE` clauses read as [`parse_query_charged`] reads a query's
/// pattern, each with the compatibility rewrites; what the parse holds is charged to
/// `charge`, the rewrites' bindings included. A prefix the update uses without declaring
/// it means what `prefixes` bind it to.
pub fn parse_update_charged<'p>(
    text: &str,
    prefixes: impl IntoIterator<Item = (&'p String, &'p String)>,
    charge: std::sync::Arc<dyn Charge>,
) -> Result<Update, SparqlSyntaxError> {
    let parser = SparqlParser::charged(std::sync::Arc::clone(&charge));
    let parser = with_prefixes(parser, prefixes);
    let (mut update, having) = parser.parse_update_noting_having(text)?;
    // One note for the whole text: a HAVING in any WHERE has every WHERE weighed.
    for operation in &mut update.operations {
        if let GraphUpdateOperation::DeleteInsert { pattern, .. } = operation {
            rewritten(pattern, having, Some(&*charge))?;
        }
    }
    Ok(update)
}

/// What the rewrites are charged to, if anything.
type Charged<'c> = Option<&'c dyn Charge>;

/// `parser` with `prefixes`.
fn with_prefixes<'p>(
    mut parser: SparqlParser,
    prefixes: impl IntoIterator<Item = (&'p String, &'p String)>,
) -> SparqlParser {
    for (prefix, namespace) in prefixes {
        // A namespace that isn't an IRI can't be a prefix; the text fails as without it.
        parser = match parser
            .clone()
            .with_prefix(prefix.clone(), namespace.clone())
        {
            Ok(with) => with,
            Err(_) => parser,
        };
    }
    parser
}

fn parse_query_by(
    parser: SparqlParser,
    text: &str,
    prefixes: Option<&std::collections::BTreeMap<String, String>>,
    charge: Charged<'_>,
) -> Result<Query, SparqlSyntaxError> {
    let parser = with_prefixes(parser, prefixes.into_iter().flatten());
    let (mut query, having) = parser.parse_query_noting_having(text)?;
    let (Query::Select { pattern, .. }
    | Query::Construct { pattern, .. }
    | Query::Describe { pattern, .. }
    | Query::Ask { pattern, .. }) = &mut query;
    rewritten(pattern, having, charge)?;
    Ok(query)
}

/// Applies the rewrites to `pattern`, a query's or an update's `WHERE`, as the parser read
/// it. Only a `HAVING` reads aliases, and only one written out nests deeper than the parser
/// read it: where the text has one (`having`), what they write out is refused if it would
/// nest deeper than a parse allows ([`written_high`]), before anything is written. The
/// hints are dropped from every pattern.
fn rewritten(
    pattern: &mut GraphPattern,
    having: bool,
    charge: Charged<'_>,
) -> Result<(), SparqlSyntaxError> {
    if having {
        let depth = written_high(pattern, charge).map_err(Unwritten::into_error)?;
        if depth > DEFAULT_MAX_NESTING {
            return Err(Unwritten::Nested.into_error());
        }
    }
    having_aliases(pattern, false, charge).map_err(Unwritten::into_error)
}

/// Why a rewrite is not made: its charge refused it, or the aliases it would write out nest
/// deeper than a parse allows (the parser read the query, so nothing else does).
enum Unwritten {
    Refused(Refused),
    Nested,
}

impl From<Refused> for Unwritten {
    fn from(refused: Refused) -> Self {
        Self::Refused(refused)
    }
}

impl Unwritten {
    fn into_error(self) -> SparqlSyntaxError {
        match self {
            Self::Refused(refused) => SparqlSyntaxError::refused(refused),
            Self::Nested => SparqlSyntaxError::aliases_nested(DEFAULT_MAX_NESTING),
        }
    }
}

/// Blazegraph's query hints' namespace.
const QUERY_HINTS: &str = "http://www.bigdata.com/queryHints#";

/// Whether `triple` is a Blazegraph query hint (its subject or predicate in the hints'
/// namespace).
fn is_hint(triple: &TriplePattern) -> bool {
    let in_hints = |iri: &str| iri.starts_with(QUERY_HINTS);
    matches!(&triple.predicate, NamedNodePattern::NamedNode(p) if in_hints(p.as_str()))
        || matches!(&triple.subject, TermPattern::NamedNode(s) if in_hints(s.as_str()))
}

/// The `HAVING` under a chain of `SELECT` expressions, as the filter on its group, with the
/// aliases collected into `aliases` on the way down. A trailing `VALUES` sits between the
/// two.
fn having_under<'a>(
    pattern: &'a mut GraphPattern,
    aliases: &mut Vec<(Variable, Expression)>,
) -> Option<&'a mut GraphPattern> {
    if matches!(pattern, GraphPattern::Filter { inner, .. } if matches!(**inner, GraphPattern::Group { .. }))
    {
        return Some(pattern);
    }
    match pattern {
        // The outermost first, as a chain of them would be walked.
        GraphPattern::Extend { inner, bindings } => {
            aliases.extend(bindings.iter().rev().cloned());
            having_under(inner, aliases)
        }
        GraphPattern::Join { inputs } => match inputs.as_mut_slice() {
            [left, GraphPattern::Values { .. }] => having_under(left, aliases),
            _ => None,
        },
        _ => None,
    }
}

/// How deep `pattern` nests as [`GraphPattern::depth`] counts it, with each `HAVING` in it
/// (subqueries and `EXISTS` included) read as [`write_aliases`] writes it: each alias it
/// reads written out at each mention, each alias in that written out in turn. A group's
/// aggregates, which the rewrite leaves as they are, are read as they stand, a `HAVING` in
/// them too. That is what the parser read, with what is written out, and all the rewrite
/// builds; a query that would nest deeper than a parse allows is refused before anything
/// is rewritten. Read, not changed, and walked by recursion as deep as the parser built it
/// ([`each_read`]): an alias written out is weighed once, and each mention of it counted as
/// that.
fn written_high(pattern: &GraphPattern, charge: Charged<'_>) -> Result<usize, Unwritten> {
    if let Some(having) = having_of(pattern) {
        return chain_high(pattern, having, charge);
    }
    let mut high = match pattern {
        GraphPattern::Path { path, .. } => path_high(path),
        _ => 0,
    };
    let mut failed = None;
    pattern.each_child(|child| {
        if failed.is_some() {
            return;
        }
        let under = match child {
            Node::Pattern(pattern) => written_high(pattern, charge),
            // A group's aggregates are left as the parser read them (`having_aliases`).
            Node::Expression(expression) if matches!(pattern, GraphPattern::Group { .. }) => {
                Ok(Tally::of(expression).high)
            }
            Node::Expression(expression) => {
                Weight::written(expression, &|_| None, &mut |e| exists_written(e, charge))
                    .map(|weight| weight.high)
            }
        };
        match under {
            Ok(under) => high = high.max(under),
            Err(unwritten) => failed = Some(unwritten),
        }
    });
    match failed {
        Some(unwritten) => Err(unwritten),
        None => Ok(high.saturating_add(1)),
    }
}

/// An `EXISTS` as [`written_high`] weighs it: how deep it nests, each `HAVING` in it read as
/// [`write_aliases`] writes it. What it holds is not weighed there.
fn exists_written(expression: &Expression, charge: Charged<'_>) -> Result<Weight, Unwritten> {
    let Expression::Exists(pattern) = expression else {
        unreachable!("an EXISTS")
    };
    let high = written_high(pattern, charge)?.saturating_add(1);
    Ok(Weight {
        held: 0,
        high,
        plain: high,
    })
}

/// [`written_high`] of a chain of `SELECT` expressions at `pattern` down to its `having`,
/// and of what is under it. Where the `HAVING` reads an alias, what it reads is weighed
/// once ([`Reading`]): the aliases' heights as they stand serve their own places in the
/// chain, and their heights written out the `HAVING`'s mentions. That is charged to
/// `charge` while it is held ([`reading_weight`]).
fn chain_high(
    pattern: &GraphPattern,
    having: &Expression,
    charge: Charged<'_>,
) -> Result<usize, Unwritten> {
    let mut exists = |e: &Expression| exists_written(e, charge);
    let read = reads_an_alias(pattern, having);
    let weighing = match (charge, read) {
        (Some(charge), true) => {
            let weight = reading_weight(pattern, false);
            charge.take(weight)?;
            weight
        }
        _ => 0,
    };
    let aliases = match read {
        true => chain_aliases(pattern),
        false => Vec::new(),
    };
    let walked = chain_above_group(pattern, having, read, &aliases, &mut exists);
    drop(aliases);
    if let Some(charge) = charge {
        charge.release(weighing);
    }
    let (high, under, group) = walked?;
    let group = written_high(group, charge)?;
    Ok(high.max(under.saturating_add(group)))
}

/// [`chain_high`] of the chain at `pattern` without its group: how deep the chain and its
/// `HAVING` nest, and the group and how many levels under `pattern` it is. `aliases`: the
/// chain's ([`chain_aliases`]) if the `HAVING` reads one (`read`); `exists` weighs an
/// `EXISTS` ([`exists_written`]).
fn chain_above_group<'p>(
    pattern: &'p GraphPattern,
    having: &Expression,
    read: bool,
    aliases: &[(&Variable, &Expression)],
    exists: &mut dyn FnMut(&Expression) -> Result<Weight, Unwritten>,
) -> Result<(usize, usize, &'p GraphPattern), Unwritten> {
    let reading = match read {
        true => Reading::of(having, aliases, exists)?,
        false => None,
    };
    let having_high = match &reading {
        Some(reading) => Weight::written(having, &|v| reading.mention(v), exists)?.high,
        None => Weight::written(having, &|_| None, exists)?.high,
    };
    // Each node of the chain `d` levels under `pattern`, its aliases and the HAVING under it;
    // the aliases are numbered in the order they are defined, the innermost first.
    let mut high = 0usize;
    let mut at = pattern;
    let mut next = reading.as_ref().map_or(0, |reading| reading.out.len());
    let mut d = 0;
    loop {
        high = high.max(d + 1);
        match at {
            GraphPattern::Extend { inner, bindings } => {
                next = next.saturating_sub(bindings.len());
                for (m, (_, expression)) in bindings.iter().enumerate() {
                    let plain = match &reading {
                        Some(reading) => reading.out[next + m].plain,
                        None => Weight::written(expression, &|_| None, exists)?.plain,
                    };
                    high = high.max(d + 1 + plain);
                }
                at = inner;
            }
            GraphPattern::Join { inputs } => match inputs.as_slice() {
                [left, GraphPattern::Values { .. }] => {
                    high = high.max(d + 2);
                    at = left;
                }
                _ => unreachable!("a chain down to its HAVING (having_of)"),
            },
            GraphPattern::Filter { inner, .. } => {
                return Ok((high.max(d + 1 + having_high), d + 1, &**inner));
            }
            _ => unreachable!("a chain down to its HAVING (having_of)"),
        }
        d += 1;
    }
}

/// The `SELECT` aliases along the chain at `pattern` down to its `HAVING`, in the order they
/// are defined, as [`having_under`] collects them, in a list made as long as they are
/// ([`reading_weight`]).
fn chain_aliases(pattern: &GraphPattern) -> Vec<(&Variable, &Expression)> {
    let mut aliases = Vec::with_capacity(chain_bindings(pattern).count());
    let mut at = pattern;
    loop {
        match at {
            GraphPattern::Extend { inner, bindings } => {
                aliases.extend(bindings.iter().rev().map(|(v, e)| (v, e)));
                at = inner;
            }
            GraphPattern::Join { inputs } => match inputs.as_slice() {
                [left, GraphPattern::Values { .. }] => at = left,
                _ => break,
            },
            _ => break,
        }
    }
    aliases.reverse();
    aliases
}

/// Rewrites every `HAVING` in `pattern` (subqueries included) that reads `SELECT` aliases
/// ([`write_aliases`]), and drops query hints from its basic graph patterns. A `HAVING` that
/// reads none is left as it is, and nothing is charged for it ([`reads_an_alias`]). Each
/// `HAVING` is rewritten after what is in it; how deep the query nests read so was weighed
/// before any of it ([`written_high`]). `chained`: `pattern` continues a chain of `SELECT`
/// expressions above it, whose `HAVING` the chain's first is to rewrite.
fn having_aliases(
    pattern: &mut GraphPattern,
    chained: bool,
    charge: Charged<'_>,
) -> Result<(), Unwritten> {
    let (rewrite, chained) = match having_of(pattern) {
        Some(having) => (!chained && reads_an_alias(pattern, having), true),
        None => (false, chained),
    };
    match pattern {
        GraphPattern::Bgp { patterns } => patterns.retain(|triple| !is_hint(triple)),
        GraphPattern::Path { .. } | GraphPattern::Values { .. } => {}
        GraphPattern::Join { inputs } => {
            for input in inputs {
                having_aliases(input, chained, charge)?;
            }
        }
        GraphPattern::Union { inputs } => {
            for input in inputs {
                having_aliases(input, false, charge)?;
            }
        }
        GraphPattern::Minus { left, right } | GraphPattern::Lateral { left, right } => {
            having_aliases(left, false, charge)?;
            having_aliases(right, false, charge)?;
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            having_aliases(left, false, charge)?;
            having_aliases(right, false, charge)?;
            if let Some(expression) = expression {
                in_expression(expression, charge)?;
            }
        }
        GraphPattern::Filter { expr, inner } => {
            in_expression(expr, charge)?;
            having_aliases(inner, false, charge)?;
        }
        GraphPattern::Extend { inner, bindings } => {
            for (_, expression) in bindings {
                in_expression(expression, charge)?;
            }
            having_aliases(inner, chained, charge)?;
        }
        GraphPattern::OrderBy { inner, expression } => {
            for order in expression {
                let (OrderExpression::Asc(e) | OrderExpression::Desc(e)) = order;
                in_expression(e, charge)?;
            }
            having_aliases(inner, false, charge)?;
        }
        GraphPattern::Graph { inner, .. }
        | GraphPattern::Project { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. }
        | GraphPattern::Group { inner, .. }
        | GraphPattern::Service { inner, .. } => having_aliases(inner, false, charge)?,
    }
    if rewrite {
        with_aliases(pattern, charge, |filter, aliases| {
            write_aliases(filter, aliases, charge)
        })?;
    }
    Ok(())
}

/// Calls `f` on the filter of the `HAVING` under the chain of `SELECT` expressions at
/// `pattern` ([`having_under`]) and on the chain's aliases, in the order they are defined:
/// an alias may use the ones defined before it. (The parser in use rejects that next to
/// aggregates; the standard allows it.) Reading the aliases is charged to `charge` before
/// any of it is allocated ([`reading_weight`]) and released once `f` returns, so what stays
/// charged is what `f` built, charged before it was built.
fn with_aliases(
    pattern: &mut GraphPattern,
    charge: Charged<'_>,
    f: impl FnOnce(&mut GraphPattern, &[(Variable, Expression)]) -> Result<(), Unwritten>,
) -> Result<(), Unwritten> {
    let reading = match (charge, having_of(pattern)) {
        (Some(_), Some(_)) => reading_weight(pattern, true),
        _ => 0,
    };
    if let Some(charge) = charge {
        charge.take(reading)?;
    }
    // Made as long as the aliases are, as charged.
    let mut aliases = Vec::with_capacity(chain_bindings(pattern).count());
    let done = match having_under(pattern, &mut aliases) {
        Some(filter) => {
            aliases.reverse();
            f(filter, &aliases)
        }
        None => Ok(()),
    };
    drop(aliases);
    if let Some(charge) = charge {
        charge.release(reading);
    }
    done
}

/// The `HAVING` under the chain of `SELECT` expressions at `pattern`, found without
/// allocating ([`having_under`]); `None` if `pattern` isn't such a chain.
fn having_of(pattern: &GraphPattern) -> Option<&Expression> {
    let GraphPattern::Extend { .. } = pattern else {
        return None;
    };
    let mut at = pattern;
    loop {
        match at {
            GraphPattern::Extend { inner, .. } => at = &**inner,
            GraphPattern::Join { inputs } => match inputs.as_slice() {
                [left, GraphPattern::Values { .. }] => at = left,
                _ => return None,
            },
            GraphPattern::Filter { expr, inner }
                if matches!(**inner, GraphPattern::Group { .. }) =>
            {
                return Some(expr);
            }
            _ => return None,
        }
    }
}

/// The `SELECT` aliases along the chain at `pattern` down to its `HAVING`, outermost first,
/// without allocating.
fn chain_bindings(pattern: &GraphPattern) -> impl Iterator<Item = &(Variable, Expression)> {
    let mut at = Some(pattern);
    let mut bindings: std::slice::Iter<'_, (Variable, Expression)> = [].iter();
    std::iter::from_fn(move || {
        loop {
            if let Some(binding) = bindings.next() {
                return Some(binding);
            }
            match at? {
                GraphPattern::Extend {
                    inner,
                    bindings: here,
                } => {
                    bindings = here.iter();
                    at = Some(&**inner);
                }
                GraphPattern::Join { inputs } => {
                    at = match inputs.as_slice() {
                        [left, GraphPattern::Values { .. }] => Some(left),
                        _ => None,
                    }
                }
                _ => at = None,
            }
        }
    })
}

/// Whether `having` reads one of the `SELECT` aliases along the chain at `pattern`
/// ([`chain_bindings`]), found without allocating: the aliases' names are hashed into a
/// table on the stack, a share of them at a time, and each name `having` reads
/// ([`each_read`]) is looked up there, a hash found checked against that share's names.
#[inline(never)]
fn reads_an_alias(pattern: &GraphPattern, having: &Expression) -> bool {
    const SLOTS: usize = 1 << 10;
    let hash = |variable: &Variable| {
        let mut hasher = std::hash::DefaultHasher::new();
        variable.as_str().hash(&mut hasher);
        hasher.finish().max(1)
    };
    let mut table = [0u64; SLOTS];
    let mut done = 0;
    loop {
        table.fill(0);
        let share = || {
            chain_bindings(pattern)
                .skip(done)
                .take(SLOTS / 2)
                .map(|(variable, _)| variable)
        };
        let mut taken = 0;
        for variable in share() {
            let hashed = hash(variable);
            let mut slot = hashed as usize % SLOTS;
            while table[slot] != 0 {
                slot = (slot + 1) % SLOTS;
            }
            table[slot] = hashed;
            taken += 1;
        }
        if taken == 0 {
            return false;
        }
        let found = each_read(having, &mut |variable| {
            let wanted = hash(variable);
            let mut slot = wanted as usize % SLOTS;
            while table[slot] != 0 {
                if table[slot] == wanted {
                    return share().any(|alias| alias == variable);
                }
                slot = (slot + 1) % SLOTS;
            }
            false
        });
        if found {
            return true;
        }
        done += taken;
    }
}

/// Whether `f` holds for a variable `expression` reads the value of: not that of `BOUND`,
/// which asks about the variable itself, nor those inside `EXISTS`, which has its own
/// scope. Walked by recursion, which allocates nothing: the parser bounds how deep the
/// algebra nests, and the passes over it recurse that deep (ADR-0012).
fn each_read(expression: &Expression, f: &mut impl FnMut(&Variable) -> bool) -> bool {
    match expression {
        Expression::Variable(variable) => f(variable),
        Expression::Bound(_) | Expression::Exists(_) => false,
        _ => {
            let mut found = false;
            expression.each_child(|child| {
                if let (false, Node::Expression(child)) = (found, child) {
                    found = each_read(child, &mut *f);
                }
            });
            found
        }
    }
}

/// What a copy of an expression or a pattern holds, and how deep it nests
/// ([`GraphPattern::depth`]), walked by recursion, which allocates nothing ([`each_read`]).
#[derive(Default, Clone, Copy)]
struct Tally {
    held: usize,
    high: usize,
}

impl Tally {
    fn of(expression: &Expression) -> Self {
        Self::of_node(Node::Expression(expression))
    }

    fn of_node(node: Node<'_>) -> Self {
        let mut tally = Self::default();
        tally.high = tally.add(node);
        tally
    }

    /// Adds `node` and what is in it; how deep it nests.
    fn add(&mut self, node: Node<'_>) -> usize {
        self.held = self.held.saturating_add(node.own_bytes_in_full());
        let mut high = match node {
            Node::Pattern(GraphPattern::Path { path, .. }) => path_high(path),
            _ => 0,
        };
        match node {
            Node::Pattern(pattern) => pattern.each_child(|child| high = high.max(self.add(child))),
            Node::Expression(expression) => {
                expression.each_child(|child| high = high.max(self.add(child)));
            }
        }
        high.saturating_add(1)
    }
}

/// How deep a property path nests, as [`GraphPattern::depth`] counts it.
fn path_high(path: &PropertyPathExpression) -> usize {
    1 + match path {
        PropertyPathExpression::NamedNode(_) | PropertyPathExpression::NegatedPropertySet(_) => 0,
        PropertyPathExpression::Reverse(p)
        | PropertyPathExpression::ZeroOrMore(p)
        | PropertyPathExpression::OneOrMore(p)
        | PropertyPathExpression::ZeroOrOne(p) => path_high(p),
        PropertyPathExpression::Sequence(paths) | PropertyPathExpression::Alternative(paths) => {
            paths.iter().map(path_high).max().unwrap_or(0)
        }
    }
}

/// What an expression written out holds and how deep it nests (`high`), each variable that
/// `mention` weighs counted as that and each `EXISTS` as `exists` weighs it; and how deep
/// it nests as it stands (`plain`), each `EXISTS` as `exists` weighs it.
#[derive(Default, Clone, Copy)]
struct Weight {
    held: usize,
    high: usize,
    plain: usize,
}

impl Weight {
    fn written(
        expression: &Expression,
        mention: &dyn Fn(&Variable) -> Option<Self>,
        exists: &mut dyn FnMut(&Expression) -> Result<Self, Unwritten>,
    ) -> Result<Self, Unwritten> {
        match expression {
            Expression::Variable(variable) => {
                if let Some(weight) = mention(variable) {
                    return Ok(Self { plain: 1, ..weight });
                }
            }
            Expression::Exists(_) => return exists(expression),
            _ => {}
        }
        let mut weight = Self {
            held: Node::Expression(expression).own_bytes_in_full(),
            high: 0,
            plain: 0,
        };
        let mut failed = None;
        expression.each_child(|child| {
            if let (true, Node::Expression(child)) = (failed.is_none(), child) {
                match Self::written(child, mention, &mut *exists) {
                    Ok(under) => {
                        weight.held = weight.held.saturating_add(under.held);
                        weight.high = weight.high.max(under.high);
                        weight.plain = weight.plain.max(under.plain);
                    }
                    Err(unwritten) => failed = Some(unwritten),
                }
            }
        });
        if let Some(unwritten) = failed {
            return Err(unwritten);
        }
        weight.high = weight.high.saturating_add(1);
        weight.plain = weight.plain.saturating_add(1);
        Ok(weight)
    }

    /// An `EXISTS` copied as it is (`substitute`): what it holds, and how deep it nests.
    fn copied(expression: &Expression) -> Result<Self, Unwritten> {
        let tally = Tally::of(expression);
        Ok(Self {
            held: tally.held,
            high: tally.high,
            plain: tally.high,
        })
    }
}

/// What reading the aliases along the chain at `pattern` takes until they are written out
/// or weighed, weighed unbuilt: a copy of each ([`having_under`]) if `copied`, else a
/// reference to each ([`chain_aliases`]), in a list made as long as they are; their index
/// by name ([`Names`]); and what each weighs written out ([`Reading`]). Each list is made
/// at its length, and each slot is counted once: a copied alias's expression stands in its
/// slot of the list, so its copy is counted beyond that slot ([`Tally::of`]).
fn reading_weight(pattern: &GraphPattern, copied: bool) -> usize {
    use std::mem::size_of;
    let listed = match copied {
        true => size_of::<(Variable, Expression)>(),
        false => size_of::<(&Variable, &Expression)>(),
    };
    let per_alias = listed + size_of::<(&Variable, usize)>() + size_of::<Weight>();
    chain_bindings(pattern).fold(0usize, |weight, (variable, expression)| {
        let copy = match copied {
            true => (Tally::of(expression).held - size_of::<Expression>())
                .saturating_add(variable.as_str().len()),
            false => 0,
        };
        weight.saturating_add(copy).saturating_add(per_alias)
    })
}

/// Rewrites the patterns inside `EXISTS`.
fn in_expression(expression: &mut Expression, charge: Charged<'_>) -> Result<(), Unwritten> {
    match expression {
        Expression::Exists(pattern) => having_aliases(pattern, false, charge)?,
        Expression::NamedNode(_)
        | Expression::Literal(_)
        | Expression::Variable(_)
        | Expression::Bound(_) => {}
        Expression::Or(a, b)
        | Expression::And(a, b)
        | Expression::Equal(a, b)
        | Expression::SameTerm(a, b)
        | Expression::Greater(a, b)
        | Expression::GreaterOrEqual(a, b)
        | Expression::Less(a, b)
        | Expression::LessOrEqual(a, b)
        | Expression::Add(a, b)
        | Expression::Subtract(a, b)
        | Expression::Multiply(a, b)
        | Expression::Divide(a, b) => {
            in_expression(a, charge)?;
            in_expression(b, charge)?;
        }
        Expression::In(a, rest) => {
            in_expression(a, charge)?;
            for e in rest {
                in_expression(e, charge)?;
            }
        }
        Expression::UnaryPlus(a) | Expression::UnaryMinus(a) | Expression::Not(a) => {
            in_expression(a, charge)?;
        }
        Expression::If(a, b, c) => {
            in_expression(a, charge)?;
            in_expression(b, charge)?;
            in_expression(c, charge)?;
        }
        Expression::Coalesce(all) | Expression::FunctionCall(_, all) => {
            for e in all {
                in_expression(e, charge)?;
            }
        }
    }
    Ok(())
}

/// A `SELECT` alias as the rewrites read it, a copy or the parser's own: its name and the
/// expression it names.
trait Alias {
    fn name(&self) -> &Variable;
    fn expression(&self) -> &Expression;
}

impl Alias for (Variable, Expression) {
    fn name(&self) -> &Variable {
        &self.0
    }
    fn expression(&self) -> &Expression {
        &self.1
    }
}

impl Alias for (&Variable, &Expression) {
    fn name(&self) -> &Variable {
        self.0
    }
    fn expression(&self) -> &Expression {
        self.1
    }
}

/// What a `HAVING` reads of the `SELECT` aliases before it: their index by name, and what
/// each alias holds and how deep it nests, as it stands and written out, each alias it
/// reads written out in it ([`Weight::written`]).
struct Reading<'a> {
    at: Names<'a>,
    out: Vec<Weight>,
}

impl<'a> Reading<'a> {
    /// What `having` reads of `aliases` (in the order they are defined, each reading those
    /// before it), each `EXISTS` in them weighed by `exists`; `None` if it reads none.
    fn of<A: Alias>(
        having: &Expression,
        aliases: &'a [A],
        exists: &mut dyn FnMut(&Expression) -> Result<Weight, Unwritten>,
    ) -> Result<Option<Self>, Unwritten> {
        let at = Names::of(aliases.iter().map(|alias| alias.name()));
        if !each_read(having, &mut |v| at.get(v).is_some()) {
            return Ok(None);
        }
        let mut out = vec![Weight::default(); aliases.len()];
        for (i, alias) in aliases.iter().enumerate() {
            let mention = |v: &Variable| match at.get(v) {
                Some(j) if j < i => Some(out[j]),
                _ => None,
            };
            let weight = Weight::written(alias.expression(), &mention, exists)?;
            out[i] = weight;
        }
        Ok(Some(Self { at, out }))
    }

    /// A mention of `variable` in the `HAVING`, if it names an alias: the alias written out.
    fn mention(&self, variable: &Variable) -> Option<Weight> {
        self.at.get(variable).map(|j| self.out[j])
    }
}

/// The aliases' index by name: each name with its place in the order they are defined,
/// sorted by name in place, in a list made as long as they are ([`reading_weight`]); a
/// hashed table would hold more slots than are charged before it is made. A name given
/// twice is the later.
struct Names<'a>(Vec<(&'a Variable, usize)>);

impl<'a> Names<'a> {
    fn of(names: impl ExactSizeIterator<Item = &'a Variable>) -> Self {
        let mut list = Vec::with_capacity(names.len());
        list.extend(names.enumerate().map(|(i, name)| (name, i)));
        list.sort_unstable_by(|(a, i), (b, j)| a.as_str().cmp(b.as_str()).then(i.cmp(j)));
        Self(list)
    }

    /// Where `name` is defined, the later place if twice.
    fn get(&self, name: &Variable) -> Option<usize> {
        let end = self.0.partition_point(|(n, _)| n.as_str() <= name.as_str());
        let &(found, i) = self.0.get(end.checked_sub(1)?)?;
        (found == name).then_some(i)
    }
}

/// Writes out each alias the `HAVING` of `filter` (a filter on its group) reads as the
/// expression it names, at each mention, each alias it reads written out in it (module
/// docs): the `HAVING` evaluates each where it stands, on what it stands on. `aliases` are
/// in the order they are defined, each reading those before it. `BOUND(?alias)` and
/// `EXISTS` are left as they are: the one asks about the alias itself, the other has its
/// own scope. How deep what is written out nests was weighed before ([`written_high`]);
/// what it holds is charged to `charge` before it is written. A `HAVING` that reads no
/// alias is left as it is.
fn write_aliases(
    filter: &mut GraphPattern,
    aliases: &[(Variable, Expression)],
    charge: Charged<'_>,
) -> Result<(), Unwritten> {
    let GraphPattern::Filter { expr, .. } = filter else {
        return Ok(());
    };
    let Some(reading) = Reading::of(expr, aliases, &mut Weight::copied)? else {
        return Ok(());
    };
    if let Some(charge) = charge {
        let mention = |v: &Variable| reading.mention(v);
        charge.take(Weight::written(expr, &mention, &mut Weight::copied)?.held)?;
    }
    let at = &reading.at;
    *expr = substitute(expr, &|v| at.get(v).map(|j| written_out(j, aliases, at)));
    Ok(())
}

/// Alias `i` of `aliases` (indexed by name in `at`) written out, each alias it reads written
/// out in it ([`substitute`]). An alias that only names one before it is that one: a chain
/// of them is followed in a loop to its first other expression, so that only expressions
/// nest the recursion, as deep as the expression written out nests.
fn written_out(mut i: usize, aliases: &[(Variable, Expression)], at: &Names<'_>) -> Expression {
    while let Expression::Variable(v) = &aliases[i].1
        && let Some(j) = at.get(v)
        && j < i
    {
        i = j;
    }
    substitute(&aliases[i].1, &|v| match at.get(v) {
        Some(j) if j < i => Some(written_out(j, aliases, at)),
        _ => None,
    })
}

/// `expression` with each variable it reads ([`each_read`]) replaced by what `name` gives
/// for it, if anything; `BOUND` and `EXISTS` copied as they are. Built by recursion, as deep
/// as the expression it builds nests ([`written_high`] weighs that first).
fn substitute(
    expression: &Expression,
    name: &dyn Fn(&Variable) -> Option<Expression>,
) -> Expression {
    let sub = |e: &Expression| Box::new(substitute(e, name));
    let all = |es: &[Expression]| es.iter().map(|e| substitute(e, name)).collect();
    match expression {
        Expression::Variable(variable) => name(variable).unwrap_or_else(|| expression.clone()),
        Expression::NamedNode(_)
        | Expression::Literal(_)
        | Expression::Bound(_)
        | Expression::Exists(_) => expression.clone(),
        Expression::Or(a, b) => Expression::Or(sub(a), sub(b)),
        Expression::And(a, b) => Expression::And(sub(a), sub(b)),
        Expression::Equal(a, b) => Expression::Equal(sub(a), sub(b)),
        Expression::SameTerm(a, b) => Expression::SameTerm(sub(a), sub(b)),
        Expression::Greater(a, b) => Expression::Greater(sub(a), sub(b)),
        Expression::GreaterOrEqual(a, b) => Expression::GreaterOrEqual(sub(a), sub(b)),
        Expression::Less(a, b) => Expression::Less(sub(a), sub(b)),
        Expression::LessOrEqual(a, b) => Expression::LessOrEqual(sub(a), sub(b)),
        Expression::In(a, rest) => Expression::In(sub(a), all(rest)),
        Expression::Add(a, b) => Expression::Add(sub(a), sub(b)),
        Expression::Subtract(a, b) => Expression::Subtract(sub(a), sub(b)),
        Expression::Multiply(a, b) => Expression::Multiply(sub(a), sub(b)),
        Expression::Divide(a, b) => Expression::Divide(sub(a), sub(b)),
        Expression::UnaryPlus(a) => Expression::UnaryPlus(sub(a)),
        Expression::UnaryMinus(a) => Expression::UnaryMinus(sub(a)),
        Expression::Not(a) => Expression::Not(sub(a)),
        Expression::If(a, b, c) => Expression::If(sub(a), sub(b), sub(c)),
        Expression::Coalesce(es) => Expression::Coalesce(all(es)),
        Expression::FunctionCall(function, es) => {
            Expression::FunctionCall(function.clone(), all(es))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use nrese_rdf::charge::{Charge, Refused};
    use nrese_sparql_syntax::SparqlParser;

    use super::parse_query;

    /// The algebra of a query with the names the parser generates for aggregates (random
    /// per parse) numbered in order of appearance.
    fn shape(query: &nrese_sparql_syntax::Query) -> String {
        let printed = query.to_string();
        let mut names: Vec<String> = Vec::new();
        let mut out = String::new();
        let mut rest = printed.as_str();
        while let Some(at) = rest.find('?') {
            let end = rest[at + 1..]
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .map_or(rest.len(), |n| at + 1 + n);
            let name = &rest[at + 1..end];
            out.push_str(&rest[..=at]);
            // Generated names are a random u128 in hexadecimal.
            if name.len() >= 20 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                let number = names.iter().position(|n| n == name).unwrap_or_else(|| {
                    names.push(name.to_owned());
                    names.len() - 1
                });
                out.push_str(&format!("agg{number}"));
            } else {
                out.push_str(name);
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    }

    fn rewritten(text: &str) -> String {
        shape(&parse_query(text, None).unwrap())
    }

    fn standard(text: &str) -> String {
        shape(&SparqlParser::new().parse_query(text).unwrap())
    }

    const WHERE: &str = "WHERE { ?x <http://example.com/in> ?g ; <http://example.com/v> ?v }";

    /// Blazegraph's query hints are dropped, wherever they are; the rest stays.
    #[test]
    fn query_hints_are_dropped() {
        let with_hints = "PREFIX hint: <http://www.bigdata.com/queryHints#>
            SELECT ?x WHERE {
              hint:Query hint:optimizer \"None\" .
              ?x <http://example.com/p> ?y .
              hint:Prior hint:runFirst true .
              OPTIONAL { ?y <http://example.com/q> ?z . hint:Group hint:optimizer \"None\" }
              FILTER EXISTS { ?x <http://example.com/r> ?w . hint:SubQuery hint:runOnce true }
            }";
        let without = "SELECT ?x WHERE {
              ?x <http://example.com/p> ?y .
              OPTIONAL { ?y <http://example.com/q> ?z }
              FILTER EXISTS { ?x <http://example.com/r> ?w }
            }";
        assert_eq!(rewritten(with_hints), standard(without));
    }

    /// The answers to `query`, rows sorted, on a store where the group `ex:a` has members
    /// of value 1 and 3, `ex:b` two of value 1, `ex:c` one of value 5, and only `ex:a` has
    /// a label.
    fn answers(query: &nrese_sparql_syntax::Query) -> Vec<String> {
        outcome(query).unwrap_or_else(|error| panic!("{error}"))
    }

    /// [`answers`], or the error that stopped the query.
    fn outcome(query: &nrese_sparql_syntax::Query) -> Result<Vec<String>, String> {
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let data = "PREFIX ex: <http://example.com/> INSERT DATA {
            ex:x1 ex:in ex:a ; ex:v 1 . ex:x2 ex:in ex:a ; ex:v 3 .
            ex:x3 ex:in ex:b ; ex:v 1 . ex:x4 ex:in ex:b ; ex:v 1 .
            ex:x5 ex:in ex:c ; ex:v 5 . ex:a ex:label \"a\" }";
        let update = SparqlParser::new().parse_update(data).unwrap();
        let mut tx = engine.transaction();
        crate::apply_update(&mut tx, &update, &crate::UpdateOptions::default()).unwrap();
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let options = crate::QueryOptions::default();
        let mut rows: Vec<String> = match crate::evaluate_query(&snapshot, query, &options) {
            Ok(crate::QueryResults::Solutions(rows)) => {
                rows.map(|row| format!("{:?}", row.unwrap())).collect()
            }
            Ok(crate::QueryResults::Boolean(answer)) => vec![answer.to_string()],
            Ok(crate::QueryResults::Graph(triples)) => triples
                .map(|triple| format!("{:?}", triple.unwrap()))
                .collect(),
            Err(error) => return Err(error.to_string()),
        };
        rows.sort();
        Ok(rows)
    }

    /// The answers to `text` read by [`parse_query`], and by the standard parser.
    fn answers_both(text: &str) -> (Vec<String>, Vec<String>) {
        let standard = SparqlParser::new().parse_query(text).unwrap();
        (
            answers(&parse_query(text, None).unwrap()),
            answers(&standard),
        )
    }

    /// An alias in `HAVING` means its expression. `BOUND(?g)` and the group variable keep
    /// their meaning.
    #[test]
    fn having_on_an_alias_means_its_expression() {
        let select = "SELECT ?g (COUNT(?x) AS ?n) (SUM(?v) / COUNT(?x) AS ?mean)";
        let with_alias = format!(
            "{select} {WHERE} GROUP BY ?g HAVING (?n > 1 && ?mean >= 2 && BOUND(?g) && ?g != 3)"
        );
        let written_out = format!(
            "{select} {WHERE} GROUP BY ?g
             HAVING (COUNT(?x) > 1 && SUM(?v) / COUNT(?x) >= 2 && BOUND(?g) && ?g != 3)"
        );
        let (expected, _) = answers_both(&written_out);
        // Only `ex:a` has more than one member and a mean of 2 or more.
        assert_eq!(expected.len(), 1, "{expected:?}");
        let (extended, standard) = answers_both(&with_alias);
        assert_eq!(extended, expected);
        assert_ne!(standard, expected);
    }

    /// Spec: a HAVING on aliases is the HAVING with each alias written out in its place, a
    /// refusal included: what can stop a query (here an `EXISTS` over a `SERVICE` whose
    /// endpoint has no value) is evaluated where, and on what, the HAVING written out
    /// evaluates it. Not after a condition that is false, as an alias or as a condition
    /// beside one: the query answers no row. Before a false one, it stops the query.
    #[test]
    fn what_can_stop_a_query_is_evaluated_where_the_having_written_out_evaluates_it() {
        const STOPS: &str = "EXISTS { SERVICE ?endpoint { ?s <urn:p> ?o } }";
        let group = "WHERE { VALUES ?g { 1 } } GROUP BY ?g";
        let query = |select: &str, having: &str| {
            format!("SELECT ?g (0 AS ?a){select} {group} HAVING ({having})")
        };
        let cases = [
            (
                query("", &format!("?a = 1 && IF({STOPS}, true, false)")),
                query("", &format!("0 = 1 && IF({STOPS}, true, false)")),
                false,
            ),
            (
                query(
                    &format!(" ({STOPS} AS ?ok)"),
                    "?a = 1 && IF(?ok, true, false)",
                ),
                query(
                    &format!(" ({STOPS} AS ?ok)"),
                    &format!("0 = 1 && IF({STOPS}, true, false)"),
                ),
                false,
            ),
            (
                query("", &format!("IF({STOPS}, ?a = 0, false) && ?g = 2")),
                query("", &format!("IF({STOPS}, 0 = 0, false) && ?g = 2")),
                true,
            ),
        ];
        for (with_alias, written_out, stops) in cases {
            let standard = SparqlParser::new().parse_query(&written_out).unwrap();
            let expected = outcome(&standard);
            assert_eq!(expected.is_err(), stops, "{written_out}: {expected:?}");
            let read = outcome(&parse_query(&with_alias, None).unwrap());
            assert_eq!(read, expected, "{with_alias}");
        }
    }

    /// In subqueries, inside `EXISTS`, under `ORDER BY`, and with a trailing `VALUES`.
    #[test]
    fn having_is_found_wherever_a_select_can_stand() {
        let inner = |having: &str| {
            format!("SELECT ?g (COUNT(?x) AS ?n) {WHERE} GROUP BY ?g HAVING ({having} > 1)")
        };
        let around: [&dyn Fn(&str) -> String; 5] = [
            &|q| format!("SELECT ?g WHERE {{ {{ {q} }} ?g ?p ?o }}"),
            // On the labelled group only: elsewhere no group passes either way.
            &|q| format!("ASK {{ ?g <http://example.com/label> ?o FILTER NOT EXISTS {{ {q} }} }}"),
            &|q| format!("{q} ORDER BY DESC(?n) LIMIT 3"),
            &|q| format!("{q} VALUES ?g {{ <http://example.com/a> }}"),
            &|q| format!("CONSTRUCT {{ ?g ?p ?n }} WHERE {{ ?g ?p ?o OPTIONAL {{ {q} }} }}"),
        ];
        for wrap in around {
            let with_alias = wrap(&inner("?n"));
            let (expected, _) = answers_both(&wrap(&inner("COUNT(?x)")));
            let (extended, standard) = answers_both(&with_alias);
            assert_eq!(extended, expected, "{with_alias}");
            assert_ne!(standard, expected, "{with_alias}");
        }
    }

    /// Standard queries come out as the parser built them.
    #[test]
    fn queries_without_the_extension_are_unchanged() {
        for text in [
            "SELECT ?s WHERE { ?s ?p ?o }".to_owned(),
            format!("SELECT ?g (COUNT(?x) AS ?n) {WHERE} GROUP BY ?g HAVING (COUNT(?x) > 1)"),
            format!("SELECT ?g (SUM(?v) AS ?n) {WHERE} GROUP BY ?g HAVING (?g > 1)"),
            // `?n` of the outer query isn't an alias of the subquery that has the HAVING.
            format!("SELECT (?g AS ?n) WHERE {{ SELECT ?g {WHERE} GROUP BY ?g HAVING (?n > 1) }}"),
            // A filter that isn't a HAVING: the alias is defined above it, not visible in it.
            "SELECT (?o + 1 AS ?n) WHERE { ?s ?p ?o FILTER(?n > 1) }".to_owned(),
        ] {
            assert_eq!(rewritten(&text), standard(&text), "{text}");
        }
    }

    /// Spec: a request's parse is charged for what it holds, the aliases the HAVING rewrite
    /// writes out included, before they are written. With room for exactly what the parser
    /// itself takes, a query whose HAVING reads a chain of SELECT aliases is refused; the same
    /// room holds the parser's own charge for it.
    #[test]
    fn a_charged_parse_charges_what_the_having_rewrite_builds() {
        let aliases: String = (1..64)
            .map(|i| format!(" (?a{} + 1 AS ?a{i})", i - 1))
            .collect();
        let text = format!("SELECT (1 AS ?a0){aliases} {WHERE} GROUP BY ?g HAVING (?a63 > 0)");
        let parser_alone = room(usize::MAX);
        SparqlParser::charged(parser_alone.clone())
            .parse_query(&text)
            .expect("parsed");
        let own = parser_alone.peak.load(Relaxed);
        assert!(super::parse_query_charged(&text, None, room(own)).is_err());
        assert!(super::parse_query_charged(&text, None, room(usize::MAX)).is_ok());
    }

    /// Spec: a request's parse is charged for what it holds, and the HAVING rewrite builds
    /// nothing where the HAVING reads no SELECT alias: with room for exactly what the parser
    /// itself takes, such a query beside SELECT expressions is read.
    #[test]
    fn a_charged_parse_of_a_having_on_no_alias_takes_the_parser_s_own_room() {
        let text = format!(
            "SELECT ?g (COUNT(?x) AS ?n) (STR(?g) AS ?s) {WHERE} GROUP BY ?g \
             HAVING (COUNT(?x) > 1 && BOUND(?n))"
        );
        let parser_alone = room(usize::MAX);
        SparqlParser::charged(parser_alone.clone())
            .parse_query(&text)
            .expect("parsed");
        let own = parser_alone.peak.load(Relaxed);
        assert!(super::parse_query_charged(&text, None, room(own)).is_ok());
    }

    /// Spec: an alias is read at each mention, so a HAVING on a chain of aliases, each
    /// reading the one before twice, writes out as much as the chain written out holds, and
    /// it is charged before it is written: room for what the parser itself takes, many times
    /// over, refuses it.
    #[test]
    fn a_charged_parse_charges_an_alias_at_each_mention() {
        let aliases: String = (1..=16)
            .map(|i| format!(" (CONCAT(?a{0}, ?a{0}) AS ?a{i})", i - 1))
            .collect();
        let text = format!(
            "SELECT (STR(?g) AS ?a0){aliases} {WHERE} GROUP BY ?g HAVING (STRLEN(?a16) > 0)"
        );
        let parser_alone = room(usize::MAX);
        SparqlParser::charged(parser_alone.clone())
            .parse_query(&text)
            .expect("parsed");
        let own = parser_alone.peak.load(Relaxed);
        assert!(super::parse_query_charged(&text, None, room(8 * own)).is_err());
        assert!(super::parse_query_charged(&text, None, room(usize::MAX)).is_ok());
    }

    /// A charge on `nrese-exec`'s budget, as a request's parse is charged (`nrese-store`'s
    /// `ParseCharge`), so that a measurement holds what is allocated against it.
    #[derive(Debug)]
    struct Reserved<'b>(std::sync::Mutex<nrese_exec::Reservation<&'b nrese_exec::Budget>>);

    impl Charge for Reserved<'_> {
        fn take(&self, bytes: usize) -> Result<(), Refused> {
            let mut held = self.0.lock().unwrap_or_else(|p| p.into_inner());
            held.charge(bytes).map_err(|e| Refused(Arc::new(e)))
        }
        fn release(&self, bytes: usize) {
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release(bytes);
        }
    }

    /// The most that rewriting `text`'s HAVINGs held beyond what it charged, measured by the
    /// test binary's counting allocator ([`nrese_exec::measure`]). The rewrite runs as a
    /// charged parse runs it once the parser has read the text: the depth weighed, then each
    /// HAVING written out. The parser's own work is done before the measurement.
    fn held_beyond_charge(text: &str) -> usize {
        let mut query = SparqlParser::new().parse_query(text).expect("parsed");
        let nrese_sparql_syntax::Query::Select { pattern, .. } = &mut query else {
            panic!("a SELECT")
        };
        let budget = nrese_exec::Budget::unlimited();
        let (rewritten, excess) = nrese_exec::measure::measure_within(&budget, || {
            let reserved = Reserved(std::sync::Mutex::new(nrese_exec::Reservation::new(&budget)));
            let charge: &dyn Charge = &reserved;
            let within = matches!(
                super::written_high(pattern, Some(charge)),
                Ok(depth) if depth <= nrese_sparql_syntax::DEFAULT_MAX_NESTING
            );
            let rewritten = within && super::having_aliases(pattern, false, Some(charge)).is_ok();
            // What was written out, freed before its charge is released.
            *pattern = nrese_sparql_syntax::algebra::GraphPattern::Bgp {
                patterns: Vec::new(),
            };
            drop(reserved);
            rewritten
        });
        assert!(rewritten, "{text}: rewritten");
        excess
    }

    /// Spec: a charged parse never holds more than it took: what the HAVING rewrite allocates
    /// while it reads the aliases (their list, their index by name, what each weighs) is
    /// charged before it is allocated, for a HAVING on one alias as on many, and so is what
    /// it writes out.
    #[test]
    fn the_having_rewrite_holds_no_more_than_it_charges() {
        if !nrese_exec::measure::alone() {
            return;
        }
        for n in [1, 2, 3, 4, 5, 9, 17, 33] {
            let aliases: String = (1..n)
                .map(|i| format!(" (CONCAT(?a{}, \"x\") AS ?a{i})", i - 1))
                .collect();
            let last = n - 1;
            let text = format!(
                "SELECT (STR(?g) AS ?a0){aliases} {WHERE} GROUP BY ?g HAVING (STRLEN(?a{last}) > 0)"
            );
            assert_eq!(held_beyond_charge(&text), 0, "{n} aliases");
        }
    }

    /// Spec: reading a HAVING's aliases reserves what the reading allocates, each slot once:
    /// per alias, its slot in the list of copies, in the index by name and in the weights,
    /// and what its copy holds beyond its slot (the name's text, the expression's sub-nodes
    /// and its text). With room for exactly that, the aliases are read; with a byte less,
    /// they are refused.
    #[test]
    fn reading_a_having_s_aliases_reserves_each_slot_once() {
        use nrese_sparql_syntax::Query;
        use nrese_sparql_syntax::algebra::{Expression, GraphPattern};
        use nrese_sparql_syntax::term::Variable;
        use nrese_sparql_syntax::visit::Node;
        use std::mem::size_of;
        let text = format!(
            "SELECT ?g (STR(?g) AS ?a0) (CONCAT(?a0, \"x\") AS ?a1) {WHERE} GROUP BY ?g \
             HAVING (STRLEN(?a1) > 0)"
        );
        let mut query = SparqlParser::new().parse_query(&text).expect("parsed");
        let Query::Select { pattern, .. } = &mut query else {
            panic!("a SELECT")
        };
        // The chain of SELECT expressions under the projection, where the rewrite reads it.
        let GraphPattern::Project { inner: pattern, .. } = pattern else {
            panic!("a projection")
        };
        let slots = size_of::<(Variable, Expression)>()
            + size_of::<(&Variable, usize)>()
            + size_of::<super::Weight>();
        let copy = |(name, expression): &(Variable, Expression)| {
            let beyond = Node::Expression(expression).held_bytes() - size_of::<Expression>();
            slots + name.as_str().len() + beyond
        };
        let exact: usize = super::chain_bindings(pattern).map(copy).sum();
        assert_eq!(super::chain_bindings(pattern).count(), 2);
        let mut read = |limit: usize| {
            let room = room(limit);
            let charge: &dyn Charge = &*room;
            super::with_aliases(pattern, Some(charge), |_, _| Ok(())).is_ok()
        };
        assert!(read(exact), "refused with room for {exact} bytes");
        assert!(!read(exact - 1), "read with room for {} bytes", exact - 1);
    }

    /// Spec: an outer HAVING's charge counts each copy of an `EXISTS` it writes out as the
    /// copy is, with the HAVING inside it written out: rewriting a HAVING that reads twice an
    /// alias holding a subquery, whose own HAVING reads a chain of aliases, holds no
    /// more than it charged.
    #[test]
    fn an_exists_copied_by_a_having_is_charged_with_its_inner_having_written_out() {
        if !nrese_exec::measure::alone() {
            return;
        }
        let chain: String = (1..=10)
            .map(|i| format!(" (CONCAT(?b{0}, ?b{0}) AS ?b{i})", i - 1))
            .collect();
        let inner = format!(
            "SELECT ?y (STR(?y) AS ?b0){chain} WHERE {{ ?y <http://example.com/q> ?z }} \
             GROUP BY ?y HAVING (STRLEN(?b10) > 0)"
        );
        let text =
            format!("SELECT ?g (EXISTS {{ {inner} }} AS ?d) {WHERE} GROUP BY ?g HAVING (?d && ?d)");
        assert_eq!(held_beyond_charge(&text), 0);
    }

    /// Whether `refused` is the refusal of a HAVING whose aliases written out nest past the
    /// parser's limit: it says what makes the flat text deep, and isn't a memory refusal.
    fn refused_for_aliases_written_out(refused: &nrese_sparql_syntax::SparqlSyntaxError) -> bool {
        let limit = nrese_sparql_syntax::DEFAULT_MAX_NESTING;
        refused.memory_refusal().is_none()
            && refused
                .message()
                .contains("SELECT aliases this HAVING names")
            && refused
                .message()
                .contains(&format!("nested deeper than {limit} levels"))
    }

    /// Spec: a HAVING reads each alias written out at each mention, and what is written out
    /// nests no deeper than the parser lets a query nest: a chain of aliases deeper than that
    /// is refused, with a refusal that says the aliases make it so, whether its first alias
    /// calls a function with a new value at each call or not.
    #[test]
    fn an_alias_written_out_past_the_nesting_limit_is_refused() {
        let chain = |first: &str| {
            let aliases: String = (1..=2 * nrese_sparql_syntax::DEFAULT_MAX_NESTING)
                .map(|i| format!(" (CONCAT(?a{}, \"x\") AS ?a{i})", i - 1))
                .collect();
            let last = 2 * nrese_sparql_syntax::DEFAULT_MAX_NESTING;
            format!(
                "SELECT ({first} AS ?a0){aliases} {WHERE} GROUP BY ?g HAVING (STRLEN(?a{last}) > 0)"
            )
        };
        for first in ["STR(?g)", "STRUUID()"] {
            let text = chain(first);
            SparqlParser::new()
                .parse_query(&text)
                .expect("the parser reads it");
            let refused = parse_query(&text, None).expect_err("refused");
            assert!(
                refused_for_aliases_written_out(&refused),
                "{first}: {refused}"
            );
        }
    }

    /// Spec: an update's `WHERE` is read as a query's pattern is: a subquery there whose
    /// HAVING reads a chain of aliases that, written out, nests deeper than the parser lets a
    /// query nest is refused as the query alone is, with the refusal that says the aliases
    /// make it so, in whichever of the update's operations it stands.
    #[test]
    fn an_update_s_subquery_whose_aliases_nest_too_deep_is_refused() {
        let limit = nrese_sparql_syntax::DEFAULT_MAX_NESTING;
        let aliases: String = (1..=2 * limit)
            .map(|i| format!(" (CONCAT(?a{}, \"x\") AS ?a{i})", i - 1))
            .collect();
        let last = 2 * limit;
        let query = format!(
            "SELECT ?g (STR(?g) AS ?a0){aliases} {WHERE} GROUP BY ?g HAVING (STRLEN(?a{last}) > 0)"
        );
        let insert = format!(
            "INSERT {{ <http://example.com/m> <http://example.com/r> ?g }} WHERE {{ {{ {query} }} }}"
        );
        let after =
            format!("INSERT DATA {{ <http://example.com/a> <http://example.com/b> 1 }} ; {insert}");
        for (case, text) in [("alone", &insert), ("after another operation", &after)] {
            SparqlParser::new()
                .parse_update(text)
                .expect("the parser reads it");
            let refused = super::parse_update_charged(text, std::iter::empty(), room(usize::MAX))
                .expect_err("refused");
            assert!(
                refused_for_aliases_written_out(&refused),
                "{case}: {refused}"
            );
        }
    }

    /// Spec: the rewrite leaves a group's aggregates as the parser read them, a HAVING in an
    /// EXISTS in one too, so such a HAVING is read as it stands: a subquery there whose
    /// HAVING reads the end of a long chain of drawing aliases is read as the parser reads
    /// it, at any length, and a charged parse holds no more for it than for the same chain
    /// over a call that doesn't draw.
    #[test]
    fn a_having_in_an_aggregate_is_read_as_it_stands() {
        let query = |first: &str, link: &str, chain: usize| {
            let aliases: String = (1..=chain)
                .map(|i| {
                    format!(
                        " ({} AS ?b{i})",
                        link.replace("{0}", &format!("?b{}", i - 1))
                    )
                })
                .collect();
            format!(
                "SELECT (COUNT(EXISTS {{ SELECT ?y ({first} AS ?b0){aliases} \
                 WHERE {{ ?y <http://example.com/q> ?z }} GROUP BY ?y \
                 HAVING (STRLEN(?b{chain}) > 0) }}) AS ?n) {WHERE}"
            )
        };
        let parser = SparqlParser::new();
        for chain in [1, 121, 1_000] {
            let text = query("BNODE()", "CONCAT({0}, \"x\")", chain);
            parser
                .parse_query(&text)
                .expect("the parser reads the query");
            if let Err(refused) = parse_query(&text, None) {
                panic!("chain {chain}: {refused}");
            }
        }
        let plain = room(usize::MAX);
        let chained = |first: &str| query(first, "CONCAT({0}, {0})", 16);
        super::parse_query_charged(&chained("STR(?y)"), None, plain.clone()).expect("parsed");
        let plain = plain.peak.load(Relaxed);
        if let Err(refused) =
            super::parse_query_charged(&chained("STRUUID()"), None, room(2 * plain))
        {
            panic!("room for twice the chain over STR: {refused}");
        }
    }

    /// A query, and its standard form: the same with each alias its HAVINGs read written
    /// out at each mention, each alias in that written out in turn.
    type Written = (String, String);

    /// A shape of query, by its size.
    type Shape = fn(usize) -> Written;

    /// `?d`, an alias that holds `EXISTS` around a subquery whose own HAVING reads a drawing
    /// alias at the end of a chain of `chain` more, read in a HAVING with `pad` terms.
    fn exists_alias(chain: usize, pad: usize) -> Written {
        let first = "BNODE()".to_owned();
        let aliases: String = (1..=chain)
            .map(|i| format!(" (CONCAT(?b{}, \"x\") AS ?b{i})", i - 1))
            .collect();
        let end = (0..chain).fold(first.clone(), |e, _| format!("CONCAT({e}, \"x\")"));
        let inner = |mention: &str| {
            format!(
                "SELECT ?y ({first} AS ?b0){aliases} WHERE {{ ?y <http://example.com/q> ?z }} \
                 GROUP BY ?y HAVING (STRLEN({mention}) > 0)"
            )
        };
        let outer = |inner: &str, mention: &str| {
            format!(
                "SELECT ?g (EXISTS {{ {inner} }} AS ?d) WHERE {{ ?x <http://example.com/p> ?g }} \
                 GROUP BY ?g HAVING (IF({mention}, 1, 0){} = 1)",
                " + 0".repeat(pad)
            )
        };
        let written = inner(&end);
        (
            outer(&inner(&format!("?b{chain}")), "?d"),
            outer(&written, &format!("EXISTS {{ {written} }}")),
        )
    }

    /// `levels` grouped queries, each the next one's alias `?d` inside `EXISTS`, each with a
    /// HAVING of `pad` terms on its own `?d`; the innermost's draws.
    fn exists_aliases(levels: usize, pad: usize) -> Written {
        let pad = " + 0".repeat(pad);
        let level = |j: usize, alias: &str, mention: &str| {
            format!(
                "SELECT ?y{j} ({alias} AS ?d{j}) WHERE {{ ?y{j} <http://example.com/q> ?z{j} }} \
                 GROUP BY ?y{j} HAVING (IF({mention}, 1, 0){pad} = 1)"
            )
        };
        let (mut text, mut standard) = (
            level(0, "BNODE()", "isBlank(?d0)"),
            level(0, "BNODE()", "isBlank(BNODE())"),
        );
        for j in 1..levels {
            let (alias, written) = (
                format!("EXISTS {{ {text} }}"),
                format!("EXISTS {{ {standard} }}"),
            );
            text = level(j, &alias, &format!("?d{j}"));
            standard = level(j, &written, &written);
        }
        (text, standard)
    }

    /// Spec: an alias is read written out at each mention, with what is in it: where it
    /// holds `EXISTS` around a subquery whose own HAVING reads an alias, that HAVING written
    /// out too, where the outer HAVING places it. A query is read if its standard form nests
    /// within the parser's limit, and refused for its aliases if not: such an alias in a
    /// HAVING of many terms, the subquery's HAVING on a long chain of aliases, and such
    /// aliases inside one another; each up to the limit, one past it, and as far past it as
    /// the parser still reads the query.
    #[test]
    fn an_alias_written_out_is_weighed_with_the_having_inside_it() {
        let parser = SparqlParser::new();
        let unlimited = SparqlParser::new().with_max_nesting(usize::MAX);
        let shapes: [(&str, Shape, usize); 3] = [
            ("pad", |pad| exists_alias(1, pad), 116),
            ("chain", |chain| exists_alias(chain, 116), 119),
            ("levels", |levels| exists_aliases(levels, 42), 8),
        ];
        for (name, shape, far) in shapes {
            let fits = |n: usize| parser.parse_query(&shape(n).1).is_ok();
            let edge = (0..=far)
                .find(|&n| !fits(n))
                .expect("past the limit before");
            for n in [edge.saturating_sub(1), edge, far] {
                let (text, standard) = shape(n);
                parser
                    .parse_query(&text)
                    .expect("the parser reads the query");
                unlimited.parse_query(&standard).expect("a standard form");
                let read = parse_query(&text, None);
                match (fits(n), read) {
                    (true, Ok(_)) => {}
                    (false, Err(refused)) => {
                        assert!(
                            refused_for_aliases_written_out(&refused),
                            "{name} {n}: {refused}"
                        );
                    }
                    (fits, read) => panic!(
                        "{name} {n}: standard form within the limit {fits}, read {:?}",
                        read.map(|_| ()).map_err(|e| e.to_string())
                    ),
                }
            }
        }
    }

    /// Room for `limit` bytes; what it held at most.
    #[derive(Debug)]
    struct Room {
        limit: usize,
        used: AtomicUsize,
        peak: AtomicUsize,
    }

    impl Charge for Room {
        fn take(&self, bytes: usize) -> Result<(), Refused> {
            let more = |used: usize| used.checked_add(bytes).filter(|u| *u <= self.limit);
            match self.used.fetch_update(Relaxed, Relaxed, more) {
                Ok(before) => {
                    self.peak.fetch_max(before + bytes, Relaxed);
                    Ok(())
                }
                Err(_) => Err(Refused(Arc::new(std::fmt::Error))),
            }
        }
        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Relaxed);
        }
    }

    fn room(limit: usize) -> Arc<Room> {
        Arc::new(Room {
            limit,
            used: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        })
    }
}
