//! RDF/XML beyond the W3C suite: real documents, and the writer's output.

use std::collections::BTreeSet;
use std::path::Path;

use nrese_rdf::vocab::rdf;
use nrese_rdf::{Dataset, GraphName, NamedNode, Quad, Term, Triple};
use nrese_rdf_io::{RdfFormat, RdfParser, RdfSerializer};

use crate::turtle_tests::Trickle;

/// `NRESE_W3C_REQUIRED` set and not empty (check.sh and CI set it). P07's
/// `nrese-corpus::required()` replaces this.
fn required() -> bool {
    std::env::var_os("NRESE_W3C_REQUIRED").is_some_and(|v| !v.is_empty())
}

/// The OWL 2 test cases (one large RDF/XML file with entities, fetched by
/// `scripts/fetch-w3c-tests.sh`): read without error, written back and read again alike.
/// A missing file skips the test unless `required()`; any other read error fails it.
#[test]
fn the_owl_2_test_cases_read_and_round_trip() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.cache/owl-test/all.rdf");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required() => {
            eprintln!(
                "skipped: {} not found (run scripts/fetch-w3c-tests.sh)",
                path.display()
            );
            return;
        }
        Err(e) => panic!("{}: {e} (run scripts/fetch-w3c-tests.sh)", path.display()),
    };
    let quads: BTreeSet<Quad> = RdfParser::from_format(RdfFormat::RdfXml)
        .with_base_iri("http://www.w3.org/2009/11/owl-test/all.rdf")
        .unwrap()
        .for_slice(&bytes)
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(quads.len() > 10_000, "{}", quads.len());
    // Through a reader too.
    let from_reader: BTreeSet<Quad> = RdfParser::from_format(RdfFormat::RdfXml)
        .with_base_iri("http://www.w3.org/2009/11/owl-test/all.rdf")
        .unwrap()
        .for_reader(bytes.as_slice())
        .collect::<Result<_, _>>()
        .unwrap();
    let canonical = |quads: BTreeSet<Quad>| {
        let mut dataset: Dataset = quads.into_iter().collect();
        dataset.canonicalize();
        dataset
    };
    let expected = canonical(quads.clone());
    assert_eq!(canonical(from_reader), expected);
    // Written as RDF/XML and read back.
    let mut writer = RdfSerializer::from_format(RdfFormat::RdfXml)
        .with_prefix("owl", "http://www.w3.org/2002/07/owl#")
        .unwrap()
        .for_writer(Vec::new());
    for quad in &quads {
        writer.serialize_quad(quad).unwrap();
    }
    let text = writer.finish().unwrap();
    let back: BTreeSet<Quad> = RdfParser::from_format(RdfFormat::RdfXml)
        .for_slice(&text)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(canonical(back), expected);
}

/// Prefixes RDF/XML can't declare on `rdf:RDF` (the empty one, `rdf` bound elsewhere, `xml…`)
/// are never used in a qualified name: the output reads back as what was written.
#[test]
fn undeclarable_prefixes_round_trip() {
    let text = concat!(
        "<http://e/s> <http://e/ns#p> <http://e/o> .\n",
        "<http://e/s> <http://other/q> \"v\" .\n",
        "<http://e/s> <http://x/r> \"w\" .\n",
    );
    let quads: BTreeSet<Quad> = RdfParser::from_format(RdfFormat::NQuads)
        .for_slice(text.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    for (prefix, namespace) in [
        ("", "http://e/ns#"),
        ("rdf", "http://other/"),
        ("xmlns", "http://x/"),
    ] {
        let mut writer = RdfSerializer::from_format(RdfFormat::RdfXml)
            .with_prefix(prefix, namespace)
            .unwrap()
            .for_writer(Vec::new());
        for quad in &quads {
            writer.serialize_quad(quad).unwrap();
        }
        let written = writer.finish().unwrap();
        let back: BTreeSet<Quad> = RdfParser::from_format(RdfFormat::RdfXml)
            .for_slice(&written)
            .collect::<Result<_, _>>()
            .unwrap_or_else(|error| {
                panic!(
                    "{prefix:?}: {error}
{}",
                    String::from_utf8_lossy(&written)
                )
            });
        assert_eq!(
            back,
            quads,
            "{prefix:?}
{}",
            String::from_utf8_lossy(&written)
        );
    }
}

/// The prefixes the writer declares on an element (for a namespace with no prefix, for
/// `its:dir`) never shadow a configured one that names inside that element still use: a
/// directional literal's own predicate, a triple term's predicates.
#[test]
fn element_declarations_shadow_no_configured_prefix() {
    for (text, prefix, namespace) in [
        (
            "<http://e/s> <http://e/p> \"v\"@en--ltr .",
            "its",
            "http://e/",
        ),
        (
            "<http://e/s> <http://other/p> <<( <http://e/a> <http://e/p> <http://e/b> )>> .",
            "ns",
            "http://e/",
        ),
    ] {
        let quads: BTreeSet<Quad> = RdfParser::from_format(RdfFormat::NQuads)
            .for_slice(text.as_bytes())
            .collect::<Result<_, _>>()
            .unwrap();
        let mut writer = RdfSerializer::from_format(RdfFormat::RdfXml)
            .with_prefix(prefix, namespace)
            .unwrap()
            .for_writer(Vec::new());
        for quad in &quads {
            writer.serialize_quad(quad).unwrap();
        }
        let written = writer.finish().unwrap();
        let back: BTreeSet<Quad> = RdfParser::from_format(RdfFormat::RdfXml)
            .for_slice(&written)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            back,
            quads,
            "{prefix:?}
{}",
            String::from_utf8_lossy(&written)
        );
    }
}

