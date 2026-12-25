//! The prefix of generated names, and the algebra, against the search the parser had
//! before, kept here as the reference: the prefix `__`, and one `_` more for each reading
//! whose text has a name starting with it. A charged parse gives the same.

use std::fmt::Write;

use super::*;

fn reference<T>(
    options: &SparqlParser,
    text: &str,
    rule: impl Fn(&mut Parser<'_>) -> ParseResult<T>,
) -> ParseResult<T> {
    let mut prefix = String::from("__");
    loop {
        let (result, collide) = {
            let mut parser = Parser::new(text, options, &prefix);
            let result = rule(&mut parser);
            (result, parser.names_collide)
        };
        if !collide {
            return result;
        }
        prefix.push('_');
    }
}

#[derive(Debug)]
struct Unlimited;

impl Charge for Unlimited {
    fn take(&self, _: usize) -> Result<(), Refused> {
        Ok(())
    }

    fn release(&self, _: usize) {}
}

/// The parser and a charged one give what the reference gives for `text`.
fn same(text: &str) {
    let plain = SparqlParser::new();
    let charged = SparqlParser::charged(Arc::new(Unlimited));
    let update = text.contains("INSERT") || text.contains("DELETE");
    let [expected, got, got_charged] =
        [(&plain, true), (&plain, false), (&charged, false)].map(|(options, as_before)| {
            match (update, as_before) {
                (true, true) => format!("{:?}", reference(options, text, |p| p.update())),
                (true, false) => format!("{:?}", options.parse_with_names(text, |p| p.update())),
                (false, true) => format!("{:?}", reference(options, text, |p| p.query())),
                (false, false) => format!("{:?}", options.parse_with_names(text, |p| p.query())),
            }
        });
    assert_eq!(got, expected, "{text}");
    assert_eq!(got_charged, expected, "charged: {text}");
}

const PREFIX: &str = "PREFIX e: <http://e/> ";

#[test]
fn generated_names_are_those_of_the_reference() {
    for text in [
        "SELECT (COUNT(*) AS ?n) { ?s e:p ?o }",
        "SELECT (COUNT(*) AS ?__agg0) { ?s e:p ?o }",
        "SELECT ?__agg0 (COUNT(*) AS ?n) { ?__agg0 ?p [] } GROUP BY ?__agg0",
        "SELECT * { ?s e:p [ e:q ?o ] . _:__b0 e:r ?o }",
        "# ?__x\nSELECT (COUNT(*) AS ?n) { ?s e:p ?o }",
        "SELECT * { ?s e:p <urn:__x>, '__y', e:__z }",
        "SELECT ?s (SUM(?o) AS ?t) { ?s e:p ?o } GROUP BY ?s HAVING (SUM(?o) > 1 && COUNT(*) < 9)",
        "SELECT (STR(?__group0) AS ?g) { ?s e:p ?o } GROUP BY (STR(?o))",
        "SELECT * WHERE { { SELECT (1 AS ?__group0) WHERE {} GROUP BY (1) } VALUES ?____later { 1 } }",
        "SELECT * { { SELECT (1 AS ?__group0) {} GROUP BY (1) } { SELECT (1 AS ?___group1) {} GROUP BY (1) } }",
        "DESCRIBE <urn:x> ?__describe0",
        "DESCRIBE <urn:x> <urn:y> ?s WHERE { ?s e:p ?__o }",
        "SELECT (COUNT(*) AS ?n) (COUNT(*) AS ?m) WHERE { ?s ?p ?__x }",
        "SELECT (SUM(?x) AS ?a) WHERE { ?__s ?p ?x } HAVING (SUM(?x) > 0 && EXISTS { [] ?p ?x })",
        "SELECT (COUNT(?x) AS ?a) (COUNT(?x) AS ?b) WHERE { ?x e:p [] FILTER EXISTS { [] e:q ?__x } }",
        "SELECT * WHERE { ?__a e:p ?b LATERAL { SELECT ?b (COUNT(*) AS ?___agg0) WHERE { ?b e:q [] } GROUP BY ?b } }",
        "SELECT * WHERE { ?a e:p ?b LATERAL { SELECT ?b (COUNT(*) AS ?__agg0) WHERE { ?b e:q [] } GROUP BY ?b } }",
        "ASK { ?__a e:p ?b } GROUP BY (STR(?b)) HAVING (COUNT(*) > 0)",
        "CONSTRUCT { ?s e:p ?o } WHERE { ?s e:p (1 [] ?__x) } GROUP BY ?s (1)",
        "SELECT * { ?__s e:p ) }",
        "SELECT * { ?s e:p ) ?__t }",
        "INSERT DATA { _:__b0 e:p [] } ; INSERT DATA { _:__b0 e:q 1 }",
        "INSERT DATA { [] e:p 1 } ; INSERT DATA { _:___b0 e:q [] }",
        "INSERT { ?__a e:p [] } WHERE { ?__a e:q ?o }",
        "DELETE { ?a e:p ?__b } INSERT { _:n e:q ?a } WHERE { ?a e:p ?__b OPTIONAL { ?a e:r [] } } ; INSERT DATA { [] e:p 1 }",
    ] {
        same(&format!("{PREFIX}{text}"));
    }
}

/// A small generator, the same texts every run.
struct Rng(usize);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    /// A run of leading underscores.
    fn run(&mut self) -> String {
        "_".repeat([0, 1, 2, 2, 3, 3, 4, 6][self.below(8)])
    }
}

