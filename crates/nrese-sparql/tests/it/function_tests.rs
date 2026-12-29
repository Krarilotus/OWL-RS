//! String functions against the values their specifications give (SPARQL 1.1 §17.4.3,
//! XPath and XQuery Functions and Operators 3.1): the reference evaluator shares the
//! native one's functions, so the differential tests can't catch them.

use std::collections::BTreeSet;

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, NamedNode, Quad};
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

/// REPLACE replaces the match that starts first, and of the alternatives that match there
/// the first one (XPath and XQuery Functions and Operators 3.1 §5.6.4), also where a later
/// alternative matches inside it; the next match is looked for after its end.
#[test]
fn replace_takes_the_match_that_starts_first() {
    let mut wrong = Vec::new();
    for (text, pattern, expected) in [
        // Every match ends in the same text.
        ("zabb", ".abb|b", "[zabb]"),
        ("zabb", ".bb|b", "z[abb]"),
        ("zzzabbz", ".abb|b", "zz[zabb]z"),
        (" zabb", r"\s+\w+bb|b", "[ zabb]"),
        ("bagging", "[a-z]+ing|g", "[bagging]"),
        ("xaaabb", "(?:[a-wyz]{3}|[a-wyz]).b", "x[aaabb]"),
        ("!aabaab", "(?:[ac-z]{2}b[ac-z])?[ac-z]b", "![aabaab]"),
        ("!acbzb", "(?:[a-z]cb|c)[a-z]*b", "![acbzb]"),
        ("xabcabc", "(?:.abc)?a+b+c", "[xabcabc]"),
        // Every match has the same text inside.
        ("xzbacbbac", "(?:..acbb|b)a(?:c|d)", "x[zbacbbac]"),
        (" xzbacbbac", r"(?:\s+.\w+acbb|b)a(?:c|d)", "[ xzbacbbac]"),
        ("!aaabaa", "(?:[ac-z]{3}|[ac-z])(?:aba|baa)", "![aaabaa]"),
        ("xabcabc", "(?:.abc)?a+b+c.*", "[xabcabc]"),
        // Of two alternatives that match from the same start the first, not the longer.
        ("zabbb", ".abb|.abbb|b", "[zabb][b]"),
        // Matches one after the other, or after a text that only ends like one.
        ("cabac", "(?:ab|c)*c", "[c]aba[c]"),
        ("cabac", "(?:ab|c)*c[de]*", "[c]aba[c]"),
        (
            "abcHolmes xyz Holmes",
            r"\w+\s+Holmes",
            "abcHolmes [xyz Holmes]",
        ),
        (" xingabcing ", r"\s[A-Za-z]{0,12}ing\s", "[ xingabcing ]"),
    ] {
        let pattern = pattern.replace('\\', r"\\");
        // The text around a match shows where it starts and ends, with a group reference in
        // the replacement and without one.
        for (replacement, expected) in [("[$0]", expected.to_owned()), ("X", around(expected))] {
            let expression = format!(r#"REPLACE("{text}", "{pattern}", "{replacement}")"#);
            let answer = value(&expression);
            if answer.as_ref() != Some(&expected) {
                wrong.push(format!("{expression} is {answer:?}, not {expected:?}"));
            }
        }
        // Whether there is a match at all doesn't depend on where it starts.
        let expression = format!(r#"REGEX("{text}", "{pattern}")"#);
        assert_eq!(value(&expression).as_deref(), Some("true"), "{expression}");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A FILTER with REGEX keeps the texts that hold a match anywhere (XPath and XQuery
/// Functions and Operators 3.1 §5.6.3), whatever fixed text the pattern ends in.
#[test]
fn a_regex_filter_keeps_the_texts_with_a_match_anywhere() {
    // The pattern, its flags, the texts kept and the texts dropped.
    type Row = (
        &'static str,
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
    );
    let rows: [Row; 11] = [
        (
            r"\\w+ing",
            "",
            &["singing", "éing", " ing ring"],
            &["ing", " ing", "sin", "RING"],
        ),
        (r"\\w+ing", "i", &["RING"], &["ING"]),
        (r"\\w+aa", "", &["aaa", "éaa"], &["aa", " aa"]),
        (r"\\w+é", "", &["caé", "éé"], &["é", "cae"]),
        (r"\\w{2}ing", "", &["ring ering"], &["ring", " ring"]),
        (r"\\w+ing\\b", "", &["singer ring"], &["singer"]),
        (r"\\w+ing\\s\\w+ed", "", &["ring red"], &["red", "ing red"]),
        (r"^\\w+ing$", "m", &["a\nring"], &["a\nring b"]),
        (r"\\w+ing|dog", "", &["dog", "ring"], &["ing"]),
        (r"(\\w+)(ing)", "", &["ring"], &["ing"]),
        (r"\\w*", "", &["", " "], &[]),
    ];
    for (pattern, flags, kept, dropped) in rows {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let p = NamedNode::new_unchecked("http://e/p");
        for text in kept.iter().chain(dropped) {
            let o = nrese_rdf::Literal::from(*text);
            tx.insert(Quad::new(p.clone(), p.clone(), o, GraphName::DefaultGraph).as_ref());
        }
        tx.commit().unwrap();
        let text = format!(r#"SELECT ?o {{ ?s ?p ?o FILTER REGEX(?o, "{pattern}", "{flags}") }}"#);
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let snapshot = engine.snapshot();
        let QueryResults::Solutions(solutions) =
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap()
        else {
            panic!("solutions")
        };
        let answer: BTreeSet<String> = solutions
            .map(|row| match row.unwrap().get("o") {
                Some(nrese_rdf::Term::Literal(o)) => o.value().to_owned(),
                other => panic!("{other:?}"),
            })
            .collect();
        let expected = kept.iter().map(ToString::to_string).collect();
        assert_eq!(answer, expected, "{text}");
    }
}

/// `marked` with each `[…]` in it, brackets included, as one `X`.
fn around(marked: &str) -> String {
    let mut parts = marked.split('[');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        out.push('X');
        out.push_str(part.split_once(']').unwrap().1);
    }
    out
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

/// Spec: XPath and XQuery Functions 3.1 §19.2: a cast from a string first normalizes its white
/// space as the target type's `whiteSpace` facet says: collapsed for every type but
/// `xsd:string`, which keeps it. What is left has to be a lexical form of the type: a space
/// inside, or a no-break space or a form feed before it, is none. A typed literal isn't such a
/// string: with a space it is outside its type's lexical space (RDF 1.1 Concepts §5.1), so it has
/// no value.
#[test]
fn a_cast_from_a_string_collapses_its_white_space() {
    let mut wrong = Vec::new();
    for (target, text, expected) in [
        ("boolean", "true", "true"),
        ("boolean", "0", "false"),
        ("double", "1.5", "1.5"),
        ("double", "-INF", "-INF"),
        ("float", "1.5", "1.5"),
        ("decimal", "+01.50", "1.5"),
        ("integer", "+0042", "42"),
        ("date", "2024-02-29", "2024-02-29"),
        ("dateTime", "2024-02-29T10:00:00Z", "2024-02-29T10:00:00Z"),
        ("time", "10:00:00", "10:00:00"),
        ("duration", "P1Y2DT3H", "P1Y2DT3H"),
        ("yearMonthDuration", "P1Y2M", "P1Y2M"),
        ("dayTimeDuration", "P2DT3H", "P2DT3H"),
        ("gYear", "2024", "2024"),
        ("gYearMonth", "2024-02", "2024-02"),
        ("gMonth", "--02", "--02"),
        ("gMonthDay", "--02-29", "--02-29"),
        ("gDay", "---29", "---29"),
    ] {
        let cast = |text: &str| format!("<http://www.w3.org/2001/XMLSchema#{target}>({text})");
        let inside = format!("{} {}", &text[..1], &text[1..]);
        for (written, expected) in [
            (format!("\"{text}\""), Some(expected)),
            (format!("\" {text} \""), Some(expected)),
            (format!("\"\\t\\r\\n  {text}\\n\""), Some(expected)),
            (format!("\"\\n{text}\""), Some(expected)),
            (format!("\"{text}\\r\""), Some(expected)),
            (
                format!("\"{inside}\""),
                text[1..].is_empty().then_some(expected),
            ),
            (format!("\"\u{a0}{text}\""), None),
            (format!("\"\\f{text}\""), None),
            (
                format!("\" {text} \"^^<http://www.w3.org/2001/XMLSchema#{target}>"),
                None,
            ),
            ("\"  \"".to_owned(), None),
        ] {
            let found = value(&cast(&written));
            if found.as_deref() != expected {
                wrong.push(format!("{}: {found:?}, not {expected:?}", cast(&written)));
            }
        }
    }
    let string = value("<http://www.w3.org/2001/XMLSchema#string>(\" 1.5 \")");
    assert_eq!(string.as_deref(), Some(" 1.5 "));
    assert!(wrong.is_empty(), "{wrong:#?}");
    // A FILTER keeps the row such a text belongs to: " 9 " of the lengths " 4 " and " 9 ".
    let length = r#"CONCAT(" ", STR(STRLEN(?l)), " ")"#;
    let above = format!("<http://www.w3.org/2001/XMLSchema#double>({length}) > 4.5");
    assert_eq!(labels_kept(&above), Ok(1));
}

/// How many of the two resources labelled "word" and "two words" `condition` keeps, a FILTER
/// over their label `?l`; or the query's error.
fn labels_kept(condition: &str) -> Result<usize, String> {
    rows_over_labels(&format!(
        "SELECT ?s {{ ?s <http://example.org/label> ?l FILTER({condition}) }}"
    ))
}

/// The number of rows `text` gives over the two labels, or its error.
fn rows_over_labels(text: &str) -> Result<usize, String> {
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
    let query = SparqlParser::new()
        .parse_query(text)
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
        // The pattern and the flags are simple literals: one with a language tag is an error too.
        (
            r#"REGEX(?l, "^WORD"^^<http://www.w3.org/2001/XMLSchema#string>, "i")"#,
            1,
        ),
        (r#"REGEX(?l, "^word"@en)"#, 0),
        (r#"!REGEX(?l, "^word"@en)"#, 0),
        (r#"REGEX(CONCAT(?l, ""), "^word"@en)"#, 0),
        (r#"REGEX(?l, "^word", "i"@en)"#, 0),
        (r#"REPLACE(?l, "word"@en, "x") != "y""#, 0),
    ] {
        assert_eq!(labels_kept(condition), Ok(kept), "{condition}");
    }
    let many = &format!(
        r#"COALESCE(REGEX(?l, "{}(?=w)"), true)"#,
        r"\\w".repeat(1_300)
    );
    // One with what no search here can do is refused before a row is read, wherever it stands in the
    // query; from the data it is an error of its row, also where the row is one that a join leaves out.
    for condition in [
        r#"REGEX(?l, "(o)\\1")"#,
        r#"COALESCE(REGEX(?l, "(o)\\1"), true)"#,
        r#"?l = "word" || REGEX(?l, "(?=w)")"#,
        r#"REPLACE(?l, "[[:alpha:]]", "x") = "x""#,
        r#"EXISTS { ?s ?p ?o FILTER REGEX(?o, "(o)\\1") }"#,
        r#"?l = "none" && REGEX(?l, "o*+")"#,
        many.as_str(),
    ] {
        let refused = labels_kept(condition).unwrap_err();
        assert!(
            refused.starts_with("not supported: a REGEX or REPLACE"),
            "{condition}: {refused}"
        );
    }
    for (condition, kept) in [
        (r#"REGEX(?l, CONCAT("(o)", "\\1"))"#, 0),
        (r#"COALESCE(REGEX(?l, CONCAT("(o)", "\\1")), true)"#, 2),
        (r#"REGEX(?l, "(o)\\1", "q")"#, 0),
    ] {
        assert_eq!(labels_kept(condition), Ok(kept), "{condition}");
    }
    let left_out = "SELECT ?s { { SELECT ?s ?l { ?s <http://example.org/label> ?l ; <urn:none> ?x } } \
                    VALUES ?p { \"(o)\\\\1\" } FILTER REGEX(?l, ?p) }";
    assert_eq!(rows_over_labels(left_out), Ok(0));
    // So is one with an unknown flag, however long it is.
    for (pattern, flags) in [
        (".".repeat((1 << 17) + 1), "zq"),
        ("a".repeat(1 << 18), "z"),
    ] {
        let condition = format!(r#"COALESCE(REGEX(?l, "{pattern}", "{flags}"), true)"#);
        assert_eq!(labels_kept(&condition), Ok(2), "{flags}");
    }
}
