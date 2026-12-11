//! IRI resolution and parse-print-parse round-trip checks for `nrese-sparql-syntax`.
//!
//! An IRI with a scheme is kept as written wherever it appears, with or without a base in
//! scope; only a reference without a scheme is resolved against the base IRI (SPARQL 1.1
//! §4.1.1, §4.1.1.2; RFC 3986 §5.2). A prefixed name is the prefix IRI concatenated with
//! the unescaped local part (§4.1.1.1). Every accepted query and update therefore prints
//! back to text that reads back to the same IRIs.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use nrese_rdf::NamedNode;
use nrese_sparql_syntax::algebra::GraphPattern;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern};
use nrese_sparql_syntax::{Query, SparqlParser, Update};

#[derive(Clone, Copy)]
struct IriCase {
    label: &'static str,
    text: &'static str,
}

const ABS_BASES: &[IriCase] = &[
    IriCase {
        label: "abs/clean/dir",
        text: "http://b.example/x/y/",
    },
    IriCase {
        label: "abs/clean/file",
        text: "http://b.example/x/y",
    },
    IriCase {
        label: "abs/clean/host",
        text: "http://b.example",
    },
    IriCase {
        label: "abs/clean/scheme-only",
        text: "http:",
    },
    IriCase {
        label: "abs/clean/noauth",
        text: "http:x/y/",
    },
    IriCase {
        label: "abs/dot-start",
        text: "http://b.example/./x/y/",
    },
    IriCase {
        label: "abs/dotdot-start",
        text: "http://b.example/../x/y/",
    },
    IriCase {
        label: "abs/dot-mid",
        text: "http://b.example/x/./y/",
    },
    IriCase {
        label: "abs/dotdot-mid",
        text: "http://b.example/x/../y/",
    },
    IriCase {
        label: "abs/dot-end",
        text: "http://b.example/x/y/.",
    },
    IriCase {
        label: "abs/dotdot-end",
        text: "http://b.example/x/y/..",
    },
    IriCase {
        label: "abs/noauth-dot-start",
        text: "http:./x/y/",
    },
    IriCase {
        label: "abs/noauth-dotdot-start",
        text: "http:../x/y/",
    },
    IriCase {
        label: "abs/noauth-dot-mid",
        text: "http:x/./y/",
    },
    IriCase {
        label: "abs/noauth-dotdot-mid",
        text: "http:x/../y/",
    },
    IriCase {
        label: "abs/noauth-dot-end",
        text: "http:x/.",
    },
    IriCase {
        label: "abs/noauth-dotdot-end",
        text: "http:x/..",
    },
    IriCase {
        label: "abs/noauth-bare-dot",
        text: "http:.",
    },
    IriCase {
        label: "abs/noauth-bare-dotdot",
        text: "http:..",
    },
    IriCase {
        label: "abs/noauth-guard-dot",
        text: "a:/.//x/",
    },
    IriCase {
        label: "abs/noauth-guard-dotdot",
        text: "a:/..//x/",
    },
    IriCase {
        label: "abs/dots-in-qf",
        text: "http://b.example/x/y?q=/./..#f/../g",
    },
];

const REL_BASES: &[IriCase] = &[
    IriCase {
        label: "rel/clean/dir",
        text: "sub/",
    },
    IriCase {
        label: "rel/clean/rooted",
        text: "/abs/",
    },
    IriCase {
        label: "rel/clean/frag",
        text: "#frag",
    },
    IriCase {
        label: "rel/clean/query",
        text: "?q=1",
    },
    IriCase {
        label: "rel/clean/empty",
        text: "",
    },
    IriCase {
        label: "rel/dot-start",
        text: "./sub/",
    },
    IriCase {
        label: "rel/dotdot-start",
        text: "../sub/",
    },
    IriCase {
        label: "rel/dot-mid",
        text: "a/./b/",
    },
    IriCase {
        label: "rel/dotdot-mid",
        text: "a/../b/",
    },
    IriCase {
        label: "rel/dot-only",
        text: ".",
    },
    IriCase {
        label: "rel/dotdot-only",
        text: "..",
    },
    IriCase {
        label: "rel/dot-end",
        text: "a/.",
    },
    IriCase {
        label: "rel/dotdot-end",
        text: "a/..",
    },
    IriCase {
        label: "rel/dotdot-dblslash",
        text: "..//sub/",
    },
];