#[test]
fn what_rdf_xml_cant_hold_is_an_error() {
    let parse = |text: &str| -> Vec<Quad> {
        RdfParser::from_format(RdfFormat::NQuads)
            .for_slice(text.as_bytes())
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let write = |quad: &Quad| {
        let mut writer = RdfSerializer::from_format(RdfFormat::RdfXml).for_writer(Vec::new());
        writer.serialize_quad(quad)
    };
    assert!(write(&parse("<http://e/s> <http://e/p> <http://e/o> <http://e/g> .")[0]).is_err());
    assert!(write(&parse("<http://e/s> <http://e/123> <http://e/o> .")[0]).is_err());
    assert!(write(&parse("<http://e/s> <http://e/p> \"\\u0001\" .")[0]).is_err());
    assert!(write(&parse("<http://e/s> <http://e/p> \"fine\" .")[0]).is_ok());
}

/// The names RDF/XML gives another meaning than a property's (RDF 1.1 XML Syntax §6.2.2 to
/// §6.2.6): the syntax's own, `rdf:Description`, the withdrawn ones, and `rdf:li`, which an
/// element has to stand for the next `rdf:_n`.
const NO_PROPERTIES: [&str; 12] = [
    "RDF",
    "ID",
    "about",
    "parseType",
    "resource",
    "nodeID",
    "datatype",
    "Description",
    "aboutEach",
    "aboutEachPrefix",
    "bagID",
    "li",
];

/// The statement `ex:s rdf:NAME ex:o`, and one whose object is a triple term of it, `depth`
/// terms deep.
fn with_predicate(name: &str, depth: usize) -> Quad {
    let ex = |local: &str| NamedNode::new_unchecked(format!("http://e/{local}"));
    let predicate = NamedNode::new_unchecked(format!("{}{name}", rdf::NAMESPACE));
    let mut statement = Triple::new(ex("s"), predicate, ex("o"));
    for _ in 0..depth {
        statement = Triple::new(ex("t"), ex("says"), Term::from(statement));
    }
    statement.in_graph(GraphName::DefaultGraph)
}

fn written(quad: &Quad) -> std::io::Result<Vec<u8>> {
    let mut writer = RdfSerializer::from_format(RdfFormat::RdfXml)
        .with_prefix("r", rdf::NAMESPACE)
        .expect("a prefix")
        .for_writer(Vec::new());
    writer.serialize_quad(quad)?;
    writer.finish()
}

/// A statement whose predicate can't be a property element is an error that names the
/// predicate, also inside a triple term: written, it would read back as another statement or
/// not at all.
#[test]
fn a_predicate_that_can_not_be_a_property_element_is_an_error() {
    for name in NO_PROPERTIES {
        for depth in 0..3 {
            let error = written(&with_predicate(name, depth)).expect_err(name);
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{name}");
            let named = format!("<{}{name}>", rdf::NAMESPACE);
            let message = error.to_string();
            assert!(message.contains(&named), "{name}, {depth} deep: {message}");
        }
    }
}

/// Every other name of the RDF namespace is a property like any: it goes out and comes back the
/// same, also inside a triple term. No name comes back as another.
#[test]
fn a_name_of_the_rdf_namespace_comes_back_the_same_or_is_an_error() {
    let others = [
        "type",
        "value",
        "first",
        "rest",
        "nil",
        "subject",
        "predicate",
        "object",
        "reifies",
        "_1",
        "_2",
        "_10",
        "Alt",
        "Bag",
        "Seq",
        "List",
        "Property",
        "Statement",
        "CompoundLiteral",
        "language",
        "direction",
        "langString",
        "dirLangString",
        "HTML",
        "JSON",
        "XMLLiteral",
        "PlainLiteral",
        "annotation",
        "annotationNodeID",
        "version",
        "lis",
        "abouts",
    ];
    for name in others.into_iter().chain(NO_PROPERTIES) {
        for depth in 0..3 {
            let quad = with_predicate(name, depth);
            let back = written(&quad).map(|text| {
                let parser = RdfParser::from_format(RdfFormat::RdfXml).for_slice(&text);
                parser.collect::<Result<Vec<_>, _>>().expect(name)
            });
            match back {
                Ok(back) => assert_eq!(back, [quad], "{name}, {depth} deep"),
                Err(error) => {
                    assert!(
                        NO_PROPERTIES.contains(&name),
                        "{name}, {depth} deep: {error}"
                    );
                }
            }
        }
    }
}

/// A blank node label N-Triples allows reads back from our own RDF/XML: U+2070, U+200C and
/// U+1F600 are XML name characters (XML 1.0 §2.3 `NameStartChar`) that aren't letters,
/// first in a label and inside it.
#[test]
fn blank_node_labels_with_non_letter_name_characters_round_trip() {
    for c in ['\u{2070}', '\u{200C}', '\u{1F600}'] {
        for label in [format!("{c}a"), format!("a{c}b")] {
            let text = format!("_:{label} <http://e/p> <http://e/o> .\n");
            let quads: BTreeSet<Quad> = RdfParser::from_format(RdfFormat::NQuads)
                .for_slice(text.as_bytes())
                .collect::<Result<_, _>>()
                .unwrap();
            let mut writer = RdfSerializer::from_format(RdfFormat::RdfXml).for_writer(Vec::new());
            for quad in &quads {
                writer.serialize_quad(quad).unwrap();
            }
            let written = writer.finish().unwrap();
            let mut back: Dataset = RdfParser::from_format(RdfFormat::RdfXml)
                .for_slice(&written)
                .collect::<Result<_, _>>()
                .unwrap_or_else(|error| {
                    panic!("{label:?}: {error}\n{}", String::from_utf8_lossy(&written))
                });
            back.canonicalize();
            let mut expected: Dataset = quads.into_iter().collect();
            expected.canonicalize();
            assert_eq!(
                back,
                expected,
                "{label:?}\n{}",
                String::from_utf8_lossy(&written)
            );
        }
    }
}

/// `rdf:nodeID` and `rdf:ID` must be XML names (the RDF/XML grammar's `nodeIdAttr` and
/// `idAttr`: an `NCName`); `×`, `÷` and
/// U+037E are outside `NameStartChar` and `NameChar` (XML 1.0 §2.3), first or inside.
#[test]
fn names_xml_excludes_are_refused_in_node_ids_and_ids() {
    let read = |attribute: &str, value: &str| {
        let document = format!(
            "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"http://example.com/\">\
             <rdf:Description {attribute}=\"{value}\"><e:p rdf:resource=\"http://example.com/o\"/></rdf:Description></rdf:RDF>"
        );
        RdfParser::from_format(RdfFormat::RdfXml)
            .with_base_iri("http://example.com/doc")
            .unwrap()
            .for_slice(document.as_bytes())
            .collect::<Result<Vec<_>, _>>()
    };
    for attribute in ["rdf:nodeID", "rdf:ID"] {
        assert!(read(attribute, "ab").is_ok(), "{attribute}");
        for c in ['\u{D7}', '\u{F7}', '\u{37E}'] {
            for value in [format!("{c}a"), format!("a{c}b")] {
                assert!(read(attribute, &value).is_err(), "{attribute} {value:?}");
            }
        }
    }
}

/// An element with a refused term is read on under the same rules: an `rdf:ID` twice in it ends
/// its count, and one that it shares with a later element takes nothing from that one. Under
/// another base the same name is another `rdf:ID`.
#[test]
fn an_element_read_on_for_its_count_keeps_its_ids_to_itself() {
    let document = r#"<r:RDF xml:base="urn:x:" xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="urn:e:">
<e:C r:about="bad iri"><e:p r:ID="a">1</e:p><e:q r:ID="a">2</e:q></e:C>
<e:C r:about="urn:s"><e:p r:ID="a">1</e:p></e:C></r:RDF>"#;
    let rebased = document.replace("<e:q ", "<e:q xml:base=\"urn:y:\" ");
    // Its class, the first property, and the four statements its `rdf:ID` makes; then the second's.
    for (document, held) in [(document, (6, true)), (&rebased, (11, false))] {
        let results: Vec<_> = RdfParser::from_format(RdfFormat::RdfXml)
            .recovering()
            .for_slice(document.as_bytes())
            .collect();
        let lost: Vec<_> = (results.iter())
            .filter_map(|result| match result {
                Err(nrese_rdf_io::RdfParseError::Syntax(error)) => Some(error.statement()?.lost),
                _ => None,
            })
            .collect();
        assert_eq!(lost, [held]);
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 6);
    }
}

