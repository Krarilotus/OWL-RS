//! The parser's own decisions, beyond what the W3C suites check: associativity, signed
//! literals, deterministic generated names, nesting limits, where aggregates may stand,
//! and a writer that keeps the meaning of what it writes.

use nrese_rdf::vocab::xsd;
use nrese_rdf::{Literal, NamedNode, Variable};
use nrese_sparql_syntax::algebra::{AggregateExpression, Expression, GraphPattern};
use nrese_sparql_syntax::term::{REFUSED_TERM_BYTES, TermPattern, TriplePattern};
use nrese_sparql_syntax::{Query, SparqlParser};

fn parse(text: &str) -> Query {
    SparqlParser::new()
        .parse_query(text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// The expression of `SELECT (e AS ?r) {}`.
fn expression(e: &str) -> Expression {
    let query = parse(&format!("SELECT ({e} AS ?r) {{}}"));
    let GraphPattern::Project { inner, .. } = query.pattern() else {
        panic!("no projection")
    };
    let GraphPattern::Extend { bindings, .. } = inner.as_ref() else {
        panic!("no extension")
    };
    bindings[0].1.clone()
}

fn int(value: &str) -> Expression {
    Literal::new_typed_literal(value, xsd::INTEGER).into()
}

// SPARQL 1.1 section 19.8: longest token, signed numerics and PathMod.
macro_rules! signed_object_row {
    ($name:ident, $value:literal, $datatype:literal) => {
        #[test]
        fn $name() {
            let triple = format!("?s <http://e/p> {}", $value);
            let query = parse(&format!("SELECT * {{ {triple} }}"));
            let expected = parse(&format!(
                "SELECT * {{ ?s <http://e/p> \"{}\"^^<http://www.w3.org/2001/XMLSchema#{}> }}",
                $value, $datatype
            ));
            assert_eq!(query, expected, "signed object must remain a triple");
            assert_eq!(round_trip(&query), query);
            let construct = parse(&format!("CONSTRUCT WHERE {{ {triple} }}"));
            assert_eq!(round_trip(&construct), construct);
        }
    };
}

signed_object_row!(path_token_positive_integer, "+3", "integer");
signed_object_row!(path_token_negative_integer_guard, "-3", "integer");
signed_object_row!(path_token_positive_decimal, "+3.5", "decimal");
signed_object_row!(path_token_positive_double, "+3e2", "double");
signed_object_row!(path_token_leading_dot_decimal, "+.5", "decimal");
signed_object_row!(path_token_leading_dot_double, "+.5e2", "double");

#[test]
fn path_token_construct_round_trip() {
    // Reduced from crash-15491783f49d4d5c91b5e3e24519bd3c3d99c3fa (P4-F14).
    let query = parse("CONSTRUCT WHERE { <http://e/a> <http://e/p> +3e0 }");
    assert_eq!(round_trip(&query), query);
}

#[test]
fn path_token_variable_object_guard() {
    for name in ["o", "1", "\u{e9}"] {
        let query = parse(&format!("SELECT * {{ ?s <http://e/p>?{name} }}"));
        let GraphPattern::Project { inner, .. } = query.pattern() else {
            panic!("no projection")
        };
        assert_eq!(
            inner.as_ref(),
            &GraphPattern::Bgp {
                patterns: vec![TriplePattern::new(
                    Variable::new_unchecked("s"),
                    NamedNode::new_unchecked("http://e/p"),
                    TermPattern::from(Variable::new_unchecked(name)),
                )],
            }
        );
    }
}

macro_rules! path_modifier_guard {
    ($name:ident, $modifier:literal, $variant:ident, $object:literal) => {
        #[test]
        fn $name() {
            use nrese_sparql_syntax::algebra::PropertyPathExpression;
            for gap in ["", " ", " # comment\n"] {
                let query = parse(&format!(
                    "SELECT * {{ ?s <http://e/p>{gap}{}{gap}{} }}",
                    $modifier, $object
                ));
                let GraphPattern::Project { inner, .. } = query.pattern() else {
                    panic!("no projection")
                };
                let GraphPattern::Path { path, .. } = inner.as_ref() else {
                    panic!("expected a path: {inner:?}")
                };
                assert_eq!(
                    path,
                    &PropertyPathExpression::$variant(Box::new(
                        NamedNode::new_unchecked("http://e/p").into()
                    ))
                );
                assert_eq!(round_trip(&query), query);
            }
        }
    };
}

path_modifier_guard!(path_token_plus_variable_guard, "+", OneOrMore, "?o");
path_modifier_guard!(path_token_star_variable_guard, "*", ZeroOrMore, "?o");
path_modifier_guard!(path_token_question_variable_guard, "?", ZeroOrOne, "?o");
path_modifier_guard!(path_token_plus_iri_guard, "+", OneOrMore, "<http://e/o>");
path_modifier_guard!(path_token_star_iri_guard, "*", ZeroOrMore, "<http://e/o>");
path_modifier_guard!(
    path_token_question_iri_guard,
    "?",
    ZeroOrOne,
    "<http://e/o>"
);

fn sub(a: Expression, b: Expression) -> Expression {
    Expression::Subtract(Box::new(a), Box::new(b))
}

#[test]
fn operators_associate_to_the_left() {
    assert_eq!(
        expression("10 - 5 - 2"),
        sub(sub(int("10"), int("5")), int("2"))
    );
    assert_eq!(
        expression("8 / 4 / 2"),
        Expression::Divide(
            Box::new(Expression::Divide(Box::new(int("8")), Box::new(int("4")))),
            Box::new(int("2"))
        )
    );
}

#[test]
fn a_sign_before_digits_makes_a_literal() {
    assert_eq!(expression("-1"), int("-1"));
    assert_eq!(expression("+1"), int("+1"));
    assert_eq!(
        expression("- 1"),
        Expression::UnaryMinus(Box::new(int("1")))
    );
    let x: Expression = Variable::new_unchecked("x").into();
    // After an operand the sign is the operator, as the grammar's rule 116 has it.
    let query = parse("SELECT (?x -1 AS ?r) { BIND(1 AS ?x) }");
    let GraphPattern::Project { inner, .. } = query.pattern() else {
        panic!()
    };
    let GraphPattern::Extend { bindings, .. } = inner.as_ref() else {
        panic!()
    };
    // The select expression continues the group's `Extend`: the last binding.
    assert_eq!(bindings.last().unwrap().1, sub(x, int("1")));
}

#[test]
fn the_same_text_gives_the_same_algebra() {
    let text = "SELECT ?s (COUNT(*) AS ?n) { ?s <http://e/p> [ <http://e/q> (1 2) ] } GROUP BY ?s";
    // Its generated names are numbered from the start of each parse.
    assert_eq!(parse(text), parse(text));
}

#[test]
fn generated_names_keep_clear_of_the_query_s_own() {
    let query = parse("SELECT ?__agg0 (COUNT(*) AS ?n) { ?__agg0 ?p [] } GROUP BY ?__agg0");
    let debug = format!("{query:?}");
    assert!(debug.contains("\"___agg"), "{debug}");
}

/// The `HAVING` condition of a grouped query, and its group's aggregates.
fn having(pattern: &GraphPattern) -> (&Expression, &[(Variable, AggregateExpression)]) {
    fn aggregates(pattern: &GraphPattern) -> &[(Variable, AggregateExpression)] {
        match pattern {
            GraphPattern::Group { aggregates, .. } => aggregates,
            GraphPattern::Extend { inner, .. } => aggregates(inner),
            other => panic!("no group: {other:?}"),
        }
    }
    match pattern {
        GraphPattern::Project { inner, .. } | GraphPattern::Extend { inner, .. } => having(inner),
        GraphPattern::Filter { expr, inner } => (expr, aggregates(inner)),
        other => panic!("no HAVING: {other:?}"),
    }
}

/// The variables `condition`'s comparisons `?v > …` read, in the text's order.
fn compared(condition: &Expression, found: &mut Vec<Variable>) {
    match condition {
        Expression::And(left, right) => {
            compared(left, found);
            compared(right, found);
        }
        Expression::Greater(left, _) => match left.as_ref() {
            Expression::Variable(v) => found.push(v.clone()),
            other => panic!("not an aggregate's variable: {other:?}"),
        },
        other => panic!("not a comparison: {other:?}"),
    }
}

/// An aggregate equal to an earlier one of its query shares that one's variable, however
/// many distinct ones the query has before it: `n` distinct aggregates, then each of them
/// again, the first last, give `n` aggregates with `n` distinct variables, and each occurrence
/// reads the variable of the aggregate of its own argument. The counts cross where the parser stops comparing an
/// aggregate with each of the query's and finds it by its hash (past eight).
#[test]
fn an_aggregate_again_shares_its_variable_however_many_come_before() {
    for n in 1..=20 {
        let order: Vec<usize> = (0..n).chain((0..n).rev()).collect();
        let condition: Vec<String> = order.iter().map(|i| format!("COUNT(?f{i}) > 0")).collect();
        let text = format!(
            "SELECT ?u WHERE {{ ?u <urn:p> ?f }} GROUP BY ?u HAVING ({})",
            condition.join(" && ")
        );
        let query = parse(&text);
        let (condition, aggregates) = having(query.pattern());
        assert_eq!(aggregates.len(), n, "{n} distinct aggregates, each again");
        let variables: std::collections::HashSet<&Variable> =
            aggregates.iter().map(|(variable, _)| variable).collect();
        assert_eq!(variables.len(), n, "{n} distinct aggregates' variables");
        let by_argument: std::collections::HashMap<&str, &Variable> = aggregates
            .iter()
            .map(|(variable, aggregate)| match aggregate {
                AggregateExpression::FunctionCall {
                    expr: Expression::Variable(argument),
                    ..
                } => (argument.as_str(), variable),
                other => panic!("not COUNT(?f): {other:?}"),
            })
            .collect();
        let mut read = Vec::new();
        compared(condition, &mut read);
        let expected: Vec<Variable> = order
            .iter()
            .map(|i| {
                let argument = format!("f{i}");
                by_argument
                    .get(argument.as_str())
                    .map(|v| (*v).clone())
                    .unwrap_or_else(|| panic!("{n}: no aggregate of ?{argument}"))
            })
            .collect();
        assert_eq!(read, expected, "{n} distinct aggregates, each again");
    }
}

/// Spec: a parse charged to a budget gives the algebra and the generated names of one
/// without (the query's own `__` names in an alias or a blank node label make them longer,
/// one in a comment doesn't), and a text read again for its names keeps the charge of its
/// last reading alone: about what a text of the same length without such names takes.
#[test]
fn a_charged_parse_names_and_reads_as_an_uncharged_one() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use nrese_rdf::charge::{Charge, Refused};

    #[derive(Debug, Default)]
    struct Taken(AtomicUsize);
    impl Charge for Taken {
        fn take(&self, bytes: usize) -> Result<(), Refused> {
            self.0.fetch_add(bytes, Relaxed);
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.0.fetch_sub(bytes, Relaxed);
        }
    }
    let charged = |text: &str| {
        let taken = Arc::new(Taken::default());
        let query = SparqlParser::charged(Arc::clone(&taken) as _).parse_query(text);
        (format!("{:?}", query.unwrap()), taken.0.load(Relaxed))
    };
    for (query, generated) in [
        ("SELECT (COUNT(*) AS ?n) { ?s e:p ?o }", "\"__agg0"),
        ("SELECT (COUNT(*) AS ?__agg0) { ?s e:p ?o }", "\"___agg0"),
        ("SELECT * { ?s e:p [ e:q ?o ] . _:__b0 e:r ?o }", "\"___b0"),
        ("# ?__x\nSELECT (COUNT(*) AS ?n) { ?s e:p ?o }", "\"__agg0"),
    ] {
        let text = format!("PREFIX e: <http://e/> {query}");
        let (debug, taken) = charged(&text);
        assert_eq!(debug, format!("{:?}", parse(&text)), "{text}");
        assert!(debug.contains(generated), "{text}: {debug}");
        // Read once: the earlier reading's charge kept would double it.
        let plain = charged(&text.replace("?__", "?xx").replace("_:__", "_:xx")).1;
        let why = format!("{text}: {taken} taken, {plain} without");
        assert!(plain > 0 && taken < plain * 3 / 2, "{why}");
    }
    // A refusal is the parse's answer at once, though the text's names collide.
    #[derive(Debug, Default)]
    struct Refuses(AtomicUsize);
    impl Charge for Refuses {
        fn take(&self, _: usize) -> Result<(), Refused> {
            self.0.fetch_add(1, Relaxed);
            Err(Refused(Arc::new(std::fmt::Error)))
        }
        fn release(&self, _: usize) {}
    }
    let refuses = Arc::new(Refuses::default());
    let parser = SparqlParser::charged(Arc::clone(&refuses) as _).with_prefix("e", "http://e/");
    let text = "SELECT ?__x (COUNT(*) AS ?n) { ?s e:p ?__x } GROUP BY ?__x";
    let refused = parser.unwrap().parse_query(text).unwrap_err();
    assert!(refused.memory_refusal().is_some(), "{refused}");
    assert_eq!(refuses.0.load(Relaxed), 1, "read once");
}

#[test]
fn nesting_is_bounded_and_deep_input_is_an_error() {
    // At the default limit a release build needs about 330 KiB of stack, so a 1 MiB stack
    // (Windows' main thread) is enough; a debug build needs about 2.2 MiB.
    let stack = if cfg!(debug_assertions) {
        4 << 20
    } else {
        1 << 20
    };
    let parse = move |text: String| {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn(move || SparqlParser::new().parse_query(&text).map(|_| ()))
            .unwrap()
            .join()
            .unwrap()
    };
    let deep = format!(
        "SELECT * {{ {}?s ?p ?o{} }}",
        "{ ".repeat(1000),
        " }".repeat(1000)
    );
    let error = parse(deep).unwrap_err();
    assert!(error.message().contains("nested deeper"), "{error}");
    let brackets = format!(
        "SELECT ({}1{} AS ?x) {{}}",
        "(".repeat(10_000),
        ")".repeat(10_000)
    );
    assert!(parse(brackets).is_err());
    let depth = nrese_sparql_syntax::DEFAULT_MAX_NESTING - 1;
    parse(format!(
        "SELECT ({}1{} AS ?x) {{}}",
        "(".repeat(depth),
        ")".repeat(depth)
    ))
    .unwrap();
    parse(format!(
        "SELECT * {{ {}?s ?p ?o{} }}",
        "{ ".repeat(depth - 1),
        " }".repeat(depth - 1)
    ))
    .unwrap();
}

/// SPARQL 1.2 grammar: `AnnotationPath ::= ( Reifier | AnnotationBlockPath )*` and
/// `AnnotationBlockPath ::= '{|' PropertyListPathNotEmpty '|}'`, so an object inside a
/// block may carry a block of its own. Nested blocks count toward the nesting limit like
/// groups and brackets ([`SparqlParser::with_max_nesting`], ADR-0012), so deep input is an
/// error instead of unbounded recursion. Blocks side by side are siblings and add no depth.
#[test]
fn nested_annotation_blocks_count_toward_the_nesting_limit() {
    let parser = SparqlParser::new().with_max_nesting(8);
    let nested = |n: usize| {
        format!(
            "SELECT * {{ ?s <urn:p> ?o {}{} }}",
            "{| <urn:q> ?x ".repeat(n),
            "|} ".repeat(n)
        )
    };
    let update = format!(
        "INSERT {{ <urn:s> <urn:p> <urn:o> {}{} }} WHERE {{}}",
        "{| <urn:q> <urn:x> ".repeat(20),
        "|} ".repeat(20)
    );
    let siblings = format!(
        "SELECT * {{ ?s <urn:p> ?o {} }}",
        "{| <urn:q> ?x |} ".repeat(1000)
    );
    let deep = |result: Result<(), String>| result.is_err_and(|e| e.contains("nested deeper"));
    let query = |text: &str| {
        parser
            .parse_query(text)
            .map(|_| ())
            .map_err(|e| e.message().to_string())
    };
    let cases = [
        ("20 nested blocks in a query", deep(query(&nested(20)))),
        (
            "20 nested blocks in an update template",
            deep(
                parser
                    .parse_update(&update)
                    .map(|_| ())
                    .map_err(|e| e.message().to_string()),
            ),
        ),
        // Guards (they parse on the base too): within the limit, and siblings add no depth.
        ("4 nested blocks parse", query(&nested(4)).is_ok()),
        ("1,000 sibling blocks parse", query(&siblings).is_ok()),
    ];
    // Every case is checked, so a failure lists each wrong one.
    let wrong: Vec<&str> = cases
        .iter()
        .filter(|(_, holds)| !holds)
        .map(|(what, _)| *what)
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn aggregates_only_where_the_grammar_allows_them() {
    for text in [
        "SELECT * { ?s ?p ?o FILTER(COUNT(?s) > 1) }",
        "SELECT ?s { ?s ?p ?o BIND(SUM(?o) AS ?x) } GROUP BY ?s",
        "SELECT (COUNT(SUM(?o)) AS ?n) { ?s ?p ?o }",
        "SELECT ?s { ?s ?p ?o } GROUP BY (COUNT(?o))",
    ] {
        assert!(SparqlParser::new().parse_query(text).is_err(), "{text}");
    }
    for text in [
        "SELECT ?s { ?s ?p ?o } GROUP BY ?s HAVING (COUNT(?o) > 1) ORDER BY DESC(SUM(?o))",
        "CONSTRUCT { ?s ?p ?s } { ?s ?p ?o } GROUP BY ?s ?p HAVING (COUNT(*) > 1)",
    ] {
        parse(text);
    }
}

#[test]
fn sparql_1_2_and_extensions_can_be_switched_off() {
    let strict = SparqlParser::new()
        .with_sparql_12(false)
        .with_lateral(false);
    for text in [
        "SELECT * { <<( ?s ?p ?o )>> ?q ?r }",
        "SELECT * { ?s ?p ?o ~ ?r }",
        "SELECT (\"x\"@en--ltr AS ?l) {}",
        "VERSION \"1.2\" SELECT * {}",
        "SELECT * { ?s ?p ?o LATERAL { ?o ?q ?r } }",
        "SELECT (!!true AS ?t) {}",
    ] {
        assert!(strict.parse_query(text).is_err(), "{text}");
        parse(text);
    }
}

#[test]
fn errors_say_where() {
    let error = SparqlParser::new()
        .parse_query("SELECT *\nWHERE { ?s ?p }")
        .unwrap_err();
    let at = error.location().unwrap();
    assert_eq!((at.line, at.column), (1, 14), "{error}");
    let error = SparqlParser::new()
        .parse_query("SELECT * { ?s ex:p ?o }")
        .unwrap_err();
    assert!(error.message().contains("'ex:'"), "{error}");
}

/// A blank node label can't stand in two basic graph patterns of a query (SPARQL 1.1 Query
/// §19.6); the error names it by an excerpt of at most `REFUSED_TERM_BYTES`, cut and marked
/// with `…`, however long the label is.
#[test]
fn a_label_used_in_two_groups_is_named_by_a_bounded_excerpt() {
    let label = "b".repeat(4096);
    let text = format!("SELECT * {{ _:{label} ?p ?o {{ _:{label} ?q ?r }} }}");
    let error = SparqlParser::new().parse_query(&text).unwrap_err();
    let message = error.message();
    let (before, after) = ("the blank node ", " is already used in another group");
    assert!(
        message.len() <= before.len() + REFUSED_TERM_BYTES + '…'.len_utf8() + after.len(),
        "the message has {} bytes",
        message.len()
    );
    assert!(
        message.starts_with(&format!("{before}_:bbbb")) && message.ends_with(&format!("…{after}")),
        "{message}"
    );
}

/// Written and parsed again, `query` keeps its algebra.
fn round_trip(query: &Query) -> Query {
    let text = query.to_string();
    SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// Spec: SPARQL 1.1 §19.8: `UnaryExpression ::= '!' PrimaryExpression | '+' PrimaryExpression |
/// '-' PrimaryExpression | PrimaryExpression`, so a sign after a sign needs brackets. A query of
/// SPARQL 1.1 is written as one, with the same algebra.
#[test]
fn a_sign_after_a_sign_is_written_as_sparql_1_1_has_it() {
    let sparql_11 = SparqlParser::new().with_sparql_12(false);
    for condition in [
        "!(!true)",
        "!(!BOUND(?o))",
        "!(!(!?o))",
        "!(!(?o = 1))",
        "!(!(?o != 1))",
        "!(!(?o IN (1, 2)))",
        "!(?o NOT IN (1, 2))",
        "!(!EXISTS { ?o ?q ?r })",
        "!NOT EXISTS { ?o ?q ?r }",
        "!(-(-?o))",
        "!(+(!?o))",
        "-(!(!?o)) < -1",
        "(!(!?o)) = (!?s)",
    ] {
        for text in [
            format!("SELECT * {{ ?s ?p ?o FILTER({condition}) }}"),
            format!("SELECT (({condition}) AS ?x) {{ ?s ?p ?o }}"),
        ] {
            let query = sparql_11.parse_query(&text).unwrap();
            let written = query.to_string();
            let again = sparql_11.parse_query(&written);
            assert_eq!(again.as_ref(), Ok(&query), "{text}\nwritten: {written}");
        }
    }
}

/// Spec: written and parsed again, a query keeps its basic graph patterns apart, whatever
/// element ends the text before one (a path, a filter, an optional part, a group).
#[test]
fn the_writer_keeps_basic_graph_patterns_apart() {
    for text in [
        "SELECT * WHERE { { ?x <urn:p> ?w . ?u <urn:q>+ ?v } { ?a <urn:p> ?w } }",
        "SELECT * WHERE { { ?u <urn:q>+ ?v } { ?a <urn:p> ?w } }",
        "SELECT * WHERE { { ?x <urn:p> ?w } { ?a <urn:p> ?w } }",
        "SELECT * WHERE { ?x <urn:p> ?w . ?u <urn:q>* ?v FILTER(true) ?a <urn:p> ?w }",
        "SELECT * WHERE { { ?x <urn:p> ?w FILTER(true) } { ?a <urn:p> ?w } }",
        "SELECT * WHERE { ?u <urn:q>+ ?v OPTIONAL { ?a <urn:p> ?w } ?b <urn:p> ?c }",
        "SELECT * WHERE { { ?u <urn:q>+ ?v } UNION { ?a <urn:p> ?w } ?b <urn:p> ?c }",
    ] {
        let query = SparqlParser::new().parse_query(text).unwrap();
        assert_eq!(round_trip(&query), query, "{text}\nwritten: {query}");
    }
}

fn bgp(s: &str) -> GraphPattern {
    GraphPattern::Bgp {
        patterns: vec![TriplePattern::new(
            Variable::new_unchecked(s),
            NamedNode::new_unchecked("http://e/p"),
            TermPattern::from(Variable::new_unchecked("o")),
        )],
    }
}

#[test]
fn the_writer_keeps_a_filter_where_it_was() {
    // `Join(Filter(A), B)`: written as `A FILTER(f) B` it would come back as
    // `Filter(Join(A, B))`, and a federated query would mean something else.
    let filter = GraphPattern::Filter {
        expr: Expression::Bound(Variable::new_unchecked("b")),
        inner: Box::new(bgp("a")),
    };
    let pattern = GraphPattern::Join {
        inputs: vec![
            filter.clone(),
            GraphPattern::Union {
                inputs: vec![bgp("b"), bgp("c")],
            },
        ],
    };
    let query = Query::Select {
        dataset: None,
        pattern: GraphPattern::Project {
            inner: Box::new(pattern),
            variables: vec![Variable::new_unchecked("o")],
        },
        base_iri: None,
    };
    assert_eq!(round_trip(&query), query);

    // An optional part that is itself a filter, without a condition of its own: SPARQL
    // has no exact text for it, so it goes into a subquery and stays a filter.
    let optional = GraphPattern::LeftJoin {
        left: Box::new(bgp("a")),
        right: Box::new(filter),
        expression: None,
    };
    let query = Query::Select {
        dataset: None,
        pattern: GraphPattern::Project {
            inner: Box::new(optional),
            variables: vec![Variable::new_unchecked("o")],
        },
        base_iri: None,
    };
    let again = round_trip(&query);
    let GraphPattern::Project { inner, .. } = again.pattern() else {
        panic!()
    };
    let GraphPattern::LeftJoin {
        right, expression, ..
    } = inner.as_ref()
    else {
        panic!("{again:?}")
    };
    assert!(expression.is_none());
    assert!(
        matches!(right.as_ref(), GraphPattern::Project { inner, .. } if matches!(inner.as_ref(), GraphPattern::Filter { .. }))
    );
}

#[test]
fn a_bare_pattern_is_written_as_select_star() {
    // What federation sends: a SERVICE's inner pattern as a query of its own.
    let query = Query::Select {
        dataset: None,
        pattern: bgp("s"),
        base_iri: None,
    };
    let text = query.to_string();
    assert_eq!(text, "SELECT * WHERE { ?s <http://e/p> ?o . }");
}

/// A base IRI is used in absolute form, without dot segments (RFC 3986 §5.2.1), so that a
/// printed query reads back the same. Found by fuzzing (`nrese-fuzz`): with
/// `BASE <http:./example.org/>`, `<#>` kept the base's `./` and printed as an IRI that read
/// back without it.
#[test]
fn a_base_with_dot_segments_is_used_in_absolute_form() {
    let text = "BASE <http:./example.org/>\nPREFIX : <#>\nSELECT * WHERE { :x :p <a/../b> }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    let printed = query.to_string();
    assert!(printed.contains("<http:example.org/#x>"), "{printed}");
    let again = SparqlParser::new().parse_query(&printed).unwrap();
    assert_eq!(again.to_string(), printed);
    let given = SparqlParser::new()
        .with_base_iri("http://a/b/./c/../d")
        .unwrap()
        .parse_query("SELECT * WHERE { <#x> ?p ?o }")
        .unwrap();
    assert!(given.to_string().contains("<http://a/b/d#x>"), "{given}");
}

/// A `GROUP BY (expression AS ?v)` binds `?v` as a BIND does, so `?v` must not be bound
/// already (found by fuzzing, `nrese-fuzz`: two conditions binding `?i` printed as two BINDs
/// that read back as an error).
#[test]
fn group_by_binds_a_variable_once() {
    let parser = SparqlParser::new();
    for text in [
        "SELECT ?i { ?s ?p ?o } GROUP BY (STR(?o) AS ?i) (STR(?s) AS ?i)",
        "SELECT ?o { ?s ?p ?o } GROUP BY (STR(?s) AS ?o)",
    ] {
        let error = parser.parse_query(text).unwrap_err();
        assert!(error.message().contains("bound already"), "{text}: {error}");
    }
    let query = parser
        .parse_query("SELECT ?i { ?s ?p ?o } GROUP BY (STR(?o) AS ?i) ?s")
        .unwrap();
    let printed = query.to_string();
    assert_eq!(parser.parse_query(&printed).unwrap().to_string(), printed);
}

/// SPARQL 1.1 §18.2.1: a BIND's variable must not be in scope in the group before it, and
/// SPARQL 1.2's LATERAL may not assign a variable its left side binds. In scope are the
/// variables of triples, OPTIONAL, VALUES, subqueries' projections, GRAPH, UNION, SERVICE,
/// LATERAL and earlier BINDs, wherever they stand before the check, before or after an
/// earlier check, however many checks the group made before; MINUS and FILTER bind none.
#[test]
fn bind_and_lateral_refuse_a_variable_the_group_binds() {
    const BIND: Option<&str> = Some("BIND assigns");
    const LATERAL: Option<&str> = Some("LATERAL assigns");
    let parser = SparqlParser::new().with_prefix("e", "http://e/").unwrap();
    for (group, refused) in [
        // The first check.
        ("?s e:p ?b BIND(1 AS ?b)", BIND),
        ("?s e:p ?b BIND(1 AS ?c)", None),
        ("?s e:p ?b LATERAL { SELECT (1 AS ?b) {} }", LATERAL),
        ("?s e:p ?b LATERAL { SELECT (1 AS ?c) {} }", None),
        ("?s e:p ?a OPTIONAL { ?a e:q ?b } BIND(1 AS ?b)", BIND),
        // After an earlier check.
        ("BIND(1 AS ?a) BIND(2 AS ?a)", BIND),
        ("BIND(1 AS ?a) ?s e:p ?b BIND(2 AS ?b)", BIND),
        ("BIND(1 AS ?a) ?s e:p ?b BIND(2 AS ?c)", None),
        ("BIND(1 AS ?a) OPTIONAL { ?s e:p ?b } BIND(2 AS ?b)", BIND),
        ("BIND(1 AS ?a) VALUES ?b { 1 } BIND(2 AS ?b)", BIND),
        (
            "BIND(1 AS ?a) { SELECT ?b { ?s e:p ?b } } BIND(2 AS ?b)",
            BIND,
        ),
        (
            "BIND(1 AS ?a) { SELECT ?c { ?s e:p ?b } } BIND(2 AS ?b)",
            None,
        ),
        ("BIND(1 AS ?a) GRAPH ?g { ?s e:p ?b } BIND(2 AS ?g)", BIND),
        (
            "BIND(1 AS ?a) { ?s e:p ?u } UNION { ?s e:q ?v } BIND(2 AS ?v)",
            BIND,
        ),
        (
            "BIND(1 AS ?a) SERVICE <urn:s> { ?s e:p ?b } BIND(2 AS ?b)",
            BIND,
        ),
        ("BIND(1 AS ?a) MINUS { ?s e:p ?b } BIND(2 AS ?b)", None),
        ("BIND(1 AS ?a) FILTER(?a = 1) ?s e:p ?b BIND(2 AS ?b)", BIND),
        (
            "BIND(1 AS ?a) ?s e:p ?b LATERAL { SELECT (1 AS ?b) {} }",
            LATERAL,
        ),
        (
            "BIND(1 AS ?a) LATERAL { SELECT (1 AS ?b) {} } BIND(2 AS ?b)",
            BIND,
        ),
        (
            "?s e:p ?b LATERAL { SELECT (1 AS ?c) {} } ?t e:q ?d BIND(1 AS ?d)",
            BIND,
        ),
        (
            "?s e:p ?b LATERAL { SELECT (1 AS ?c) {} } LATERAL { SELECT (1 AS ?c) {} }",
            LATERAL,
        ),
    ] {
        // As the group's first checks, and after three and four checks of other variables.
        for before in [
            "",
            "BIND(0 AS ?x1) BIND(0 AS ?x2) BIND(0 AS ?x3)",
            "BIND(0 AS ?x1) BIND(0 AS ?x2) BIND(0 AS ?x3) BIND(0 AS ?x4)",
        ] {
            let text = format!("SELECT * {{ {before} {group} }}");
            match (parser.parse_query(&text), refused) {
                (Ok(_), None) => {}
                (Err(error), Some(why)) => {
                    assert!(error.message().contains(why), "{text}: {error}")
                }
                (outcome, _) => panic!("{text}: {outcome:?}, expected {refused:?}"),
            }
        }
    }
}

/// A blank node label may span a FILTER inside one group (W3C `syn-blabel-cross-filter`),
/// also when the triples after it hold a path: the printed query reads back (found by
/// fuzzing, `nrese-fuzz`).
#[test]
fn a_blank_node_spans_a_filter_before_a_path() {
    let parser = SparqlParser::new();
    let text = "SELECT ?c { ?c <http://e/sub> _:b FILTER(?c != <http://e/n>) _:b <http://e/on> <http://e/h> ; !<http://e/svf> <http://e/t> }";
    let printed = parser.parse_query(text).unwrap().to_string();
    let again = parser.parse_query(&printed).unwrap().to_string();
    assert_eq!(again, printed);
}

/// Spec: SPARQL 1.1 §18.2.2.5: adjacent triples are one basic graph pattern, and a path ends it. The
/// standard doesn't say where the triples of a `[ … ]` stand among the others (§4.1.4). Here what the
/// brackets hold up to their last path stands before their statement's own triples, in the order it
/// is written; the rest directly before its triple, the subject's before the object's.
#[test]
fn a_path_in_brackets_parts_no_property_list() {
    /// Its basic graph patterns, each by its predicates, and its paths.
    fn parts(pattern: &GraphPattern) -> String {
        match pattern {
            GraphPattern::Project { inner, .. } => parts(inner),
            GraphPattern::Join { inputs } => {
                inputs.iter().map(parts).collect::<Vec<_>>().join(", ")
            }
            GraphPattern::Bgp { patterns } => {
                let names = patterns.iter().map(|t| t.predicate.to_string());
                names.collect::<Vec<_>>().join(" ")
            }
            GraphPattern::Path { path, .. } => path.to_string(),
            other => panic!("{other:?}"),
        }
    }
    let wrong: Vec<String> = [
        ("?s :a 1 ; :b [ :p+ :x ] ; :c 2", "(:p)+, :a :b :c"),
        (
            "?s :a [ :p+ [ :q+ :x ] ] ; :b [ :r+ :y ] , [ :t+ :z ]",
            "(:q)+, (:p)+, (:r)+, (:t)+, :a :b :b",
        ),
        ("?s :a [ :p+ :x ; :d 1 ] ; :c 2", "(:p)+, :d :a :c"),
        (
            "[ :p+ :x ; :d 1 ] :a/:b ?y ; :c [ :q+ :z ]",
            "(:p)+, (:q)+, :d :a :b :c",
        ),
        ("[ :p+ :x ; :d 1 ] ^(:a/:b) ?y", "(:p)+, :a :d :b"),
        ("?s :a 1 ; :p+ :x ; :b [ :q+ :y ]", "(:q)+, :a, (:p)+, :b"),
        ("?s :a 1 . ?s :c 2 ; :b [ :p+ :x ]", ":a, (:p)+, :c :b"),
        ("[ :d 1 ] ^:a [ :e 2 ]", ":d :e :a"),
    ]
    .into_iter()
    .filter_map(|(text, want)| {
        let query = parse(&format!("PREFIX : <urn:> SELECT * {{ {text} }}"));
        let got = parts(query.pattern())
            .replace("<urn:", ":")
            .replace('>', "");
        (got != want).then(|| format!("{text}: {got}"))
    })
    .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A path variable (SHACL's `$PATH`) reads as its path in the predicate position, as the
/// path written there would (a sequence through fresh blank nodes), and nowhere else: a
/// literal, a comment and a longer name keep their text.
#[test]
fn a_path_variable_reads_as_its_path_only_as_a_predicate() {
    use nrese_sparql_syntax::algebra::PropertyPathExpression;
    let (p, q) = (
        NamedNode::new_unchecked("http://e/p"),
        NamedNode::new_unchecked("http://e/q"),
    );
    let path = PropertyPathExpression::sequence(vec![
        p.into(),
        PropertyPathExpression::Reverse(Box::new(q.into())),
    ]);
    let parser = SparqlParser::new().with_path_variable(Variable::new_unchecked("PATH"), path);
    let substituted = parser
        .parse_query("SELECT * { ?s $PATH ?o . ?o ?PATHX \"$PATH\" } # $PATH")
        .unwrap();
    let written = parse("SELECT * { ?s <http://e/p>/^<http://e/q> ?o . ?o ?PATHX \"$PATH\" }");
    assert_eq!(substituted, written);
}

/// Spec: SPARQL 1.1 §5.1 and §5.1.1: a FILTER doesn't end a basic graph pattern, so a blank
/// node label may stand on both sides of one that holds a group too (`EXISTS`). The group
/// inside is another pattern: the label may not stand there as well.
#[test]
fn a_blank_node_label_spans_a_filter_with_a_group_inside() {
    let spanning = |filter: &str| format!("SELECT * {{ _:b <urn:p> ?x {filter} _:b <urn:q> ?y }}");
    let refused: Vec<String> = [
        "FILTER(?x > 1)",
        "FILTER EXISTS { ?x <urn:r> ?z }",
        "FILTER NOT EXISTS { ?x <urn:r> ?z }",
        "FILTER(?x > 1 && EXISTS { ?x <urn:r> ?z })",
    ]
    .into_iter()
    .filter_map(|filter| {
        let error = SparqlParser::new().parse_query(&spanning(filter)).err()?;
        Some(format!("{filter}: {error}"))
    })
    .collect();
    assert!(refused.is_empty(), "{refused:#?}");
    let inside = "SELECT * { _:b <urn:p> ?x FILTER EXISTS { _:b <urn:q> ?y } }";
    assert!(SparqlParser::new().parse_query(inside).is_err(), "{inside}");
}

/// Spec: ADR-0012: the limit counts what nests, and groups side by side are one join, no
/// level of their own: two of them parse where one group of their triples does. At the default
/// limit, 126 `OPTIONAL`s after them (a level each) fit with the projection and the triples;
/// one more doesn't.
#[test]
fn groups_side_by_side_add_no_nesting_level() {
    let parses = |limit: usize, text: String| {
        std::thread::Builder::new()
            .stack_size(4 << 20)
            .spawn(move || {
                SparqlParser::new()
                    .with_max_nesting(limit)
                    .parse_query(&text)
                    .map(|_| ())
                    .map_err(|e| e.message().to_owned())
            })
            .unwrap()
            .join()
            .unwrap()
    };
    let limit = nrese_sparql_syntax::DEFAULT_MAX_NESTING;
    let groups = "{ ?s ?p ?o } { ?s ?q ?x }";
    let optionals = |first: &str, n: usize| {
        let optional = "OPTIONAL { ?s <urn:p> ?y } ".repeat(n);
        format!("SELECT * {{ {first} {optional} }}")
    };
    let refused: Vec<String> = [
        (
            "one group of two triples",
            limit,
            optionals("{ ?s ?p ?o . ?s ?q ?x }", limit - 2),
        ),
        (
            "two groups at the least limit",
            2,
            format!("SELECT * {{ {groups} }}"),
        ),
        (
            "two groups at the default limit",
            limit,
            optionals(groups, limit - 2),
        ),
    ]
    .into_iter()
    .filter_map(|(name, limit, text)| Some(format!("{name}: {}", parses(limit, text).err()?)))
    .collect();
    assert!(refused.is_empty(), "{refused:#?}");
    let past = parses(limit, optionals(groups, limit - 1)).unwrap_err();
    assert!(past.contains("nested deeper"), "{past}");
}