const ABS_PREFIXES: &[IriCase] = &[
    IriCase {
        label: "abs/clean/dir",
        text: "http://p.example/a/b/",
    },
    IriCase {
        label: "abs/clean/file",
        text: "http://p.example/a/b",
    },
    IriCase {
        label: "abs/clean/frag",
        text: "http://p.example/a/b#",
    },
    IriCase {
        label: "abs/clean/host",
        text: "http://p.example",
    },
    IriCase {
        label: "abs/clean/scheme-only",
        text: "http:",
    },
    IriCase {
        label: "abs/dot-start",
        text: "http://p.example/./a/",
    },
    IriCase {
        label: "abs/dotdot-start",
        text: "http://p.example/../a/",
    },
    IriCase {
        label: "abs/dot-mid",
        text: "http://p.example/a/./b/",
    },
    IriCase {
        label: "abs/dotdot-mid",
        text: "http://p.example/a/../b/",
    },
    IriCase {
        label: "abs/dot-end",
        text: "http://p.example/a/b/.",
    },
    IriCase {
        label: "abs/dotdot-end",
        text: "http://p.example/a/b/..",
    },
    IriCase {
        label: "abs/root-dot-end",
        text: "http://p.example/.",
    },
    IriCase {
        label: "abs/root-dotdot-end",
        text: "http://p.example/..",
    },
    IriCase {
        label: "abs/noauth-dot-start",
        text: "http:./a/",
    },
    IriCase {
        label: "abs/noauth-dotdot-start",
        text: "http:../a/",
    },
    IriCase {
        label: "abs/noauth-dot-mid",
        text: "http:a/./b/",
    },
    IriCase {
        label: "abs/noauth-dotdot-mid",
        text: "http:a/../b/",
    },
    IriCase {
        label: "abs/noauth-dot-end",
        text: "http:a/.",
    },
    IriCase {
        label: "abs/noauth-dotdot-end",
        text: "http:a/..",
    },
    IriCase {
        label: "abs/noauth-bare-dot",
        text: "http:.",
    },
    IriCase {
        label: "abs/noauth-bare-dotdot",
        text: "http:..",
    },
    IriCase {
        label: "abs/noauth-guard-dot",
        text: "a:/.//b/",
    },
    IriCase {
        label: "abs/noauth-guard-dotdot",
        text: "a:/..//b/",
    },
    IriCase {
        label: "abs/dot-before-frag",
        text: "http://p.example/a/./b#",
    },
    IriCase {
        label: "abs/dotdot-before-frag",
        text: "http://p.example/a/../b#",
    },
    IriCase {
        label: "abs/dots-in-query",
        text: "http://p.example/a/b?q=/./..#",
    },
];

const REL_PREFIXES: &[IriCase] = &[
    IriCase {
        label: "rel/clean/dir",
        text: "ns/",
    },
    IriCase {
        label: "rel/clean/rooted",
        text: "/ns/",
    },
    IriCase {
        label: "rel/clean/frag",
        text: "#",
    },
    IriCase {
        label: "rel/clean/query",
        text: "?q=",
    },
    IriCase {
        label: "rel/clean/empty",
        text: "",
    },
    IriCase {
        label: "rel/dot-start",
        text: "./ns/",
    },
    IriCase {
        label: "rel/dotdot-start",
        text: "../ns/",
    },
    IriCase {
        label: "rel/dot-mid",
        text: "a/./b/",
    },
    IriCase {
        label: "rel/dotdot-mid",
        text: "a/../b/",
    },
    IriCase {
        label: "rel/dot-only",
        text: ".",
    },
    IriCase {
        label: "rel/dotdot-only",
        text: "..",
    },
    IriCase {
        label: "rel/rooted-dot-start",
        text: "/./ns/",
    },
    IriCase {
        label: "rel/rooted-dotdot-start",
        text: "/../ns/",
    },
    IriCase {
        label: "rel/dot-end",
        text: "a/.",
    },
    IriCase {
        label: "rel/dotdot-end",
        text: "a/..",
    },
    IriCase {
        label: "rel/dotdot-dblslash",
        text: "..//ns/",
    },
];

const REL_USAGES: &[IriCase] = &[
    IriCase {
        label: "rel/clean/seg",
        text: "r",
    },
    IriCase {
        label: "rel/clean/rooted",
        text: "/r",
    },
    IriCase {
        label: "rel/clean/frag",
        text: "#r",
    },
    IriCase {
        label: "rel/clean/query",
        text: "?q=1",
    },
    IriCase {
        label: "rel/clean/empty",
        text: "",
    },
    IriCase {
        label: "rel/dot-start",
        text: "./r",
    },
    IriCase {
        label: "rel/dotdot-start",
        text: "../r",
    },
    IriCase {
        label: "rel/dot-mid",
        text: "a/./b",
    },
    IriCase {
        label: "rel/dotdot-mid",
        text: "a/../b",
    },
    IriCase {
        label: "rel/dot-only",
        text: ".",
    },
    IriCase {
        label: "rel/dotdot-only",
        text: "..",
    },
    IriCase {
        label: "rel/rooted-dot-start",
        text: "/./r",
    },
    IriCase {
        label: "rel/rooted-dotdot-start",
        text: "/../r",
    },
    IriCase {
        label: "rel/dot-end",
        text: "a/.",
    },
    IriCase {
        label: "rel/dotdot-end",
        text: "a/..",
    },
    IriCase {
        label: "rel/dotdot-dblslash",
        text: "..//r",
    },
];