/// A recovering RDF/XML parser skips the rest of the outermost node element an error is
/// in, wherever in it the error is (deep inside, or at an end tag), and goes on after it;
/// XML that isn't well-formed still stops it.
#[test]
fn recovering_parsers_skip_bad_node_elements_and_go_on() {
    let document = "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
                    xmlns:e=\"http://example.org/\">\
        <rdf:Description rdf:about=\"http://example.org/a\"><e:p>1</e:p></rdf:Description>\
        <rdf:Description rdf:about=\"http://example.org/b\">\
          <e:p xml:lang=\"es/wn\">x</e:p>\
          <e:q><rdf:Description rdf:about=\"http://example.org/nested\"><e:r>2</e:r></rdf:Description></e:q>\
        </rdf:Description>\
        <rdf:Description rdf:about=\"http://example.org/c\"><e:p>3</e:p></rdf:Description>\
        <rdf:Description rdf:about=\"http://example.org/d\">\
          <e:p rdf:resource=\"http://example.org/x\">text</e:p>\
        </rdf:Description>\
        <rdf:Description rdf:about=\"http://example.org/e\"><e:p>5</e:p></rdf:Description>\
        </rdf:RDF>";
    let subjects = |results: &[Result<Quad, nrese_rdf_io::RdfParseError>]| -> Vec<String> {
        results
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .map(|q| q.subject.to_string())
            .collect()
    };
    let results: Vec<_> = RdfParser::from_format(RdfFormat::RdfXml)
        .recovering()
        .for_slice(document.as_bytes())
        .collect();
    assert_eq!(
        subjects(&results),
        [
            "<http://example.org/a>",
            "<http://example.org/c>",
            "<http://example.org/e>"
        ],
        "{results:?}"
    );
    assert_eq!(
        results.iter().filter(|r| r.is_err()).count(),
        2,
        "{results:?}"
    );
    // Without recovery: nothing after the first error.
    let strict: Vec<_> = RdfParser::from_format(RdfFormat::RdfXml)
        .for_slice(document.as_bytes())
        .collect();
    assert_eq!(subjects(&strict), ["<http://example.org/a>"], "{strict:?}");
    assert_eq!(strict.iter().filter(|r| r.is_err()).count(), 1);
    // Not well-formed: the end tag doesn't match, and nothing after it is read.
    let broken = document.replacen("</e:p></rdf:Description>", "</e:q></rdf:Description>", 1);
    let results: Vec<_> = RdfParser::from_format(RdfFormat::RdfXml)
        .recovering()
        .for_slice(broken.as_bytes())
        .collect();
    assert_eq!(
        results.iter().filter(|r| r.is_err()).count(),
        1,
        "{results:?}"
    );
    assert!(subjects(&results).is_empty(), "{results:?}");
}

