//! Parsing with the rewrites that make queries written for other stores mean here what
//! they mean there. Each rewrite turns a query into standard SPARQL algebra, so both
//! executors evaluate it without knowing about the extension.
//!
//! **`HAVING` on a `SELECT` alias.** `SELECT (SUM(?x) AS ?total) … HAVING (?total > 0)`:
//! in the standard, `HAVING` is evaluated before the `SELECT` expressions, so `?total` is
//! unbound there and no group passes. Jena and QLever read the alias as its expression,
//! and queries in the wild rely on it. [`parse_query`] replaces such a
//! variable in `HAVING` by the expression it names.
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

use std::collections::HashMap;

use nrese_rdf::charge::{Charge, Refused};
use nrese_rdf::{GraphNameRef, NamedNode, Variable};
use nrese_sparql_syntax::algebra::{Expression, GraphPattern, OrderExpression};
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::Node;
use nrese_sparql_syntax::{Query, SparqlParser, SparqlSyntaxError};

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
/// ([`SparqlParser::charged`]).
pub fn parse_query_charged(
    text: &str,
    prefixes: Option<&std::collections::BTreeMap<String, String>>,
    charge: std::sync::Arc<dyn Charge>,
) -> Result<Query, SparqlSyntaxError> {
    let parser = SparqlParser::charged(std::sync::Arc::clone(&charge));
    parse_query_by(parser, text, prefixes, Some(&*charge))
}

/// What the rewrites are charged to, if anything.
type Charged<'c> = Option<&'c dyn Charge>;

fn parse_query_by(
    mut parser: SparqlParser,
    text: &str,
    prefixes: Option<&std::collections::BTreeMap<String, String>>,
    charge: Charged<'_>,
) -> Result<Query, SparqlSyntaxError> {
    for (prefix, namespace) in prefixes.into_iter().flatten() {
        // A namespace that isn't an IRI can't be a prefix; the query fails as without it.
        parser = match parser
            .clone()
            .with_prefix(prefix.clone(), namespace.clone())
        {
            Ok(with) => with,
            Err(_) => parser,
        };
    }
    let mut query = parser.parse_query(text)?;
    let (Query::Select { pattern, .. }
    | Query::Construct { pattern, .. }
    | Query::Describe { pattern, .. }
    | Query::Ask { pattern, .. }) = &mut query;
    having_aliases(pattern, charge).map_err(SparqlSyntaxError::refused)?;
    Ok(query)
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

/// The `HAVING` expression under a chain of `SELECT` expressions, which are collected
/// into `aliases` on the way down. A trailing `VALUES` sits between the two.
fn having_under<'a>(
    pattern: &'a mut GraphPattern,
    aliases: &mut Vec<(Variable, Expression)>,
) -> Option<&'a mut Expression> {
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
        GraphPattern::Filter { expr, inner } if matches!(**inner, GraphPattern::Group { .. }) => {
            Some(expr)
        }
        _ => None,
    }
}

/// Rewrites every `HAVING` in `pattern` (subqueries included) that names `SELECT` aliases,
/// and drops query hints from its basic graph patterns. What a rewrite writes out is charged
/// to `charge` before it is written.
fn having_aliases(pattern: &mut GraphPattern, charge: Charged<'_>) -> Result<(), Refused> {
    if matches!(pattern, GraphPattern::Extend { .. }) {
        let mut aliases = Vec::new();
        if let Some(having) = having_under(pattern, &mut aliases) {
            // Innermost first: an alias may use the ones defined before it. (The parser
            // in use rejects that next to aggregates; the standard allows it.) Each alias
            // written out weighs what it reads written out: weighed in that order, unbuilt.
            if let Some(charge) = charge {
                let mut sizes: HashMap<&Variable, usize> = HashMap::new();
                for (variable, expression) in aliases.iter().rev() {
                    sizes.insert(variable, written_out(expression, &sizes));
                }
                let written = written_out(having, &sizes);
                charge.take(sizes.into_values().fold(written, usize::saturating_add))?;
            }
            let mut resolved: HashMap<Variable, Expression> = HashMap::new();
            for (variable, expression) in aliases.into_iter().rev() {
                let expression = substitute(&expression, &resolved);
                resolved.insert(variable, expression);
            }
            *having = substitute(having, &resolved);
        }
    }
    match pattern {
        GraphPattern::Bgp { patterns } => patterns.retain(|triple| !is_hint(triple)),
        GraphPattern::Path { .. } | GraphPattern::Values { .. } => {}
        GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
            for input in inputs {
                having_aliases(input, charge)?;
            }
        }
        GraphPattern::Minus { left, right } | GraphPattern::Lateral { left, right } => {
            having_aliases(left, charge)?;
            having_aliases(right, charge)?;
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            having_aliases(left, charge)?;
            having_aliases(right, charge)?;
            if let Some(expression) = expression {
                in_expression(expression, charge)?;
            }
        }
        GraphPattern::Filter { expr, inner } => {
            in_expression(expr, charge)?;
            having_aliases(inner, charge)?;
        }
        GraphPattern::Extend { inner, bindings } => {
            for (_, expression) in bindings {
                in_expression(expression, charge)?;
            }
            having_aliases(inner, charge)?;
        }
        GraphPattern::OrderBy { inner, expression } => {
            for order in expression {
                let (OrderExpression::Asc(e) | OrderExpression::Desc(e)) = order;
                in_expression(e, charge)?;
            }
            having_aliases(inner, charge)?;
        }
        GraphPattern::Graph { inner, .. }
        | GraphPattern::Project { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. }
        | GraphPattern::Group { inner, .. }
        | GraphPattern::Service { inner, .. } => having_aliases(inner, charge)?,
    }
    Ok(())
}