const ABS_USAGES: &[IriCase] = &[
    IriCase {
        label: "abs/clean",
        text: "http://f.example/a/b",
    },
    IriCase {
        label: "abs/dot-start",
        text: "http://f.example/./a",
    },
    IriCase {
        label: "abs/dotdot-start",
        text: "http://f.example/../a",
    },
    IriCase {
        label: "abs/dot-mid",
        text: "http://f.example/a/./b",
    },
    IriCase {
        label: "abs/dotdot-mid",
        text: "http://f.example/a/../b",
    },
    IriCase {
        label: "abs/dot-end",
        text: "http://f.example/a/.",
    },
    IriCase {
        label: "abs/dotdot-end",
        text: "http://f.example/a/..",
    },
    IriCase {
        label: "abs/noauth-dot-start",
        text: "http:./a",
    },
    IriCase {
        label: "abs/noauth-dotdot-start",
        text: "http:../a",
    },
    IriCase {
        label: "abs/noauth-dot-mid",
        text: "http:a/./b",
    },
    IriCase {
        label: "abs/noauth-dotdot-mid",
        text: "http:a/../b",
    },
    IriCase {
        label: "abs/noauth-dot-end",
        text: "http:a/.",
    },
    IriCase {
        label: "abs/noauth-dotdot-end",
        text: "http:a/..",
    },
    IriCase {
        label: "abs/noauth-bare-dot",
        text: "http:.",
    },
    IriCase {
        label: "abs/noauth-bare-dotdot",
        text: "http:..",
    },
    IriCase {
        label: "abs/noauth-guard-dot",
        text: "a:/.//b",
    },
    IriCase {
        label: "abs/noauth-guard-dotdot",
        text: "a:/..//b",
    },
];