/// `xml:lang` takes any text in XML, but a literal's language must be a BCP 47 tag: found by
/// fuzzing (`nrese-fuzz`), the RDF/XML reader took `"bar"@es/wn` and wrote N-Quads that
/// didn't read back. Now it refuses the document, as the other readers do; unchecked, it
/// still takes it.
#[test]
fn xml_lang_must_be_a_language_tag() {
    let document = |lang: &str| {
        format!(
            "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"http://example.org/\">\
             <rdf:Description rdf:about=\"http://example.org/joe\" xml:lang=\"{lang}\"><e:name>bar</e:name></rdf:Description></rdf:RDF>"
        )
    };
    let read = |parser: RdfParser, lang: &str| {
        parser
            .for_slice(document(lang).as_bytes())
            .collect::<Result<Vec<_>, _>>()
    };
    for lang in ["es/wn", "f@r", "e all rights", "-en", "en-"] {
        assert!(
            read(RdfParser::from_format(RdfFormat::RdfXml), lang).is_err(),
            "{lang}"
        );
        assert!(read(RdfParser::from_format(RdfFormat::RdfXml).unchecked(), lang).is_ok());
    }
    for lang in ["en", "EN-gb", "zh-Hant-TW", ""] {
        assert!(
            read(RdfParser::from_format(RdfFormat::RdfXml), lang).is_ok(),
            "{lang}"
        );
    }
}