/// Rewrites the patterns inside `EXISTS`.
fn in_expression(expression: &mut Expression, charge: Charged<'_>) -> Result<(), Refused> {
    match expression {
        Expression::Exists(pattern) => having_aliases(pattern, charge)?,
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

/// What `expression` takes with each variable of `sizes` written out as what `sizes` gives
/// it ([`substitute`]): weighed, not built.
fn written_out(expression: &Expression, sizes: &HashMap<&Variable, usize>) -> usize {
    let mut bytes = 0usize;
    expression.find(&mut |node| {
        let alias = match node {
            Node::Expression(Expression::Variable(v)) => sizes.get(v).copied(),
            _ => None,
        };
        bytes = bytes.saturating_add(alias.unwrap_or_else(|| node.own_bytes()));
        false
    });
    bytes
}

/// `expression` with each variable of `definitions` replaced by its definition.
fn substitute(expression: &Expression, definitions: &HashMap<Variable, Expression>) -> Expression {
    let sub = |e: &Expression| Box::new(substitute(e, definitions));
    let all = |es: &[Expression]| es.iter().map(|e| substitute(e, definitions)).collect();
    match expression {
        Expression::Variable(variable) => definitions
            .get(variable)
            .cloned()
            .unwrap_or_else(|| expression.clone()),
        // `BOUND(?alias)` asks about the alias, and `EXISTS` has its own scope.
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
        assert_eq!(rewritten(&with_alias), standard(&written_out));
        assert_ne!(standard(&with_alias), standard(&written_out));
    }

    /// In subqueries, inside `EXISTS`, under `ORDER BY`, and with a trailing `VALUES`.
    #[test]
    fn having_is_found_wherever_a_select_can_stand() {
        let inner = |having: &str| {
            format!("SELECT ?g (COUNT(?x) AS ?n) {WHERE} GROUP BY ?g HAVING ({having} > 1)")
        };
        let around: [&dyn Fn(&str) -> String; 5] = [
            &|q| format!("SELECT ?g WHERE {{ {{ {q} }} ?g ?p ?o }}"),
            &|q| format!("ASK {{ ?g ?p ?o FILTER NOT EXISTS {{ {q} }} }}"),
            &|q| format!("{q} ORDER BY DESC(?n) LIMIT 3"),
            &|q| format!("{q} VALUES ?g {{ <http://example.com/a> }}"),
            &|q| format!("CONSTRUCT {{ ?g ?p ?n }} WHERE {{ ?g ?p ?o OPTIONAL {{ {q} }} }}"),
        ];
        for wrap in around {
            let with_alias = wrap(&inner("?n"));
            let written_out = wrap(&inner("COUNT(?x)"));
            assert_eq!(
                rewritten(&with_alias),
                standard(&written_out),
                "{with_alias}"
            );
            assert_ne!(
                standard(&with_alias),
                standard(&written_out),
                "{with_alias}"
            );
        }
    }

    /// An alias written out in `HAVING` is charged before it is written: a `HAVING` that
    /// fits its charge reads as without one, and one past it is refused before it is written.
    #[test]
    fn a_having_is_charged_before_its_aliases_are_written_out() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        use nrese_rdf::charge::{Charge, Refused};

        #[derive(Debug)]
        struct Room(AtomicUsize);
        impl Charge for Room {
            fn take(&self, bytes: usize) -> Result<(), Refused> {
                let left = |room: usize| room.checked_sub(bytes);
                match self.0.fetch_update(Relaxed, Relaxed, left) {
                    Ok(_) => Ok(()),
                    Err(_) => Err(Refused(Arc::new(std::fmt::Error))),
                }
            }
            fn release(&self, bytes: usize) {
                self.0.fetch_add(bytes, Relaxed);
            }
        }
        let parse = |text: &str| {
            let room = Arc::new(Room(AtomicUsize::new(1 << 20)));
            super::parse_query_charged(text, None, room)
        };
        let fits = format!("SELECT ?g (COUNT(?x) AS ?n) {WHERE} GROUP BY ?g HAVING (?n > 1)");
        assert_eq!(shape(&parse(&fits).unwrap()), rewritten(&fits));
        let aliases: String = (1..=64)
            .map(|i| format!(" (CONCAT(?a{0}, ?a{0}) AS ?a{1})", i - 1, i))
            .collect();
        let past =
            format!("SELECT (\"a\" AS ?a0){aliases} {WHERE} GROUP BY ?g HAVING (?a64 = \"\")");
        let refused = parse(&past).unwrap_err();
        assert!(refused.memory_refusal().is_some(), "{refused}");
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
}