const PREFIXED_LOCALS: &[IriCase] = &[
    IriCase {
        label: "plain",
        text: ":x",
    },
    IriCase {
        label: "empty",
        text: ":",
    },
    IriCase {
        label: "esc-dot",
        text: r":\.",
    },
    IriCase {
        label: "esc-dotdot",
        text: r":\.\.",
    },
    IriCase {
        label: "esc-mid-dot",
        text: r":m\/\.\/n",
    },
    IriCase {
        label: "esc-mid-dotdot",
        text: r":m\/\.\.\/n",
    },
    IriCase {
        label: "esc-lead-slash-dot",
        text: r":\/\.\/n",
    },
    IriCase {
        label: "esc-lead-slash-dotdot",
        text: r":\/\.\.\/n",
    },
    IriCase {
        label: "esc-end-slash-dot",
        text: r":\/\.",
    },
    IriCase {
        label: "esc-end-slash-dotdot",
        text: r":\/\.\.",
    },
    IriCase {
        label: "esc-plain-dot",
        text: r":c\~z\.",
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Query,
    Update,
}

struct Failure {
    family: String,
    shape: String,
    input: String,
    first_printed: String,
    second_printed: String,
    ast_differs: bool,
    second_err: Option<String>,
}

struct Report {
    reparse: SparqlParser,
    generated: usize,
    accepted: usize,
    rejected_no_base: usize,
    unexpected_errors: Vec<String>,
    failures: Vec<Failure>,
}

fn is_relative_without_base_error(message: &str) -> bool {
    message.contains("no base IRI") && message.contains("no scheme")
}

impl Report {
    fn new(reparse: SparqlParser) -> Self {
        Self {
            reparse,
            generated: 0,
            accepted: 0,
            rejected_no_base: 0,
            unexpected_errors: Vec::new(),
            failures: Vec::new(),
        }
    }

    fn check(&mut self, parser: &SparqlParser, kind: Kind, family: &str, shape: &str, text: &str) {
        self.generated += 1;
        match kind {
            Kind::Query => {
                let first = match parser.parse_query(text) {
                    Ok(first) => first,
                    Err(error) if is_relative_without_base_error(error.message()) => {
                        self.rejected_no_base += 1;
                        return;
                    }
                    Err(error) => {
                        self.unexpected_errors
                            .push(format!("{family} ({shape}): {error}\n  input: {text}"));
                        return;
                    }
                };
                self.accepted += 1;
                let printed = first.to_string();
                match self.reparse.parse_query(&printed) {
                    Ok(second) => {
                        let again = second.to_string();
                        let ast_differs = second != first;
                        if ast_differs || again != printed {
                            self.failures.push(Failure {
                                family: family.to_owned(),
                                shape: shape.to_owned(),
                                input: text.to_owned(),
                                first_printed: printed,
                                second_printed: again,
                                ast_differs,
                                second_err: None,
                            });
                        }
                    }
                    Err(error) => {
                        self.failures.push(Failure {
                            family: family.to_owned(),
                            shape: shape.to_owned(),
                            input: text.to_owned(),
                            first_printed: printed,
                            second_printed: String::new(),
                            ast_differs: true,
                            second_err: Some(error.to_string()),
                        });
                    }
                }
            }
            Kind::Update => {
                let first = match parser.parse_update(text) {
                    Ok(first) => first,
                    Err(error) if is_relative_without_base_error(error.message()) => {
                        self.rejected_no_base += 1;
                        return;
                    }
                    Err(error) => {
                        self.unexpected_errors
                            .push(format!("{family} ({shape}): {error}\n  input: {text}"));
                        return;
                    }
                };
                self.accepted += 1;
                let printed = first.to_string();
                match self.reparse.parse_update(&printed) {
                    Ok(second) => {
                        let again = second.to_string();
                        let ast_differs = second != first;
                        if ast_differs || again != printed {
                            self.failures.push(Failure {
                                family: family.to_owned(),
                                shape: shape.to_owned(),
                                input: text.to_owned(),
                                first_printed: printed,
                                second_printed: again,
                                ast_differs,
                                second_err: None,
                            });
                        }
                    }
                    Err(error) => {
                        self.failures.push(Failure {
                            family: family.to_owned(),
                            shape: shape.to_owned(),
                            input: text.to_owned(),
                            first_printed: printed,
                            second_printed: String::new(),
                            ast_differs: true,
                            second_err: Some(error.to_string()),
                        });
                    }
                }
            }
        }
    }

    fn check_both_forms(
        &mut self,
        parser: &SparqlParser,
        family: &str,
        shape: &str,
        prologue: &str,
        term: &str,
    ) {
        let query = format!("{prologue}SELECT * WHERE {{ {term} <http://e.example/p> ?o }}");
        self.check(
            parser,
            Kind::Query,
            &format!("{family} [query]"),
            shape,
            &query,
        );
        let update =
            format!("{prologue}INSERT DATA {{ {term} <http://e.example/p> <http://e.example/o> }}");
        self.check(
            parser,
            Kind::Update,
            &format!("{family} [update]"),
            shape,
            &update,
        );
    }
}

fn pick(list: &[IriCase], labels: &[&str]) -> Vec<IriCase> {
    labels
        .iter()
        .map(|label| {
            *list
                .iter()
                .find(|item| item.label == *label)
                .unwrap_or_else(|| panic!("unknown case label: {label}"))
        })
        .collect()
}

fn run_family_check(external_base: Option<&str>, expected_accepted: usize) {
    let base_parser = match external_base {
        Some(base) => SparqlParser::new().with_base_iri(base).unwrap(),
        None => SparqlParser::new(),
    };
    let mut report = Report::new(base_parser.clone());

    // Representative bases for full cross-products, plus every base checked individually.
    let rep_abs_bases = pick(
        ABS_BASES,
        &[
            "abs/clean/dir",
            "abs/clean/host",
            "abs/clean/scheme-only",
            "abs/clean/noauth",
            "abs/dot-start",
            "abs/dotdot-mid",
            "abs/dotdot-end",
            "abs/noauth-dot-start",
            "abs/noauth-guard-dot",
            "abs/noauth-guard-dotdot",
        ],
    );

    // 1. Zero BASE + PREFIX (absolute and relative) + prefixed name (plain, empty, escaped).
    for p in ABS_PREFIXES.iter().chain(REL_PREFIXES.iter()) {
        let prologue = format!("PREFIX : <{}> ", p.text);
        for local in PREFIXED_LOCALS {
            report.check_both_forms(
                &base_parser,
                &format!("0-BASE, PREFIX, local={}", local.label),
                &format!("prefix={}", p.label),
                &prologue,
                local.text,
            );
        }
    }

    // 2. Zero BASE + full absolute IRI.
    for u in ABS_USAGES {
        report.check_both_forms(
            &base_parser,
            "0-BASE, full IRI",
            &format!("iri={}", u.label),
            "",
            &format!("<{}>", u.text),
        );
    }

    // 3. One BASE (every BASE shape) + no PREFIX, used via relative IRI and full IRI.
    for b in ABS_BASES {
        let prologue = format!("BASE <{}> ", b.text);
        for u in REL_USAGES {
            report.check_both_forms(
                &base_parser,
                "1-BASE, relative IRI",
                &format!("base={}, rel={}", b.label, u.label),
                &prologue,
                &format!("<{}>", u.text),
            );
        }
        for u in ABS_USAGES {
            report.check_both_forms(
                &base_parser,
                "1-BASE, full IRI",
                &format!("base={}, iri={}", b.label, u.label),
                &prologue,
                &format!("<{}>", u.text),
            );
        }
    }

    // 4. One BASE + PREFIX BEFORE BASE (every PREFIX shape x representative BASEs).
    for b in &rep_abs_bases {
        for p in ABS_PREFIXES.iter().chain(REL_PREFIXES.iter()) {
            let prologue = format!("PREFIX : <{}> BASE <{}> ", p.text, b.text);
            for local in PREFIXED_LOCALS {
                report.check_both_forms(
                    &base_parser,
                    &format!("1-BASE, PREFIX-before-BASE, local={}", local.label),
                    &format!("prefix={}, base={}", p.label, b.label),
                    &prologue,
                    local.text,
                );
            }
            for u in [REL_USAGES[0], REL_USAGES[5], REL_USAGES[6], REL_USAGES[10]] {
                report.check_both_forms(
                    &base_parser,
                    "1-BASE, PREFIX-before-BASE, rel IRI",
                    &format!("prefix={}, base={}, rel={}", p.label, b.label, u.label),
                    &prologue,
                    &format!("<{}>", u.text),
                );
            }
        }
    }

    // 5. One BASE + PREFIX AFTER BASE (every PREFIX shape x representative BASEs).
    for b in &rep_abs_bases {
        for p in ABS_PREFIXES.iter().chain(REL_PREFIXES.iter()) {
            let prologue = format!("BASE <{}> PREFIX : <{}> ", b.text, p.text);
            for local in PREFIXED_LOCALS {
                report.check_both_forms(
                    &base_parser,
                    &format!("1-BASE, BASE-before-PREFIX, local={}", local.label),
                    &format!("base={}, prefix={}", b.label, p.label),
                    &prologue,
                    local.text,
                );
            }
            for u in [REL_USAGES[0], REL_USAGES[5], REL_USAGES[6], REL_USAGES[10]] {
                report.check_both_forms(
                    &base_parser,
                    "1-BASE, BASE-before-PREFIX, rel IRI",
                    &format!("base={}, prefix={}, rel={}", b.label, p.label, u.label),
                    &prologue,
                    &format!("<{}>", u.text),
                );
            }
        }
    }

    // 6. Two BASE lines in one prologue: (abs + abs) and (abs + rel), with PREFIX before,
    //    between, and after the two BASE lines, used via prefixed name and relative IRI.
    let two_base_firsts = pick(
        ABS_BASES,
        &[
            "abs/clean/dir",
            "abs/dot-start",
            "abs/dotdot-mid",
            "abs/dotdot-end",
            "abs/noauth-dot-start",
            "abs/noauth-guard-dot",
        ],
    );
    let mut two_base_seconds = two_base_firsts.clone();
    two_base_seconds.extend_from_slice(REL_BASES);
    let mut two_base_prefixes = pick(
        ABS_PREFIXES,
        &[
            "abs/clean/dir",
            "abs/dot-start",
            "abs/dotdot-mid",
            "abs/dotdot-end",
            "abs/noauth-dot-start",
            "abs/noauth-guard-dot",
            "abs/noauth-guard-dotdot",
        ],
    );
    two_base_prefixes.extend(pick(
        REL_PREFIXES,
        &[
            "rel/clean/dir",
            "rel/dot-start",
            "rel/dotdot-start",
            "rel/dotdot-only",
            "rel/dotdot-dblslash",
        ],
    ));

    for b1 in &two_base_firsts {
        for b2 in &two_base_seconds {
            for p in &two_base_prefixes {
                let orders = [
                    (
                        "2-BASE, PREFIX-B1-B2",
                        format!(
                            "PREFIX : <{}> BASE <{}> BASE <{}> ",
                            p.text, b1.text, b2.text
                        ),
                    ),
                    (
                        "2-BASE, B1-PREFIX-B2",
                        format!(
                            "BASE <{}> PREFIX : <{}> BASE <{}> ",
                            b1.text, p.text, b2.text
                        ),
                    ),
                    (
                        "2-BASE, B1-B2-PREFIX",
                        format!(
                            "BASE <{}> BASE <{}> PREFIX : <{}> ",
                            b1.text, b2.text, p.text
                        ),
                    ),
                ];
                for (order_name, prologue) in orders {
                    for local in [
                        PREFIXED_LOCALS[0],
                        PREFIXED_LOCALS[1],
                        PREFIXED_LOCALS[2],
                        PREFIXED_LOCALS[5],
                    ] {
                        report.check_both_forms(
                            &base_parser,
                            &format!("{order_name}, local={}", local.label),
                            &format!("b1={}, b2={}, p={}", b1.label, b2.label, p.label),
                            &prologue,
                            local.text,
                        );
                    }
                    for u in [REL_USAGES[0], REL_USAGES[6], REL_USAGES[10]] {
                        report.check_both_forms(
                            &base_parser,
                            &format!("{order_name}, rel IRI"),
                            &format!(
                                "b1={}, b2={}, p={}, rel={}",
                                b1.label, b2.label, p.label, u.label
                            ),
                            &prologue,
                            &format!("<{}>", u.text),
                        );
                    }
                }
            }
        }
    }

    // 7. Multi-operation updates with BASE declared in a later prologue (or trailing prologue),
    //    and two BASE lines across operations.
    let multi_op_bases = pick(
        ABS_BASES,
        &["abs/clean/dir", "abs/dotdot-mid", "abs/noauth-dot-start"],
    );
    for u in ABS_USAGES {
        for b in &multi_op_bases {
            let op_then_base_op = format!(
                "INSERT DATA {{ <{}> <http://e.example/p> <http://e.example/o> }} ; BASE <{}> INSERT DATA {{ <x> <p> <o> }}",
                u.text, b.text
            );
            report.check(
                &base_parser,
                Kind::Update,
                "update multi-op: full IRI before later BASE",
                &format!("iri={}, base={}", u.label, b.label),
                &op_then_base_op,
            );
            let op_then_trailing_base = format!(
                "INSERT DATA {{ <{}> <http://e.example/p> <http://e.example/o> }} ; BASE <{}>",
                u.text, b.text
            );
            report.check(
                &base_parser,
                Kind::Update,
                "update trailing BASE: full IRI before trailing BASE",
                &format!("iri={}, base={}", u.label, b.label),
                &op_then_trailing_base,
            );
        }
    }
    for p in ABS_PREFIXES {
        for local in [PREFIXED_LOCALS[0], PREFIXED_LOCALS[1], PREFIXED_LOCALS[2]] {
            let text = format!(
                "PREFIX : <{}> INSERT DATA {{ {} <http://e.example/p> <http://e.example/o> }} ; BASE <http://b.example/x/> INSERT DATA {{ <r> <p> <o> }}",
                p.text, local.text
            );
            report.check(
                &base_parser,
                Kind::Update,
                &format!(
                    "update multi-op: PREFIX+op before later BASE, local={}",
                    local.label
                ),
                &format!("prefix={}", p.label),
                &text,
            );
        }
    }
    for b1 in &two_base_firsts {
        for b2 in &two_base_seconds {
            let text = format!(
                "BASE <{}> INSERT DATA {{ <a/../b> <p> <o> }} ; BASE <{}> INSERT DATA {{ <c/./d> <p> <o> }}",
                b1.text, b2.text
            );
            report.check(
                &base_parser,
                Kind::Update,
                "update multi-op: BASE1 then BASE2 across ops",
                &format!("b1={}, b2={}", b1.label, b2.label),
                &text,
            );
        }
    }

    // 8. SparqlParser builder entry points: `with_prefix` and `with_base_iri`.
    for p in ABS_PREFIXES {
        let parser = base_parser
            .clone()
            .with_prefix("", p.text)
            .unwrap_or_else(|e| panic!("with_prefix({}): {e}", p.text));
        for local in PREFIXED_LOCALS {
            report.check_both_forms(
                &parser,
                &format!("with_prefix, 0-BASE, local={}", local.label),
                &format!("prefix={}", p.label),
                "",
                local.text,
            );
            report.check_both_forms(
                &parser,
                &format!("with_prefix, 1-BASE, local={}", local.label),
                &format!("prefix={}", p.label),
                "BASE <http://b.example/x/y/> ",
                local.text,
            );
        }
    }
    for b in ABS_BASES {
        let parser = SparqlParser::new()
            .with_base_iri(b.text)
            .unwrap_or_else(|e| panic!("with_base_iri({}): {e}", b.text));
        for u in REL_USAGES {
            report.check_both_forms(
                &parser,
                "with_base_iri, 0-BASE, rel IRI",
                &format!("with_base={}, rel={}", b.label, u.label),
                "",
                &format!("<{}>", u.text),
            );
        }
        let mut with_base_prefixes = pick(ABS_PREFIXES, &["abs/clean/dir", "abs/dotdot-mid"]);
        with_base_prefixes.extend(pick(REL_PREFIXES, &["rel/dotdot-start"]));
        for p in &with_base_prefixes {
            report.check_both_forms(
                &parser,
                "with_base_iri, PREFIX, local=plain",
                &format!("with_base={}, prefix={}", b.label, p.label),
                &format!("PREFIX : <{}> ", p.text),
                ":x",
            );
        }
        let both = parser
            .clone()
            .with_prefix("", "http://p.example/a/../b/")
            .unwrap();
        report.check_both_forms(
            &both,
            "with_base_iri + with_prefix, local=plain",
            &format!("with_base={}, with_prefix=abs/dotdot-mid", b.label),
            "",
            ":x",
        );
    }

    // 9. All other syntactic IRI positions in queries and updates (PREFIX before BASE).
    let pro = "PREFIX : <http://p.example/a/../b/> BASE <http://b.example/> ";
    let query_positions = [
        (
            "query/datatype",
            format!("{pro}SELECT * WHERE {{ ?s ?p \"v\"^^:t }}"),
        ),
        (
            "query/from",
            format!("{pro}SELECT * FROM :g WHERE {{ ?s ?p ?o }}"),
        ),
        (
            "query/from-named",
            format!("{pro}SELECT * FROM NAMED :g WHERE {{ ?s ?p ?o }}"),
        ),
        (
            "query/graph",
            format!("{pro}SELECT * WHERE {{ GRAPH :g {{ ?s ?p ?o }} }}"),
        ),
        (
            "query/service",
            format!("{pro}SELECT * WHERE {{ SERVICE :s {{ ?s ?p ?o }} }}"),
        ),
        (
            "query/describe",
            format!("{pro}DESCRIBE :x WHERE {{ ?s ?p ?o }}"),
        ),
        (
            "query/construct",
            format!("{pro}CONSTRUCT {{ :x :p ?o }} WHERE {{ ?s ?p ?o }}"),
        ),
        ("query/ask", format!("{pro}ASK WHERE {{ :x :p ?o }}")),
        (
            "query/expr-iri",
            format!("{pro}SELECT (:x AS ?r) WHERE {{}}"),
        ),
        (
            "query/reifier-annot",
            format!("{pro}SELECT * WHERE {{ ?s :p ?o ~ :r {{| :a \"v\" |}} }}"),
        ),
    ];
    for (pos, text) in &query_positions {
        report.check(
            &base_parser,
            Kind::Query,
            "positions: PREFIX-before-BASE [query]",
            pos,
            text,
        );
    }
    let update_positions = [
        (
            "update/delete-data",
            format!("{pro}DELETE DATA {{ :s :p :o }}"),
        ),
        (
            "update/delete-insert-where",
            format!("{pro}DELETE {{ ?s :p ?o }} INSERT {{ ?s :q ?o }} WHERE {{ ?s :p ?o }}"),
        ),
        (
            "update/with",
            format!("{pro}WITH :g DELETE {{ ?s :p ?o }} WHERE {{ ?s :p ?o }}"),
        ),
        (
            "update/using",
            format!("{pro}DELETE {{ ?s :p ?o }} USING :g WHERE {{ ?s :p ?o }}"),
        ),
        ("update/load", format!("{pro}LOAD :src INTO GRAPH :dst")),
        ("update/clear", format!("{pro}CLEAR GRAPH :g")),
        ("update/drop", format!("{pro}DROP GRAPH :g")),
        ("update/create", format!("{pro}CREATE GRAPH :g")),
        ("update/add", format!("{pro}ADD GRAPH :g1 TO GRAPH :g2")),
        (
            "update/reifier-annot",
            format!(
                "{pro}DELETE {{ ?s :r ?o ~ :i {{| :a \"v\" |}} }} WHERE {{ ?s :p ?o ~ :i {{| :q \"v\" |}} }}"
            ),
        ),
    ];
    for (pos, text) in &update_positions {
        report.check(
            &base_parser,
            Kind::Update,
            "positions: PREFIX-before-BASE [update]",
            pos,
            text,
        );
    }

    let mut by_family: BTreeMap<&str, Vec<&Failure>> = BTreeMap::new();
    for f in &report.failures {
        by_family.entry(f.family.as_str()).or_default().push(f);
    }
    let mut summary = String::new();
    let _ = writeln!(
        summary,
        "external_base={external_base:?}, generated={}, accepted={}, failed={}, distinct_families={}",
        report.generated,
        report.accepted,
        report.failures.len(),
        by_family.len()
    );
    for (family, items) in by_family.iter().take(12) {
        let _ = writeln!(
            summary,
            "\n=== FAMILY ({} cases): {family} ===",
            items.len()
        );
        for item in items.iter().take(2) {
            let _ = writeln!(summary, "  shape: {}", item.shape);
            let _ = writeln!(summary, "    input:  {}", item.input);
            let _ = writeln!(summary, "    print1: {}", item.first_printed);
            if let Some(err) = &item.second_err {
                let _ = writeln!(summary, "    parse2: ERR {err}");
            } else {
                let _ = writeln!(summary, "    print2: {}", item.second_printed);
                let _ = writeln!(summary, "    ast_differs: {}", item.ast_differs);
            }
        }
    }
    assert!(
        report.unexpected_errors.is_empty(),
        "external_base={external_base:?}: {} unexpected first-parse error(s) (first 10):\n{}",
        report.unexpected_errors.len(),
        report
            .unexpected_errors
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert_eq!(
        report.accepted, expected_accepted,
        "external_base={external_base:?}: accepted count changed (generated={}, accepted={}, rejected_no_base={})",
        report.generated, report.accepted, report.rejected_no_base
    );
    assert_eq!(
        report.accepted + report.rejected_no_base,
        report.generated,
        "external_base={external_base:?}: every generated case must be accepted or refused for lacking a base"
    );
    assert!(
        report.failures.is_empty(),
        "{} of {} accepted cases differed on round trip ({} families):\n{summary}",
        report.failures.len(),
        report.accepted,
        by_family.len()
    );
}

fn subject_of(query: &Query) -> &NamedNode {
    let GraphPattern::Project { inner, .. } = query.pattern() else {
        panic!("expected Project: {query:?}");
    };
    let GraphPattern::Bgp { patterns } = inner.as_ref() else {
        panic!("expected Bgp: {inner:?}");
    };
    let TermPattern::NamedNode(node) = &patterns[0].subject else {
        panic!("expected NamedNode subject: {:?}", patterns[0]);
    };
    node
}

fn predicate_of(query: &Query) -> &NamedNode {
    let GraphPattern::Project { inner, .. } = query.pattern() else {
        panic!("expected Project: {query:?}");
    };
    let GraphPattern::Bgp { patterns } = inner.as_ref() else {
        panic!("expected Bgp: {inner:?}");
    };
    let NamedNodePattern::NamedNode(node) = &patterns[0].predicate else {
        panic!("expected NamedNode predicate: {:?}", patterns[0]);
    };
    node
}

#[test]
fn an_iri_with_a_scheme_is_kept_as_written_under_base() {
    let plain = SparqlParser::new();
    let with_base = SparqlParser::new()
        .with_base_iri("http://b.example/x/y/")
        .unwrap();

    // Full IRIs with a scheme keep their path segments with or without a base.
    for iri in [
        "http://e.example/a/./b/../c",
        "http:./a",
        "a:/..//b",
        "a+b-c.1:x/./y",
        "eXAMPLE://a/./b/../b/%63/%7bfoo%7d#xyz",
    ] {
        let no_base = plain
            .parse_query(&format!(
                "SELECT * WHERE {{ <{iri}> <http://e.example/p> ?o }}"
            ))
            .unwrap();
        let inline_base = plain
            .parse_query(&format!(
                "BASE <http://b.example/x/y/> SELECT * WHERE {{ <{iri}> <http://e.example/p> ?o }}"
            ))
            .unwrap();
        let ext_base = with_base
            .parse_query(&format!(
                "SELECT * WHERE {{ <{iri}> <http://e.example/p> ?o }}"
            ))
            .unwrap();
        assert_eq!(subject_of(&no_base).as_str(), iri);
        assert_eq!(subject_of(&inline_base).as_str(), iri);
        assert_eq!(subject_of(&ext_base).as_str(), iri);

        // Printing without a BASE and re-parsing under an external base keeps the same IRIs.
        let reparsed = with_base.parse_query(&no_base.to_string()).unwrap();
        assert_eq!(subject_of(&reparsed).as_str(), iri);
    }

    // Absolute PREFIX yields the same IRI regardless of declaration order relative to BASE.
    let expected = "http://p.example/./a/x";
    let q_no_base = plain
        .parse_query(
            "PREFIX : <http://p.example/./a/> SELECT * WHERE { :x <http://e.example/p> ?o }",
        )
        .unwrap();
    let q_prefix_first = plain
        .parse_query(
            "PREFIX : <http://p.example/./a/> BASE <http://b.example/x/y/> SELECT * WHERE { :x <http://e.example/p> ?o }",
        )
        .unwrap();
    let q_base_first = plain
        .parse_query(
            "BASE <http://b.example/x/y/> PREFIX : <http://p.example/./a/> SELECT * WHERE { :x <http://e.example/p> ?o }",
        )
        .unwrap();
    let q_with_prefix = with_base
        .clone()
        .with_prefix("", "http://p.example/./a/")
        .unwrap()
        .parse_query("SELECT * WHERE { :x <http://e.example/p> ?o }")
        .unwrap();
    for q in [&q_no_base, &q_prefix_first, &q_base_first, &q_with_prefix] {
        assert_eq!(subject_of(q).as_str(), expected);
    }

    // Prefixed names with escaped dots/slashes stay literal concatenation under BASE.
    for (local, want) in [
        (r":\.", "http://p.example/a/b/."),
        (r":\.\.", "http://p.example/a/b/.."),
        (r":m\/\.\/n", "http://p.example/a/b/m/./n"),
        (r":m\/\.\.\/n", "http://p.example/a/b/m/../n"),
    ] {
        let q = plain
            .parse_query(&format!(
                "BASE <http://b.example/x/y/> PREFIX : <http://p.example/a/b/> SELECT * WHERE {{ {local} <http://e.example/p> ?o }}"
            ))
            .unwrap();
        assert_eq!(subject_of(&q).as_str(), want);
        let again = plain.parse_query(&q.to_string()).unwrap();
        assert_eq!(again, q);
    }

    // Relative references still resolve against BASE with dot segments removed (RFC 3986 §5.2),
    // including a colon that appears after a slash rather than as a scheme delimiter.
    let rel = plain
        .parse_query("BASE <http://b.example/x/y/> SELECT * WHERE { <../z/./w> <foo/bar:baz> ?o }")
        .unwrap();
    assert_eq!(subject_of(&rel).as_str(), "http://b.example/x/z/w");
    assert_eq!(
        predicate_of(&rel).as_str(),
        "http://b.example/x/y/foo/bar:baz"
    );
    let rel_frag = plain
        .parse_query("BASE <http://b.example/x/y/> SELECT * WHERE { <#> <http://e.example/p> ?o }")
        .unwrap();
    assert_eq!(subject_of(&rel_frag).as_str(), "http://b.example/x/y/#");

    // Relative reference without a base is rejected; invalid IRIs with a scheme keep their errors.
    let err_no_base = plain
        .parse_query("SELECT * WHERE { <rel/path> <http://e.example/p> ?o }")
        .unwrap_err();
    assert!(
        err_no_base.message().contains("no base IRI"),
        "{err_no_base}"
    );
    let err_bad_abs = with_base
        .parse_query("SELECT * WHERE { <http://a##b> <http://e.example/p> ?o }")
        .unwrap_err();
    assert!(
        err_bad_abs.message().contains("an invalid IRI"),
        "{err_bad_abs}"
    );
    let err_bad_scheme = with_base
        .parse_query("SELECT * WHERE { <1:bad> <http://e.example/p> ?o }")
        .unwrap_err();
    assert!(
        err_bad_scheme.message().contains("an invalid IRI"),
        "{err_bad_scheme}"
    );

    // Same for updates.
    let u = plain
        .parse_update(
            "PREFIX : <http://p.example/./a/> BASE <http://b.example/x/y/> INSERT DATA { :x <http://e.example/p> <../z> }",
        )
        .unwrap();
    let u_again: Update = plain.parse_update(&u.to_string()).unwrap();
    assert_eq!(u_again, u);
}

#[test]
fn parsed_and_printed_sparql_keeps_the_same_iris() {
    run_family_check(None, 76_882);
}

#[test]
fn parsed_and_printed_sparql_keeps_the_same_iris_under_an_external_base() {
    run_family_check(Some("http://external.example/doc/"), 90_434);
}
