//! [`RdfParser::repairing`]: a language string without its language tag, no literal (RDF 1.2
//! Concepts §3.3), is read as the plain string and reported; without it, it is refused.
#![allow(clippy::disallowed_methods)] // what an earlier version wrote

use std::sync::{Arc, Mutex};

use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term, Triple};
use nrese_rdf_io::{RdfFormat, RdfParseError, RdfParser, RdfSerializer};

fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{name}"))
}

/// A statement before one with `object`, and one after it, all of one subject.
fn quads(object: Term) -> [Quad; 3] {
    [
        ("p1", Literal::new_simple_literal("before").into()),
        ("p2", object),
        ("p3", iri("after").into()),
    ]
    .map(|(property, object)| Quad::new(iri("s"), iri(property), object, GraphName::DefaultGraph))
}

fn written(format: RdfFormat, quads: &[Quad]) -> Vec<u8> {
    let mut writer = RdfSerializer::from_format(format).for_writer(Vec::new());
    for quad in quads {
        writer.serialize_quad(quad).expect("written");
    }
    writer.finish().expect("finished")
}

/// Spec: in every format each statement comes out in its place, the literal as a plain string,
/// and the report has that statement alone, as it was read, with the byte it ends at (none in
/// JSON-LD). A document without such a literal is read as without the option, and
/// nothing is reported.
#[test]
fn every_format_gives_the_plain_string_and_reports_the_statement() {
    let untagged: [Term; 2] = [rdf::LANG_STRING, rdf::DIR_LANG_STRING].map(|datatype| {
        Literal::new_typed_literal("x", Datatype::stored(datatype.into_owned())).into()
    });
    let plain: Term = Literal::new_simple_literal("x").into();
    let tagged: Term = Literal::new_language_tagged_literal("x", "en")
        .unwrap()
        .into();
    for format in RdfFormat::ALL {
        for object in untagged.iter().chain([&tagged]) {
            let (was, now) = (quads(object.clone()), quads(plain.clone()));
            let broken = untagged.contains(object);
            let reported = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&reported);
            let document = written(format, &was);
            let read: Result<Vec<Quad>, RdfParseError> = RdfParser::from_format(format)
                .repairing(move |start, end| sink.lock().unwrap().push((start, end)))
                .for_slice(&document)
                .collect();
            let expected = if broken { &now } else { &was };
            assert_eq!(read.unwrap(), expected, "{format}: {object}");
            let reported = reported.lock().unwrap();
            let [(start, end)] = reported.as_slice() else {
                assert!(!broken && reported.is_empty(), "{format}: {reported:?}");
                continue;
            };
            assert!(broken, "{format}: {start}");
            assert_eq!(*start, was[1].to_string(), "{format}");
            assert_eq!(end.is_none(), format == RdfFormat::JsonLd, "{format}");
            let Some(end) = *end else { continue };
            let read = &document[..end as usize];
            let holds = |text: &str| read.windows(text.len()).any(|w| w == text.as_bytes());
            assert!(holds("before") && holds("angString"), "{format}: {end}");
            // These writers put a subject's statements into one.
            let one = matches!(format, RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::N3);
            assert_eq!(holds("after"), one, "{format}: {end}");
            if !matches!(format, RdfFormat::RdfXml | RdfFormat::BinaryRdf) {
                assert!(read.ends_with(b"."), "{format}: {end}");
            }
        }
    }
}

/// Spec: without the option every format refuses the literal, and the error says that this is
/// why; another syntax error doesn't.
#[test]
fn a_refusal_says_that_the_language_tag_is_missing() {
    let refusal = |format: RdfFormat, document: &[u8]| {
        let read = RdfParser::from_format(format).for_slice(document);
        match read.map(Result::err).find_map(|error| error) {
            Some(RdfParseError::Syntax(error)) => error,
            other => panic!("{format}: {other:?}"),
        }
    };
    for format in RdfFormat::ALL {
        for datatype in [rdf::LANG_STRING, rdf::DIR_LANG_STRING] {
            let literal = Literal::new_typed_literal("x", Datatype::stored(datatype.into_owned()));
            let error = refusal(format, &written(format, &quads(literal.into())));
            assert!(error.is_untagged_language_string(), "{format}: {error}");
        }
        let error = refusal(format, b"<not a document");
        assert!(!error.is_untagged_language_string(), "{format}: {error}");
    }
}

