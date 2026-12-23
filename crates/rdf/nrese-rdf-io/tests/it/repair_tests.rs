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
/// and the report has that statement alone, as it was read, with the line or the byte it ends
/// at (none in JSON-LD). A document without such a literal is read as without the option, and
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
                .repairing(move |was, place| sink.lock().unwrap().push((was.clone(), place)))
                .for_slice(&document)
                .collect();
            let expected = if broken { &now } else { &was };
            assert_eq!(read.unwrap(), expected, "{format}: {object}");
            let reported = reported.lock().unwrap();
            let [(statement, place)] = reported.as_slice() else {
                assert!(!broken && reported.is_empty(), "{format}: {reported:?}");
                continue;
            };
            assert!(broken, "{format}: {statement}");
            assert_eq!(*statement, was[1], "{format}");
            let end = document.len() as u64;
            match (format, place) {
                (RdfFormat::NTriples | RdfFormat::NQuads, place) => {
                    assert_eq!(*place, Some(("line", 2)), "{format}");
                }
                (RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::N3, Some(("line", _)))
                | (RdfFormat::JsonLd, None) => {}
                (RdfFormat::RdfXml | RdfFormat::BinaryRdf, Some(("byte", at))) => {
                    let read = &document[..*at as usize];
                    let holds = |text: &str| read.windows(text.len()).any(|w| w == text.as_bytes());
                    assert!(
                        holds("before") && holds("angString"),
                        "{format}: {at} of {end}"
                    );
                    assert!(!holds("after"), "{format}: {at} of {end}");
                }
                other => panic!("{other:?}"),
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

/// Spec: a line is the document's, also where it is read in chunks, and the statements before and
/// after it stay in their chunks' order.
#[test]
fn a_chunks_line_is_the_documents() {
    let bad = format!("<urn:s> <urn:p> \"x\"^^{} .\n", rdf::LANG_STRING);
    let good = "<urn:s> <urn:p> \"a\" .\n";
    for (format, lead) in [(RdfFormat::NTriples, ""), (RdfFormat::Turtle, "\n")] {
        let document = format!("{lead}{}{bad}{}", good.repeat(400), good.repeat(99));
        let places = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&places);
        let chunks = RdfParser::from_format(format)
            .repairing(move |_, place| sink.lock().unwrap().push(place))
            .split_slice_for_parallel_parsing(document.as_bytes(), 4)
            .unwrap();
        assert!(chunks.len() > 1, "{format}");
        let read = chunks.into_iter().flatten().filter(Result::is_ok).count();
        assert_eq!(read, 500, "{format}");
        let line = 401 + lead.len() as u64;
        assert_eq!(*places.lock().unwrap(), [Some(("line", line))], "{format}");
    }
}
