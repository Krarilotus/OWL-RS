//! Turtle and TriG beyond the W3C suites: input from readers, limits, errors, settings, and
//! the writer's output.

use std::collections::BTreeSet;
use std::io::Read;

use nrese_rdf::{Dataset, Quad};
use nrese_rdf_io::{RdfFormat, RdfParseError, RdfParser, RdfSerializer};

fn parse(format: RdfFormat, text: &str) -> Result<Vec<Quad>, RdfParseError> {
    RdfParser::from_format(format)
        .for_slice(text.as_bytes())
        .collect()
}

/// A reader that gives one byte per call.
pub struct Trickle<'a>(pub &'a [u8]);

impl Read for Trickle<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        match self.0.split_first() {
            Some((&b, rest)) if !out.is_empty() => {
                out[0] = b;
                self.0 = rest;
                Ok(1)
            }
            _ => Ok(0),
        }
    }
}

#[test]
fn deep_nesting_is_an_error_not_a_crash() {
    let depth = 100_000;
    let text = format!(
        "<http://e/s> <http://e/p> {}<http://e/o>{} .",
        "( ".repeat(depth),
        " )".repeat(depth)
    );
    let error = parse(RdfFormat::Turtle, &text).unwrap_err().to_string();
    assert!(error.contains("nesting deeper than 128"), "{error}");
    let brackets = format!(
        "<http://e/s> <http://e/p> {}<http://e/o>{} .",
        "[ <http://e/q> ".repeat(depth),
        " ]".repeat(depth)
    );
    assert!(parse(RdfFormat::Turtle, &brackets).is_err());
    // Within the limit, and with a higher one.
    let fine = format!(
        "<http://e/s> <http://e/p> {}<http://e/o>{} .",
        "( ".repeat(100),
        " )".repeat(100)
    );
    assert!(parse(RdfFormat::Turtle, &fine).is_ok());
    // A higher limit, on a thread with a stack to match.
    let deeper = format!(
        "<http://e/s> <http://e/p> {}<http://e/o>{} .",
        "( ".repeat(1000),
        " )".repeat(1000)
    );
    let parsed = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || {
            RdfParser::from_format(RdfFormat::Turtle)
                .with_max_nesting(2000)
                .for_slice(deeper.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map(|quads| quads.len())
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(parsed.unwrap(), 1 + 2 * 1000);
}

#[test]
fn errors_say_what_and_where() {
    let text = "@prefix ex: <http://e/> .\n\nex:s ex:p\n  other:o .\n";
    let RdfParseError::Syntax(error) = parse(RdfFormat::Turtle, text).unwrap_err() else {
        panic!("a syntax error")
    };
    assert!(error.message().contains("'other:'"), "{error}");
    let at = error.location().start;
    assert_eq!((at.line, at.column), (3, 2), "{error}");
    assert_eq!(at.offset as usize, text.find("other").unwrap());
    // The statements before the error come out first.
    let mut parser = RdfParser::from_format(RdfFormat::Turtle)
        .for_slice(b"<http://e/s> <http://e/p> 1 . <http://e/s> <http://e/p> ? .");
    assert!(parser.next().unwrap().is_ok());
    assert!(parser.next().unwrap().is_err());
    assert!(parser.next().is_none());
}

#[test]
fn relative_iris_need_a_base() {
    let text = "<s> <p> <../o> .";
    assert!(parse(RdfFormat::Turtle, text).is_err());
    let quads: Vec<Quad> = RdfParser::from_format(RdfFormat::Turtle)
        .with_base_iri("http://e/a/b")
        .unwrap()
        .for_slice(text.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        quads[0].to_string(),
        "<http://e/a/s> <http://e/a/p> <http://e/o>"
    );
    // @base changes it midway, relative to the one before.
    let quads = parse(
        RdfFormat::Turtle,
        "@base <http://e/x/> . <s> <p> <o> . @base <../y/> . <s> <p> <o> .",
    )
    .unwrap();
    assert_eq!(quads[1].subject.to_string(), "<http://e/y/s>");
    // Unchecked keeps it as written.
    let unchecked = RdfParser::from_format(RdfFormat::Turtle)
        .unchecked()
        .for_slice(text.as_bytes())
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(unchecked.object.to_string(), "<../o>");
}

#[test]
fn renamed_blank_nodes_stay_consistent() {
    let text = "_:a <http://e/p> _:b . _:b <http://e/p> _:a . [] <http://e/p> _:a .";
    let quads: Vec<Quad> = RdfParser::from_format(RdfFormat::Turtle)
        .rename_blank_nodes()
        .for_slice(text.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    // _:a is the subject of the first, the object of the second and third.
    assert_eq!(
        nrese_rdf::Term::from(quads[0].subject.clone()),
        quads[1].object
    );
    assert_eq!(quads[1].object, quads[2].object);
    assert!(!quads[0].subject.to_string().contains("_:a"));
}

#[test]
fn trig_graphs_and_the_default_graph() {
    let text = r#"
        @prefix ex: <http://e/> .
        ex:s ex:p ex:o .
        ex:g { ex:s ex:p ex:o1 . ex:s ex:p ex:o2 }
        GRAPH _:b { ex:s ex:p "x" . }
        { ex:s ex:p ex:o3 }
        [] { ex:s ex:p ex:o4 }
    "#;
    let quads = parse(RdfFormat::TriG, text).unwrap();
    let graphs: Vec<String> = quads.iter().map(|q| q.graph_name.to_string()).collect();
    assert_eq!(graphs[0], "DEFAULT");
    assert_eq!(graphs[1], "<http://e/g>");
    assert_eq!(graphs[2], "<http://e/g>");
    assert!(graphs[3].starts_with("_:"));
    assert_eq!(graphs[4], "DEFAULT");
    assert!(graphs[5].starts_with("_:") && graphs[5] != graphs[3]);
    // Graphs are TriG, not Turtle.
    assert!(
        parse(
            RdfFormat::Turtle,
            "<http://e/g> { <http://e/s> <http://e/p> <http://e/o> }"
        )
        .is_err()
    );
}

#[test]
fn the_writer_groups_and_abbreviates() {
    let text = r#"@prefix ex: <http://e/> .
        ex:s a ex:C ; ex:p 1, 2.5, 1e3, true, "x"@en, "y"^^ex:dt, "01"^^<http://www.w3.org/2001/XMLSchema#integer> ; ex:q ex:o .
        ex:t ex:p "z" .
    "#;
    let quads = parse(RdfFormat::Turtle, text).unwrap();
    let mut writer = RdfSerializer::from_format(RdfFormat::Turtle)
        .with_prefix("ex", "http://e/")
        .unwrap()
        .for_writer(Vec::new());
    for quad in &quads {
        writer.serialize_quad(quad).unwrap();
    }
    let written = String::from_utf8(writer.finish().unwrap()).unwrap();
    let expected = "@prefix ex: <http://e/> .\n\nex:s a ex:C ;\n\tex:p 1 ,\n\t\t2.5 ,\n\t\t1e3 ,\n\t\ttrue ,\n\t\t\"x\"@en ,\n\t\t\"y\"^^ex:dt ,\n\t\t01 ;\n\tex:q ex:o .\nex:t ex:p \"z\" .\n";
    assert_eq!(written, expected);
    // And it reads back the same.
    let back: BTreeSet<Quad> = parse(RdfFormat::Turtle, &written)
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(back, quads.iter().cloned().collect());
    // Named graphs: TriG yes, Turtle no.
    let trig = parse(
        RdfFormat::TriG,
        "<http://e/g> { <http://e/s> <http://e/p> <http://e/o> }",
    )
    .unwrap();
    let mut turtle = RdfSerializer::from_format(RdfFormat::Turtle).for_writer(Vec::new());
    assert!(turtle.serialize_quad(&trig[0]).is_err());
    let mut writer = RdfSerializer::from_format(RdfFormat::TriG).for_writer(Vec::new());
    writer.serialize_quad(&trig[0]).unwrap();
    let written = String::from_utf8(writer.finish().unwrap()).unwrap();
    assert_eq!(
        written,
        "<http://e/g> {\n\t<http://e/s> <http://e/p> <http://e/o> .\n}\n"
    );
    assert!(
        RdfSerializer::from_format(RdfFormat::Turtle)
            .with_prefix("bad name", "http://e/")
            .is_err()
    );
    assert!(
        RdfSerializer::from_format(RdfFormat::Turtle)
            .with_prefix("ex", "relative")
            .is_err()
    );
}

#[test]
fn large_documents_through_a_reader_equal_the_slice() {
    // Long strings and many statements across many buffer refills.
    let mut text = String::from("@prefix ex: <http://e/> .\n");
    for i in 0..5000 {
        text.push_str(&format!(
            "ex:s{i} ex:p \"\"\"{}\"\"\" ; ex:q [ ex:r ( {i} {} ) ] .\n",
            "long text ".repeat(i % 50),
            i + 1
        ));
    }
    let from_slice: Dataset = parse(RdfFormat::Turtle, &text)
        .unwrap()
        .into_iter()
        .collect();
    let from_reader: Dataset = RdfParser::from_format(RdfFormat::Turtle)
        .for_reader(text.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let (mut a, mut b) = (from_slice, from_reader);
    a.canonicalize();
    b.canonicalize();
    assert_eq!(a, b);
    assert_eq!(a.len(), 5000 * 7);
}

/// Turtle and TriG cut for parallel parsing give what one parser gives, whatever the
/// number of parts: directives in the middle (a prefix redefined), strings that look like
/// Turtle, comments, lists, nested blank nodes, graph blocks.
#[test]
fn parallel_parsing_is_exact() {
    let mut turtle = String::from("@prefix ex: <http://a/> .\n");
    let mut trig = String::from("PREFIX ex: <http://a/>\n");
    for i in 0..400 {
        if i == 200 {
            // From here on, ex: is another namespace.
            turtle.push_str("@prefix ex: <http://b/> .\n# ex:fake ex:p ex:o .\n");
            trig.push_str("PREFIX ex:<http://b/>\n");
        }
        turtle.push_str(&format!(
            "ex:s{i} ex:p \"a . b\" , '''x .\nex:not ex:a ex:triple .''' ; ex:q ( 1 2.5 [ ex:r ex:t{i} ] ) .\n"
        ));
        trig.push_str(&format!(
            "ex:g{i} {{ ex:s{i} ex:p \"}} . {{\" . _:b{i} ex:q ex:o{i} . }}\n"
        ));
    }
    for (format, text) in [(RdfFormat::Turtle, &turtle), (RdfFormat::TriG, &trig)] {
        let sequential: BTreeSet<Quad> = parse(format, text).unwrap().into_iter().collect();
        assert!(
            sequential
                .iter()
                .any(|q| q.subject.to_string() == "<http://b/s399>")
        );
        let canonical = |quads: BTreeSet<Quad>| {
            let mut dataset: Dataset = quads.into_iter().collect();
            dataset.canonicalize();
            dataset
        };
        let expected = canonical(sequential);
        for parts in 2..30 {
            let parsers = RdfParser::from_format(format)
                .split_slice_for_parallel_parsing(text.as_bytes(), parts)
                .unwrap();
            assert!(parsers.len() > 1, "{format} wasn't cut into {parts}");
            let quads: BTreeSet<Quad> = parsers.into_iter().flatten().map(|q| q.unwrap()).collect();
            assert_eq!(canonical(quads), expected, "{format} in {parts} parts");
        }
        // The same through a file.
        let path = std::env::temp_dir().join(format!(
            "nrese-rdf-io-split-{}.{}",
            std::process::id(),
            format.file_extension()
        ));
        std::fs::write(&path, text).unwrap();
        for parts in [2, 5, 17] {
            let parsers = RdfParser::from_format(format)
                .split_file_for_parallel_parsing(&path, parts)
                .unwrap();
            let quads: BTreeSet<Quad> = parsers.into_iter().flatten().map(|q| q.unwrap()).collect();
            assert_eq!(canonical(quads), expected, "{format} file in {parts} parts");
        }
        std::fs::remove_file(&path).unwrap();
    }
}

/// A document that starts with RDF 1.2's `VERSION "1.2"` parses in parallel: each chunk
/// gets the prefixes declared after it (the skim took the version for a statement and
/// lost the next directive, so later chunks didn't know `prov:`; found loading a
/// provenance-rich RDF 1.2 graph).
#[test]
fn a_versioned_document_parses_in_parallel() {
    let mut text = String::from(
        "VERSION \"1.2\"\n@prefix prov: <http://www.w3.org/ns/prov#> .\n@prefix ex: <http://e/> .\n",
    );
    for i in 0..400 {
        text.push_str(&format!("ex:s{i} prov:wasGeneratedBy ex:run{i} .\n"));
    }
    let sequential: BTreeSet<Quad> = parse(RdfFormat::Turtle, &text)
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(sequential.len(), 400);
    for parts in [2, 4, 9] {
        let parsers = RdfParser::from_format(RdfFormat::Turtle)
            .split_slice_for_parallel_parsing(text.as_bytes(), parts)
            .unwrap();
        assert!(parsers.len() > 1);
        let quads: BTreeSet<Quad> = parsers.into_iter().flatten().map(|q| q.unwrap()).collect();
        assert_eq!(quads, sequential, "in {parts} parts");
    }
}

/// Recovering: a statement with a syntax error is reported and skipped up to its `.` (or
/// the `}` ending its TriG block), and parsing goes on; without, it stops there. (`ex:b`'s
/// statement held a quote never closed; the document now ends inside that string, which ends
/// it, as in `reader_contract_tests::recovery_resumes_after_the_failing_statements_own_end`.)
#[test]
fn recovering_parsers_skip_bad_statements_and_go_on() {
    let turtle = "@prefix ex: <http://example.com/> .\n\
                  ex:a ex:p 1 .\n\
                  ex:b ex:p [ ex:q ; ex:r ( 1 2 ] .\n\
                  ex:c ex:p 3 .\n\
                  ex:d ex:p ex:e ex:f .\n\
                  ex:g ex:p 7 .\n";
    let results: Vec<_> = RdfParser::from_format(RdfFormat::Turtle)
        .recovering()
        .for_slice(turtle.as_bytes())
        .collect();
    let subjects: Vec<String> = results
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .map(|q| q.subject.to_string())
        .collect();
    assert_eq!(
        subjects,
        [
            "<http://example.com/a>",
            "<http://example.com/c>",
            "<http://example.com/g>"
        ]
    );
    assert_eq!(
        results.iter().filter(|r| r.is_err()).count(),
        2,
        "{results:?}"
    );
    // Without recovery: nothing after the first error.
    let strict: Vec<_> = RdfParser::from_format(RdfFormat::Turtle)
        .for_slice(turtle.as_bytes())
        .collect();
    assert_eq!(strict.iter().filter(|r| r.is_err()).count(), 1);
    assert!(
        strict
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .all(|q| !q.subject.to_string().contains("example.com/c")),
        "{strict:?}"
    );

    // One term too many in a block: the statement goes, the block still ends at its `}`.
    let trig = "<http://example.com/g> { <http://example.com/a> <http://example.com/p> 1 . \
                <http://example.com/b> <http://example.com/p> <http://example.com/x> \
                <http://example.com/y> . }\n\
                <http://example.com/c> <http://example.com/p> 3 .\n";
    let results: Vec<_> = RdfParser::from_format(RdfFormat::TriG)
        .recovering()
        .for_slice(trig.as_bytes())
        .collect();
    let good: Vec<&Quad> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(good.len(), 2, "{results:?}");
    assert!(
        good[1].graph_name.is_default_graph(),
        "the block ended: {:?}",
        good[1]
    );
}

/// A syntax error names the statement it is in: its span in the document (the text a
/// quarantine keeps verbatim), the directives in effect and its TriG block, so that a fixed
/// copy reads on its own. In N-Triples the statement is its line, also in parallel chunks.
#[test]
fn an_error_names_its_statement_verbatim_with_what_reading_it_again_needs() {
    // Claros: one IRI with a `%` that starts no escape, among valid lines.
    let lines: Vec<String> = (0..50)
        .map(|i| match i {
            37 => "<http://example.com/s37> <http://example.com/p> <http://example.com/x?genre=%&a=1> .".to_owned(),
            _ => format!("<http://example.com/s{i}> <http://example.com/p> \"{i}\" ."),
        })
        .collect();
    let text = lines.join("\n") + "\n";
    let check = |results: Vec<Result<Quad, RdfParseError>>| {
        let errors: Vec<_> = results
            .iter()
            .filter_map(|r| match r {
                Err(RdfParseError::Syntax(error)) => Some(error.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{results:?}");
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 49);
        let statement = errors[0].statement().expect("the line");
        let span = &statement.span;
        assert_eq!((span.start.line, span.end.line), (37, 37));
        let verbatim = &text[span.start.offset as usize..span.end.offset as usize];
        assert_eq!(verbatim, lines[37]);
        assert!(statement.context.is_empty() && statement.graph.is_none());
    };
    check(
        RdfParser::from_format(RdfFormat::NTriples)
            .recovering()
            .for_slice(text.as_bytes())
            .collect(),
    );
    let parsers = RdfParser::from_format(RdfFormat::NTriples)
        .recovering()
        .split_slice_for_parallel_parsing(text.as_bytes(), 4)
        .unwrap();
    assert!(parsers.len() > 1);
    check(parsers.into_iter().flatten().collect());

    // Turtle: the statement up to its `.`, with the prefixes it needs.
    let turtle = "@prefix ex: <http://example.com/> .\n\
                  ex:a ex:p 1 .\n\
                  ex:b ex:p <http://example.com/x?genre=%&a=1> .\n\
                  ex:c ex:p 3 .\n";
    let results: Vec<_> = RdfParser::from_format(RdfFormat::Turtle)
        .recovering()
        .for_slice(turtle.as_bytes())
        .collect();
    let Some(Err(RdfParseError::Syntax(error))) = results.iter().find(|r| r.is_err()) else {
        panic!("{results:?}")
    };
    let statement = error.statement().expect("the statement");
    let span = &statement.span;
    assert_eq!(span.start.line, 2);
    let verbatim = &turtle[span.start.offset as usize..span.end.offset as usize];
    assert_eq!(verbatim, "ex:b ex:p <http://example.com/x?genre=%&a=1> .");
    assert!(
        statement
            .context
            .contains("@prefix ex: <http://example.com/> .")
    );
    // Fixed, with its context, it reads on its own.
    let fixed = format!("{}{}", statement.context, verbatim.replace("%&", "%25&"));
    let quads: Vec<Quad> = RdfParser::from_format(RdfFormat::Turtle)
        .for_slice(fixed.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1);
    assert_eq!(quads[0].subject.to_string(), "<http://example.com/b>");

    // TriG: the block's graph.
    let trig =
        "<http://example.com/g> { <http://example.com/a> <http://example.com/p> <bad iri> . }\n";
    let results: Vec<_> = RdfParser::from_format(RdfFormat::TriG)
        .recovering()
        .for_slice(trig.as_bytes())
        .collect();
    let Some(Err(RdfParseError::Syntax(error))) = results.iter().find(|r| r.is_err()) else {
        panic!("{results:?}")
    };
    assert_eq!(
        error.statement().and_then(|s| s.graph.as_deref()),
        Some("<http://example.com/g>")
    );
}

/// An error inside a token that spans lines (an IRI with a space and a line break) gets a
/// position, not a panic.
#[test]
fn an_error_inside_a_multi_line_token_has_a_position() {
    let text =
        "<http://example.com/a> <http://example.com/p> <oops . }\n<http://example.com/c> .\n";
    let error = parse(RdfFormat::Turtle, text).unwrap_err();
    assert!(error.to_string().contains("line"), "{error}");
}

/// Recovering, a read error behind a refused term comes after the term's error, which tells what was
/// read until there, and ends the document: in Turtle inside the statement, in RDF/XML inside the
/// element.
#[test]
fn a_read_error_behind_a_refused_term_is_the_next_error() {
    struct Breaks;
    impl Read for Breaks {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the disk is gone"))
        }
    }
    let xml = r#"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="urn:e:"><e:C r:about="bad iri"><e:p>1</e:p>"#;
    for (format, text) in [
        (RdfFormat::Turtle, "<urn:s> <urn:p> 1, <bad iri> ;"),
        (RdfFormat::RdfXml, xml),
    ] {
        let mut read = RdfParser::from_format(format)
            .recovering()
            .for_reader(text.as_bytes().chain(Breaks));
        match read.next() {
            Some(Err(RdfParseError::Syntax(error))) => {
                assert_eq!(error.statement().unwrap().lost, (2, true), "{format:?}");
            }
            other => panic!("{format:?}: {other:?}"),
        }
        assert!(
            matches!(read.next(), Some(Err(RdfParseError::Io(_)))),
            "{format:?}"
        );
        assert!(read.next().is_none(), "{format:?}");
    }
}

/// A reader that gives at most `.1` bytes per call.
struct Chunks<'a>(&'a [u8], usize);

impl Read for Chunks<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.len().min(self.1).min(out.len());
        out[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        Ok(n)
    }
}

/// Recovering, a malformed string is skipped to its closing quote only within
/// `MAX_STATEMENT_TEXT` bytes, counted from its opening quote through its closing one: at the
/// limit and below it, one error and parsing goes on; one byte past it, the error ends the
/// document, whatever the input already holds. For both quote characters, from a slice and
/// from readers giving chunks smaller than the parser's buffer, equal to it and larger than
/// the window. Short strings only (broken by a line end): a long string is lexed whole before
/// its escapes are read, so it reaches the search only when it is open at the input's end,
/// where the error ends the document at any length.
#[test]
fn a_malformed_string_is_skipped_within_the_window_only() {
    use nrese_rdf_io::MAX_STATEMENT_TEXT as MAX;
    let readers: [usize; 3] = [4096, 65_536, 3 << 20];
    for format in [RdfFormat::Turtle, RdfFormat::TriG] {
        for (quote, bad) in [("\"", "\n"), ("'", "\n")] {
            for length in [MAX - 1, MAX, MAX + 1] {
                // The string from its opening quote through its closing one is `length` bytes;
                // nothing between it and the predicate, so the skip starts at its quote.
                let body = length - 2 * quote.len() - bad.len();
                let string = format!("{quote}{bad}{}{quote}", "x".repeat(body));
                assert_eq!(string.len(), length);
                let text = format!(
                    "<urn:a> <urn:p> <urn:o> .\n<urn:s> <urn:p>{string} .\n<urn:b> <urn:p> <urn:o> .\n"
                );
                let within = length <= MAX;
                let parser = RdfParser::from_format(format).recovering();
                let mut inputs: Vec<(String, Vec<Result<Quad, RdfParseError>>)> = vec![(
                    "slice".into(),
                    parser.clone().for_slice(text.as_bytes()).collect(),
                )];
                for chunk in readers {
                    let reader = Chunks(text.as_bytes(), chunk);
                    let results = parser.clone().for_reader(reader).collect();
                    inputs.push((format!("chunks of {chunk}"), results));
                }
                for (input, results) in inputs {
                    let row = format!("{format:?} {quote:?} {length} ({input})");
                    let shape: Vec<&str> = results
                        .iter()
                        .map(|r| match r {
                            Ok(_) => "Ok",
                            Err(e) if e.ends_document() => "Err ending",
                            Err(_) => "Err",
                        })
                        .collect();
                    let expected: &[&str] = match within {
                        true => &["Ok", "Err", "Ok"],
                        false => &["Ok", "Err ending"],
                    };
                    assert_eq!(shape, expected, "{row}");
                }
            }
        }
    }
}

/// A triple term written `depth` levels deep, around `<http://e/o>`.
fn written(depth: usize) -> String {
    let mut text = "<<( <http://e/a> <http://e/b> ".repeat(depth);
    text.push_str("<http://e/o>");
    text.push_str(&" )>>".repeat(depth));
    text
}

/// The depths of the terms that `text`'s `rdf:reifies` statements reify.
fn reified_depths(format: RdfFormat, text: &str) -> Result<Vec<usize>, RdfParseError> {
    let reifies = nrese_rdf::vocab::rdf::REIFIES;
    Ok(parse(format, text)?
        .iter()
        .filter(|quad| quad.predicate.as_ref() == reifies)
        .map(|quad| nrese_rdf::triple_depth(quad.object.as_ref()))
        .collect())
}

/// Spec (the Turtle grammar's annotations; `RdfParser`'s docs): an annotation reifies its statement
/// with a triple term around the statement's object, a level deeper than that object. Around
/// an object written at the ceiling the reader passes that term on as it is, a level past the
/// ceiling, by either form of annotation, in Turtle and in TriG; a store refuses it at its
/// quad. A reified triple's own brackets count in the nesting written, so around the deepest
/// object they take its term is at the ceiling, and a level deeper is refused as too deep.
#[test]
fn a_term_an_annotation_builds_past_the_ceiling_is_passed_on_unchecked() {
    let ceiling = nrese_rdf::MAX_TRIPLE_TERM_DEPTH;
    let reified = |depth: usize| {
        format!(
            "<http://e/x> <http://e/q> << <http://e/s> <http://e/p> {} >> .",
            written(depth)
        )
    };
    for format in [RdfFormat::Turtle, RdfFormat::TriG] {
        for annotation in ["~ <http://e/r>", "{| <http://e/q> <http://e/v> |}"] {
            let text = format!(
                "<http://e/s> <http://e/p> {} {annotation} .",
                written(ceiling)
            );
            let depths = reified_depths(format, &text)
                .unwrap_or_else(|error| panic!("{format:?} {annotation}: {error}"));
            assert_eq!(depths, [ceiling + 1], "{format:?} {annotation}");
        }
        let depths = reified_depths(format, &reified(ceiling - 1))
            .unwrap_or_else(|error| panic!("{format:?} a reified triple: {error}"));
        assert_eq!(depths, [ceiling], "{format:?} a reified triple");
        let Err(RdfParseError::Syntax(error)) = parse(format, &reified(ceiling)) else {
            panic!("{format:?}: a reified triple past the nesting written was read")
        };
        let past = nrese_rdf::TermTooDeep {
            depth: ceiling + 1,
            limit: ceiling,
        };
        assert_eq!(error.term_too_deep(), Some(past), "{format:?}: {error}");
    }
}