/// Spec: the byte is the document's, whatever ends its lines and with a byte order mark (which
/// Turtle allows), from a slice and a reader alike.
#[test]
fn the_byte_counts_every_byte_of_the_document() {
    let bad = format!("<urn:s> <urn:p> \"x\"^^{} .", rdf::LANG_STRING);
    for (format, mark) in [(RdfFormat::NQuads, ""), (RdfFormat::Turtle, "\u{FEFF}")] {
        for line_end in ["\n", "\r\n", "\r"] {
            let before = format!("{mark}# header{line_end}{bad}");
            let document = format!("{before}{line_end}<urn:s> <urn:p> \"y\" .{line_end}");
            let ends = Arc::new(Mutex::new(Vec::new()));
            let parser = || {
                let sink = Arc::clone(&ends);
                RdfParser::from_format(format)
                    .repairing(move |_, end| sink.lock().unwrap().push(end))
            };
            assert_eq!(parser().for_slice(document.as_bytes()).count(), 2);
            assert_eq!(parser().for_reader(document.as_bytes()).count(), 2);
            let end = Some(before.len() as u64);
            assert_eq!(*ends.lock().unwrap(), [end, end], "{format} {line_end:?}");
        }
    }
}

/// Spec: so it is in RDF/XML, whose XML reader leaves the mark out.
#[test]
fn a_byte_order_mark_counts_in_rdf_xml() {
    let document = format!(
        "\u{FEFF}<r:RDF xmlns:r=\"{}\" xmlns:e=\"urn:e:\"><r:Description r:about=\"urn:s\">\
         <e:p r:datatype=\"{}\">x</e:p><e:q>y</e:q></r:Description></r:RDF>",
        rdf::NAMESPACE,
        rdf::LANG_STRING.as_str()
    );
    let ends = Arc::new(Mutex::new(Vec::new()));
    let parser = || {
        let sink = Arc::clone(&ends);
        RdfParser::from_format(RdfFormat::RdfXml)
            .repairing(move |_, end| sink.lock().unwrap().push(end))
    };
    assert_eq!(parser().for_slice(document.as_bytes()).count(), 2);
    assert_eq!(parser().for_reader(document.as_bytes()).count(), 2);
    let end = document
        .find("</e:p>")
        .map(|at| (at + "</e:p>".len()) as u64);
    assert_eq!(*ends.lock().unwrap(), [end, end]);
}

/// Spec: the report shows the literal with its datatype whatever the statement's size: each
/// term is cut after 100 characters, and what is around the literal is left out.
#[test]
fn a_report_is_short_and_shows_the_literal() {
    let datatype = || Datatype::stored(rdf::LANG_STRING.into_owned());
    let long = NamedNode::new_unchecked(format!("urn:{}", "s".repeat(500)));
    let text = Literal::new_typed_literal("ä\n".repeat(5000), datatype());
    let short = Literal::new_typed_literal("x", datatype());
    let inner = Triple::new(long.clone(), long.clone(), short);
    let quads = [
        Quad::new(long, iri("p"), text, iri("graph")),
        Quad::new(iri("s"), iri("p"), inner, GraphName::DefaultGraph),
    ];
    let starts = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&starts);
    let parser = RdfParser::from_format(RdfFormat::NQuads)
        .repairing(move |start, _| sink.lock().unwrap().push(start));
    let document = written(RdfFormat::NQuads, &quads);
    assert_eq!(parser.for_slice(&document).count(), 2);
    let (cut, cut_text) = ("s".repeat(95), r"ä\n".repeat(50));
    let expected = [
        format!(
            "<urn:{cut} {} \"{cut_text}\"^^{}",
            iri("p"),
            rdf::LANG_STRING
        ),
        format!("{} {} … \"x\"^^{}", iri("s"), iri("p"), rdf::LANG_STRING),
    ];
    assert_eq!(*starts.lock().unwrap(), expected);
}