/// An RDF/XML document whose one statement's object is a triple term `levels` deep: each level
/// an `rdf:parseType="Triple"` property element inside the description the one before holds.
fn nested_triple_terms(levels: usize) -> String {
    let open = "<rdf:Description rdf:about=\"http://example.org/s\"><e:p rdf:parseType=\"Triple\">";
    let mut document = String::from(
        "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
         xmlns:e=\"http://example.org/\"><rdf:Description rdf:about=\"http://example.org/r\">\
         <e:p rdf:version=\"1.2\" rdf:parseType=\"Triple\">",
    );
    document.push_str(&open.repeat(levels - 1));
    document.push_str(
        "<rdf:Description rdf:about=\"http://example.org/s\">\
         <e:p rdf:resource=\"http://example.org/o\"/></rdf:Description>",
    );
    document.push_str(&"</e:p></rdf:Description>".repeat(levels));
    document.push_str("</rdf:RDF>");
    document
}

/// What `document` reads as: its statements' objects' depths, or the depth refusal it fails
/// with (`None` for any other failure).
fn depths(document: &str) -> Result<Vec<usize>, Option<nrese_rdf::TermTooDeep>> {
    RdfParser::from_format(RdfFormat::RdfXml)
        .for_slice(document.as_bytes())
        .map(|quad| quad.map(|quad| nrese_rdf::triple_depth(quad.object.as_ref())))
        .collect::<Result<_, _>>()
        .map_err(|error| match error {
            nrese_rdf_io::RdfParseError::Syntax(error) => error.term_too_deep(),
            nrese_rdf_io::RdfParseError::Io(_) => None,
        })
}

/// The refusal of a triple term nested one level past the ceiling.
const PAST: nrese_rdf::TermTooDeep = nrese_rdf::TermTooDeep {
    depth: nrese_rdf::MAX_TRIPLE_TERM_DEPTH + 1,
    limit: nrese_rdf::MAX_TRIPLE_TERM_DEPTH,
};

/// RDF/XML reads a triple term nested to the ceiling, and refuses one nested past it, however
/// far, with the depth refusal, at the byte after the start tag that passes it (a byte order mark
/// counted); all on a thread with a small stack.
#[test]
fn rdf_xml_reads_triple_terms_to_the_ceiling_and_refuses_past_it() {
    let ceiling = nrese_rdf::MAX_TRIPLE_TERM_DEPTH;
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            assert_eq!(depths(&nested_triple_terms(ceiling)), Ok(vec![ceiling]));
            for levels in [ceiling + 1, 100_000] {
                let refused = depths(&nested_triple_terms(levels));
                assert_eq!(refused, Err(Some(PAST)), "{levels} levels");
            }
            let document = format!("\u{FEFF}{}", nested_triple_terms(ceiling + 1));
            let mut quads =
                RdfParser::from_format(RdfFormat::RdfXml).for_slice(document.as_bytes());
            let Some(Err(nrese_rdf_io::RdfParseError::Syntax(refused))) = quads.next() else {
                panic!("a refusal");
            };
            let last = "parseType=\"Triple\">";
            let end = document.rfind(last).map(|at| (at + last.len()) as u64);
            assert_eq!(Some(refused.location().start.offset), end);
        })
        .expect("a thread")
        .join()
        .expect("read and refused");
}

