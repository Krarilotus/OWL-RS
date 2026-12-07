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