fn part(rng: &mut Rng) -> String {
    let u = rng.run();
    let i = rng.below(3);
    match rng.below(15) {
        0 => format!("?{u}a e:p ?{u}b ."),
        1 => format!("[] e:p [ e:q ?{u}c ] ."),
        2 => format!("_:{u}l e:p 1 ."),
        3 => format!("?{u}d e:p (1 [] 2) ."),
        4 => format!(
            "{{ SELECT ?{u}e (COUNT(*) AS ?{u}f) WHERE {{ ?{u}e e:p [] }} GROUP BY ?{u}e \
             HAVING (COUNT(*) > 0) }}"
        ),
        5 => format!("{{ SELECT (1 AS ?{u}group{i}) WHERE {{}} GROUP BY (1) }}"),
        6 => format!(
            "LATERAL {{ SELECT ?{u}a (SUM(?{u}b) AS ?{u}s) WHERE {{ ?{u}a e:p ?{u}b }} \
             GROUP BY ?{u}a }}"
        ),
        7 => format!("BIND(STR(?{u}a) AS ?{u}g)"),
        8 => format!("VALUES (?{u}a ?{u}h) {{ (1 2) }}"),
        9 => format!("FILTER EXISTS {{ [] e:p ?{u}a }}"),
        10 => format!("OPTIONAL {{ ?{u}a e:r [] }}"),
        11 => "?x e:p ) .".to_owned(),
        12 => format!("{{ SELECT * WHERE {{ ?{u}b e:p [] }} }}"),
        13 => format!("?{u}agg{i} e:p ?{u}b{i} ."),
        _ => format!("_:{u}b{i} e:p [] ."),
    }
}

fn text(rng: &mut Rng) -> String {
    let mut parts = String::new();
    for _ in 0..=rng.below(5) {
        write!(parts, "{} ", part(rng)).expect("a string");
    }
    let u = rng.run();
    let form = match rng.below(8) {
        0 => format!("SELECT * WHERE {{ {parts}}}"),
        1 => format!(
            "SELECT ?{u}a (COUNT(*) AS ?{u}n) (SAMPLE(?{u}b) AS ?{u}m) WHERE {{ {parts}}} \
             GROUP BY ?{u}a (STR(?{u}b)) HAVING (COUNT(*) > 1)"
        ),
        2 => format!("ASK WHERE {{ {parts}}} GROUP BY (1) HAVING (COUNT(*) > 0)"),
        3 => format!("DESCRIBE <urn:x> ?{u}describe0 WHERE {{ {parts}}}"),
        4 => format!(
            "SELECT (COUNT(*) AS ?{u}c) (COUNT(*) AS ?{u}d) WHERE {{ {parts}}} GROUP BY (STR(?{u}a))"
        ),
        5 => format!("INSERT DATA {{ _:{u}b0 e:p [] }} ; INSERT DATA {{ _:{u}b0 e:q [] }}"),
        6 => format!("INSERT {{ ?{u}a e:p [] }} WHERE {{ {parts}}}"),
        _ => format!(
            "DELETE {{ ?{u}a e:p ?{u}b }} INSERT {{ _:{u}n e:q ?{u}a }} WHERE {{ {parts}}} ; \
             INSERT DATA {{ [] e:p 1 }}"
        ),
    };
    format!("{PREFIX}{form}")
}

#[test]
fn generated_names_are_those_of_the_reference_for_generated_texts() {
    let mut rng = Rng(0x9e37_79b9);
    for _ in 0..3_000 {
        same(&text(&mut rng));
    }
}