/// A recovering RDF/XML parser gives each element it skips once, whatever else is wrong in it:
/// its span in the document (a byte order mark counted) and the start of the document it reads
/// under; from a slice and a reader alike. XML that stops being well-formed inside an element
/// skipped ends the document with that error.
#[test]
fn recovering_rdf_xml_gives_the_elements_it_skips() {
    let several = r#"<r:Description r:about="bad iri"><e:p x="1" x="2">&none;</e:p><e:q xml:lang="a/b"/></r:Description>"#;
    let empty = r#"<r:Description r:about="also bad"/>"#;
    let at_its_end = r#"<r:Description r:about="c"><e:p r:resource="d">text</e:p></r:Description>"#;
    let root = "<r:RDF xml:base=\"http://example.org/\"\n xmlns:r=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"http://example.org/ns#\">";
    let good = r#"<r:Description r:about="ok" e:p="1"/>"#;
    let document =
        format!("\u{FEFF}{root}\n{several} <!-- between -->\n{empty}{at_its_end}{good}</r:RDF>");
    let read = |document: &str, slice: bool| {
        let parser = RdfParser::from_format(RdfFormat::RdfXml).recovering();
        let items: Vec<_> = match slice {
            true => parser.for_slice(document.as_bytes()).collect(),
            false => parser.for_reader(document.as_bytes()).collect(),
        };
        let skipped: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                Ok(_) => None,
                Err(nrese_rdf_io::RdfParseError::Syntax(error)) => Some(error),
                Err(error) => panic!("{error}"),
            })
            .map(|error| {
                let statement = error.statement().map(|s| {
                    let span = s.span.start.offset as usize..s.span.end.offset as usize;
                    (document[span].to_owned(), s.context.clone())
                });
                (statement, error.message().to_owned())
            })
            .collect();
        let last = matches!(items.last(), Some(Err(error)) if error.ends_document());
        (items.len() - skipped.len(), skipped, last)
    };
    for slice in [true, false] {
        let (quads, skipped, _) = read(&document, slice);
        let statements: Vec<_> = skipped.into_iter().map(|(s, _)| s).collect();
        let expected =
            [several, empty, at_its_end].map(|text| Some((text.to_owned(), root.to_owned())));
        assert_eq!((quads, statements), (1, expected.to_vec()));

        let broken = document.replace("</e:p><e:q", "</e:q><e:q");
        let (quads, skipped, ends) = read(&broken, slice);
        assert_eq!((quads, skipped.len(), ends), (0, 2, true), "{skipped:?}");
        assert!(skipped[1].1.contains("not well-formed"), "{skipped:?}");
    }
}

/// The span of what is skipped is exact wherever it starts: at an element that fails in its own
/// start tag, further in, or as the document's root, at text of any kind between two elements,
/// and after a byte order mark or a comment; read whole and byte by byte.
#[test]
fn a_skipped_span_is_exact_wherever_it_starts() {
    let names = "xmlns:r=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"http://example.org/ns#\"";
    let own = r#"<r:Description r:about="bad iri"><e:p>1</e:p></r:Description>"#;
    let empty = r#"<r:Description r:about="bad iri"/>"#;
    let inside = r#"<r:Description r:about="http://example.org/s"><e:p r:resource="bad iri"/></r:Description>"#;
    let root = inside.replacen(' ', &format!(" {names} "), 1);
    let wrapper = format!("<r:RDF {names}>");
    let (mark, comment) = ("\u{FEFF}", "<!-- a comment -->");
    for (before, skipped, after) in [
        (format!("{wrapper}{comment}\n"), own, "</r:RDF>"),
        (format!("{mark}{wrapper}"), empty, "</r:RDF>"),
        (format!("{wrapper}{comment}\n"), inside, "</r:RDF>"),
        (format!("{mark}{wrapper}"), "stray", "</r:RDF>"),
        // The line break is the text's.
        (format!("{wrapper}{comment}"), "\nstray", "</r:RDF>"),
        (wrapper.clone(), "<![CDATA[é]]>", "</r:RDF>"),
        (wrapper, "&missing;", "</r:RDF>"),
        (mark.to_owned(), &root, ""),
        (format!("{comment}\n"), &root, "\n"),
    ] {
        let document = format!("{before}{skipped}{after}");
        let parser = || RdfParser::from_format(RdfFormat::RdfXml).recovering();
        let pieces = Trickle(document.as_bytes());
        let whole: Vec<_> = parser().for_slice(document.as_bytes()).collect();
        for items in [whole, parser().for_reader(pieces).collect()] {
            let errors = items.into_iter().filter_map(Result::err);
            let spans: Vec<_> = errors
                .map(|error| match error {
                    nrese_rdf_io::RdfParseError::Syntax(error) => {
                        let span = &error.statement().expect("a skipped statement").span;
                        document[span.start.offset as usize..span.end.offset as usize].to_owned()
                    }
                    error => panic!("{error}"),
                })
                .collect();
            assert_eq!(spans, [skipped], "{document}");
        }
    }
}