/// Spec: a recovering JSON-LD parser without the option skips an element with such a literal as it
/// skips one it can't expand: in either order, each error has its own element's text and place,
/// and the elements around them are read.
#[test]
fn each_skipped_array_element_comes_with_its_own_text() {
    let untagged = format!(
        r#"{{"@id": "urn:u", "urn:p": {{"@value": "x", "@type": "{}"}}}}"#,
        rdf::LANG_STRING.as_str()
    );
    let unexpanded = r#"{"@id": "urn:t", "@type": 5}"#;
    let good = |name: &str| format!(r#"{{"@id": "urn:{name}", "urn:p": "{name}"}}"#);
    for skipped in [[untagged.as_str(), unexpanded], [unexpanded, &untagged]] {
        let [first, second] = skipped;
        let document = format!("[{}, {first},{}, {second} ]", good("a"), good("b"));
        let parser = RdfParser::from_format(RdfFormat::JsonLd).recovering();
        let (mut read, mut texts) = (0, Vec::new());
        for quad in parser.for_slice(document.as_bytes()) {
            match quad {
                Ok(_) => read += 1,
                Err(RdfParseError::Syntax(error)) => {
                    let span = &error.statement().expect("its text").span;
                    let span = span.start.offset as usize..span.end.offset as usize;
                    texts.push(document[span].to_owned());
                }
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!((read, texts), (2, skipped.map(str::to_owned).to_vec()));
    }
}

/// Spec: the literal is found inside triple terms.
#[test]
fn a_literal_inside_a_triple_term_is_repaired() {
    let nested = |object: Literal| -> Term {
        let inner = Triple::new(iri("a"), iri("b"), object);
        Triple::new(iri("c"), iri("d"), inner).into()
    };
    let datatype = Datatype::stored(rdf::LANG_STRING.into_owned());
    let was = quads(nested(Literal::new_typed_literal("x", datatype)));
    let now = quads(nested(Literal::new_simple_literal("x")));
    for format in [RdfFormat::NQuads, RdfFormat::TriG, RdfFormat::BinaryRdf] {
        let read: Result<Vec<Quad>, RdfParseError> = RdfParser::from_format(format)
            .repairing(|_, _| ())
            .for_slice(&written(format, &was))
            .collect();
        assert_eq!(read.unwrap(), now, "{format}");
    }
}

/// Spec: read in chunks too, the byte is the document's, and every statement comes out in its
/// place.
#[test]
fn a_chunks_byte_is_the_documents() {
    let bad = format!("<urn:s> <urn:p> \"x\"^^{} .\n", rdf::LANG_STRING);
    let good = "<urn:s> <urn:p> \"a\" .\n";
    for (format, lead) in [(RdfFormat::NTriples, ""), (RdfFormat::Turtle, "\n")] {
        let document = format!("{lead}{}{bad}{}", good.repeat(400), good.repeat(99));
        let ends = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&ends);
        let chunks = RdfParser::from_format(format)
            .repairing(move |_, end| sink.lock().unwrap().push(end))
            .split_slice_for_parallel_parsing(document.as_bytes(), 4)
            .unwrap();
        assert!(chunks.len() > 1, "{format}");
        let read: Result<Vec<Quad>, RdfParseError> = chunks.into_iter().flatten().collect();
        let values: Vec<String> = read
            .unwrap()
            .iter()
            .map(|quad| quad.object.to_string())
            .collect();
        let mut expected = vec!["\"a\""; 500];
        expected[400] = "\"x\"";
        assert_eq!(values, expected, "{format}");
        let end = (lead.len() + 400 * good.len() + bad.len() - 1) as u64;
        assert_eq!(*ends.lock().unwrap(), [Some(end)], "{format}");
    }
}
