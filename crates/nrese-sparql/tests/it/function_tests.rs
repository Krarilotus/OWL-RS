//! String functions against the values their specifications give (SPARQL 1.1 §17.4.3,
//! XPath and XQuery Functions and Operators 3.1): the reference evaluator shares the
//! native one's functions, so the differential tests can't catch them.

use nrese_engine::{Engine, EngineConfig};
use nrese_sparql::{QueryOptions, QueryResults, UpdateOptions, apply_update, evaluate_query};
use nrese_sparql_syntax::SparqlParser;

/// The value of `expression` (its lexical form, or `None` where it is an error and the
/// variable stays unbound).
fn value(expression: &str) -> Option<String> {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    let text = format!("SELECT ?x WHERE {{ BIND({expression} AS ?x) }}");
    let query = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    let QueryResults::Solutions(solutions) =
        evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap()
    else {
        panic!("solutions")
    };
    let rows: Vec<_> = solutions.map(Result::unwrap).collect();
    assert_eq!(rows.len(), 1, "{text}");
    rows[0].get("x").map(|term| match term {
        nrese_rdf::Term::Literal(literal) => literal.value().to_owned(),
        other => other.to_string(),
    })
}

/// SUBSTR's positions are integers (SPARQL 1.1 §17.4.3.3), zero and negative ones too,
/// clipped as `fn:substring` clips them; a position of another numeric type is an error.
#[test]
fn substr_takes_signed_integer_positions() {
    for (expression, expected) in [
        (r#"SUBSTR("motor car", 6)"#, Some(" car")),
        (r#"SUBSTR("metadata", 4, 3)"#, Some("ada")),
        (r#"SUBSTR("12345", 0, 3)"#, Some("12")),
        (r#"SUBSTR("12345", -3, 5)"#, Some("1")),
        (r#"SUBSTR("12345", 5, -3)"#, Some("")),
        (r#"SUBSTR("12345", 0)"#, Some("12345")),
        (r#"SUBSTR("12345", -9)"#, Some("12345")),
        (r#"SUBSTR("12345", 9)"#, Some("")),
        (r#"SUBSTR("12345", 2, 0)"#, Some("")),
        (
            r#"SUBSTR("12345", -9223372036854775807, 9223372036854775807)"#,
            Some(""),
        ),
        (r#"SUBSTR("12345", 1.5, 2)"#, None),
        (r#"SUBSTR("12345", 1, 2.0e0)"#, None),
    ] {
        assert_eq!(value(expression).as_deref(), expected, "{expression}");
    }
}

/// REPLACE's replacement is XPath's: `$N` a group (the longest valid number, an absent
/// group the empty string), `\$` and `\\` escapes, any other `$` or `\` an error
/// (FORX0004); a pattern matching the empty string is an error (FORX0003); with `q` the
/// replacement is literal too.
#[test]
fn replace_uses_xpath_replacement_syntax() {
    for (expression, expected) in [
        (r#"REPLACE("abracadabra", "bra", "*")"#, Some("a*cada*")),
        (
            r#"REPLACE("abracadabra", "a(.)", "a$1$1")"#,
            Some("abbraccaddabbra"),
        ),
        (
            r#"REPLACE("darted", "^(.*?)d(.*)$", "$1c$2")"#,
            Some("carted"),
        ),
        (r#"REPLACE("AAAA", "A+", "b")"#, Some("b")),
        (r#"REPLACE("abc", "b", "$1a")"#, Some("aac")),
        (r#"REPLACE("abc", "(b)", "$12")"#, Some("ab2c")),
        (r#"REPLACE("a$b", "\\$", "\\\\")"#, Some("a\\b")),
        (r#"REPLACE("ab", "b", "\\$")"#, Some("a$")),
        (r#"REPLACE("a.b", ".", "$1", "q")"#, Some("a$1b")),
        (r#"REPLACE("x", "(x)", "$0/$01/$12/$99")"#, Some("x/x/x2/9")),
        (r#"REPLACE("x", "(?:x)", "$1a")"#, Some("a")),
        // With q the pattern is literal and x has no effect: a space is a space.
        (r#"REPLACE("a b", " ", "_", "qx")"#, Some("a_b")),
        (r#"REPLACE("a b", " ", "_", "xq")"#, Some("a_b")),
        (r#"REPLACE("A.a", "a", "_", "qi")"#, Some("_._")),
        (r#"REPLACE("a b", " ", "_", "x")"#, None),
        (r#"REPLACE("abracadabra", ".*?", "$1")"#, None),
        (r#"REPLACE("x", "x", "\\q")"#, None),
        (r#"REPLACE("x", "x", "$")"#, None),
    ] {
        assert_eq!(value(expression).as_deref(), expected, "{expression}");
    }
}

/// A group reference's number is found in one pass over its digits: a reference of 300,000
/// leading zeros then 300,000 ones (each shorter prefix parsed again would be 9e10 digit
/// visits) is group 1 and the ones after it.
#[test]
fn a_long_group_reference_is_read_in_one_pass() {
    let digits = format!("{}{}", "0".repeat(300_000), "1".repeat(300_000));
    let expression = format!(r#"REPLACE("x", "(x)", "${digits}")"#);
    let expected = format!("x{}", "1".repeat(299_999));
    assert_eq!(value(&expression), Some(expected));
}

/// How many of the two resources labelled "word" and "two words" `condition` keeps, a FILTER
/// over their label `?l`; or the query's error.
fn labels_kept(condition: &str) -> Result<usize, String> {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let iri =
        |local: &str| nrese_rdf::NamedNode::new_unchecked(format!("http://example.org/{local}"));
    for (subject, label) in [("a", "word"), ("b", "two words")] {
        let label = nrese_rdf::Literal::new_simple_literal(label);
        let graph = nrese_rdf::GraphName::DefaultGraph;
        tx.insert(nrese_rdf::Quad::new(iri(subject), iri("label"), label, graph).as_ref());
    }
    tx.commit().unwrap();
    let text = format!("SELECT ?s {{ ?s <http://example.org/label> ?l FILTER({condition}) }}");
    let query = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    let snapshot = engine.snapshot();
    match evaluate_query(&snapshot, &query, &QueryOptions::default()) {
        Ok(QueryResults::Solutions(solutions)) => {
            let rows: Result<Vec<_>, _> = solutions.collect();
            rows.map(|rows| rows.len()).map_err(|e| e.to_string())
        }
        Ok(_) => panic!("solutions: {text}"),
        Err(error) => Err(error.to_string()),
    }
}

/// Spec: this engine compiles a regular expression up to a limit, and a request that needs a
/// larger one is refused with an error that names the limit: a valid pattern has an answer,
/// which is never made up. In a FILTER over a stored and over a computed text, under a
/// negation, in REPLACE, and in an update.
#[test]
fn a_pattern_past_the_size_limit_refuses_the_request_by_name() {
    let mut wrong = Vec::new();
    for pattern in [r"^\\w{1,30}$", r"^(\\w{100}){100}$"] {
        for condition in [
            format!("REGEX(?l, \"{pattern}\")"),
            format!("REGEX(CONCAT(?l, ?l), \"{pattern}\")"),
            format!("!REGEX(?l, \"{pattern}\")"),
            format!("REPLACE(?l, \"{pattern}\", \"x\") = \"x\""),
        ] {
            let got = labels_kept(&condition);
            if !got.as_ref().is_err_and(|error| error.contains("1 MiB")) {
                wrong.push(format!("{condition}: {got:?}"));
            }
        }
        let text = format!(
            "INSERT {{ <urn:a> <urn:p> ?l }} \
             WHERE {{ VALUES ?l {{ \"word\" }} FILTER REGEX(?l, \"{pattern}\") }}"
        );
        let update = SparqlParser::new().parse_update(&text).unwrap();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let got = apply_update(&mut tx, &update, &UpdateOptions::default());
        if !got.is_err_and(|error| error.to_string().contains("1 MiB")) {
            wrong.push(format!("{text}: applied"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §17.4.3.14 and §17.4.3.15: a pattern within the limit is matched
/// (`fn:matches`) and replaced (`fn:replace`), a counted one too; an invalid one is an
/// expression error, which a FILTER drops its row for, negated or not (§17.2). "word" is one
/// word, "two words" isn't.
#[test]
fn a_pattern_within_the_size_limit_is_matched_and_an_invalid_one_is_an_error() {
    for (condition, kept) in [
        (r#"REGEX(?l, "^\\w{1,20}$")"#, 1),
        (r#"!REGEX(?l, "^\\w{1,20}$")"#, 1),
        (r#"REGEX(?l, "^[A-Za-z0-9_]{1,30}$")"#, 1),
        (r#"REGEX(CONCAT(?l, ""), "^[A-Za-z0-9_]{1,255}$")"#, 1),
        (r#"REPLACE(?l, "^[A-Za-z0-9_]{1,255}$", "x") = "x""#, 1),
        (r#"REGEX(?l, "(")"#, 0),
        (r#"!REGEX(?l, "(")"#, 0),
        (r#"REPLACE(?l, "(", "x") != "y""#, 0),
    ] {
        assert_eq!(labels_kept(condition), Ok(kept), "{condition}");
    }
}
