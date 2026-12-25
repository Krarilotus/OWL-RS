//! What a written document says, checked by reading it back or by its bytes:
//!
//! - a prefix abbreviates IRIs of the namespace it is declared for (N3 and Turtle's
//!   `@prefix`; a reader takes the last declaration of a name);
//! - a serializer that failed never finishes a document as if complete (the serializer's
//!   documented contract);
//! - a `VERSION` label is one string (RDF 1.2 Turtle and N-Triples `versionDirective`:
//!   `'VERSION' STRING_LITERAL_QUOTE`, escapes as `ECHAR`), never statements;
//! - the N3 writer writes what N3 holds so that it reads back as the same statements, and
//!   refuses a triple term, which N3 has no form for (the N3 group's grammar has none), in any
//!   position and before writing anything.
//!
//! Each table checks every row and reports all that fail (`crate::table`).

use std::io::{self, Write};

use nrese_rdf::{BaseDirection, BlankNode, GraphName, Literal, NamedNode, Quad, Term, Triple};
use nrese_rdf_io::n3::{N3Parser, N3Quad, N3Serializer, N3Term};
use nrese_rdf_io::{RdfFormat, RdfParser, RdfSerializer};

use crate::table::{Table, same};

fn iri(text: &str) -> NamedNode {
    NamedNode::new_unchecked(text)
}

fn triple(s: &str, p: &str, o: impl Into<Term>) -> Quad {
    Quad::new(iri(s), iri(p), o, GraphName::DefaultGraph)
}

/// The triple term `<<( urn:a urn:b o )>>`.
fn triple_term(o: impl Into<Term>) -> Term {
    Triple::new(iri("urn:a"), iri("urn:b"), o).into()
}

/// A statement in the formula named `_:f`, which the default graph's `<urn:s> <urn:p> _:f` makes a formula.
fn in_formula(subject: N3Term, predicate: N3Term) -> Vec<N3Quad> {
    let formula = BlankNode::new_unchecked("f");
    vec![
        triple("urn:s", "urn:p", formula.clone()).into(),
        N3Quad {
            subject,
            predicate,
            object: N3Term::NamedNode(iri("urn:o")),
            graph_name: GraphName::BlankNode(formula),
        },
    ]
}

#[test]
fn the_n3_serializer_writes_what_n3_holds_and_refuses_a_triple_term() {
    let mut table = Table::default();
    let tt = |o| N3Term::from(triple_term(o));
    // A statement without a triple term is written and reads back as itself (it was so already).
    let plain = triple("urn:s", "urn:p", iri("urn:o"));
    let mut serializer = N3Serializer::new();
    serializer.serialize_quad(plain.clone());
    let outcome = serializer
        .finish(Vec::new())
        .map_err(|e| e.to_string())
        .and_then(|document| {
            let read: Vec<_> = N3Parser::new()
                .for_slice(&document)
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?;
            let read: Vec<_> = read.into_iter().map(|q| q.into_quad().ok()).collect();
            same(read, vec![Some(plain)])
        });
    table.row(true, "no triple term", outcome);
    // A triple term, in any position and at any depth, is refused before anything is written.
    for (name, quads) in [
        (
            "an object",
            vec![triple("urn:s", "urn:p", triple_term(iri("urn:c"))).into()],
        ),
        (
            "a nested object",
            vec![triple("urn:s", "urn:p", triple_term(triple_term(iri("urn:c")))).into()],
        ),
        (
            "a subject in a formula",
            in_formula(tt(iri("urn:c")), N3Term::NamedNode(iri("urn:p"))),
        ),
        (
            "a predicate in a formula",
            in_formula(N3Term::NamedNode(iri("urn:a")), tt(iri("urn:c"))),
        ),
    ] {
        let mut serializer = N3Serializer::new();
        for quad in quads {
            serializer.serialize_quad(quad);
        }
        let mut written = Vec::new();
        let finished = serializer.finish(&mut written).map(|_| ());
        let outcome = match finished {
            Ok(_) => Err(format!("finished: {}", String::from_utf8_lossy(&written))),
            Err(e) if e.kind() != io::ErrorKind::InvalidInput => {
                Err(format!("refused as {:?}", e.kind()))
            }
            Err(_) if !written.is_empty() => Err(format!("wrote {} bytes", written.len())),
            Err(_) => Ok(()),
        };
        table.row(false, name, outcome);
    }
    table.done();
}

#[test]
fn a_rebound_n3_prefix_abbreviates_only_its_last_namespace() {
    let mut table = Table::default();
    for name in ["ex", ""] {
        // (guard, IRIs): the last namespace's IRIs were written right already.
        for (guard, (s, p, o)) in [
            (false, ("http://a/s", "http://a/p", "http://a/o")),
            (true, ("http://b/s", "http://b/p", "http://b/o")),
        ] {
            let quad = triple(s, p, iri(o));
            let mut serializer = N3Serializer::new()
                .with_prefix(name, "http://a/")
                .with_prefix(name, "http://b/");
            serializer.serialize_quad(quad.clone());
            let outcome = serializer
                .finish(Vec::new())
                .map_err(|e| e.to_string())
                .and_then(|document| {
                    let read: Vec<_> = N3Parser::new()
                        .for_slice(&document)
                        .collect::<Result<_, _>>()
                        .map_err(|e| e.to_string())?;
                    let read: Vec<_> = read.into_iter().map(|q| q.into_quad().ok()).collect();
                    same(read, vec![Some(quad)])
                        .map_err(|e| format!("{e} from {}", String::from_utf8_lossy(&document)))
                });
            table.row(guard, (name, s), outcome);
        }
    }
    table.done();
}

/// A writer that takes `limit` bytes, fails once, then takes everything.
struct FailsOnce {
    taken: Vec<u8>,
    limit: usize,
    failed: bool,
}

impl Write for FailsOnce {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.failed && self.taken.len() + bytes.len() > self.limit {
            let room = self.limit - self.taken.len();
            if room == 0 {
                self.failed = true;
                return Err(io::Error::other("a test fault"));
            }
            self.taken.extend_from_slice(&bytes[..room]);
            return Ok(room);
        }
        self.taken.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Expects an error from a call.
fn fails<T>(what: &str, result: io::Result<T>) -> Result<(), String> {
    match result {
        Err(_) => Ok(()),
        Ok(_) => Err(format!("{what} succeeded")),
    }
}

#[test]
fn a_statement_the_format_cant_hold_ends_the_document() {
    let good = triple("urn:s", "urn:p", iri("urn:o"));
    let directional: Term =
        Literal::new_directional_language_tagged_literal_unchecked("x", "ar", BaseDirection::Rtl)
            .into();
    let mut table = Table::default();
    for (format, bad) in [
        (RdfFormat::BinaryRdf, triple("urn:s", "urn:p", directional)),
        (
            RdfFormat::RdfXml,
            triple("urn:s", "urn:p", Literal::new_simple_literal("a\u{1}b")),
        ),
        (
            RdfFormat::Turtle,
            Quad::new(iri("urn:s"), iri("urn:p"), iri("urn:o"), iri("urn:g")),
        ),
        (
            RdfFormat::N3,
            triple("urn:s", "urn:p", triple_term(iri("urn:c"))),
        ),
    ] {
        let mut serializer = RdfSerializer::from_format(format).for_writer(Vec::new());
        let outcome = serializer
            .serialize_quad(&good)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                fails(
                    "the statement it can't hold",
                    serializer.serialize_quad(&bad),
                )
            })
            .and_then(|()| fails("a statement after it", serializer.serialize_quad(&good)))
            .and_then(|()| fails("finish", serializer.finish()));
        table.row(false, format, outcome);
    }
    // N-Triples refuses a named graph before writing anything, and goes on.
    let mut serializer = RdfSerializer::from_format(RdfFormat::NTriples).for_writer(Vec::new());
    let named = Quad::new(iri("urn:s"), iri("urn:p"), iri("urn:o"), iri("urn:g"));
    let outcome = fails("a named graph", serializer.serialize_quad(&named))
        .and_then(|()| serializer.serialize_quad(&good).map_err(|e| e.to_string()))
        .and_then(|()| serializer.finish().map_err(|e| e.to_string()))
        .and_then(|document| same(document, b"<urn:s> <urn:p> <urn:o> .\n".to_vec()));
    table.row(true, "N-Triples named graph", outcome);
    table.done();
}

#[test]
fn a_failed_write_ends_the_document() {
    // Enough statements to pass the serializer's buffer, written to a writer that takes
    // some bytes, fails once, then would take the rest.
    let mut serializer = RdfSerializer::from_format(RdfFormat::NTriples).for_writer(FailsOnce {
        taken: Vec::new(),
        limit: 1000,
        failed: false,
    });
    let quad = triple(
        "urn:s",
        "urn:p",
        Literal::new_simple_literal("x".repeat(100)),
    );
    let failed = (0..2000).any(|_| serializer.serialize_quad(&quad).is_err());
    assert!(failed, "the writer's fault is reported");
    let outcome = fails(
        "a statement after the fault",
        serializer.serialize_quad(&quad),
    )
    .and_then(|()| fails("finish", serializer.finish()));
    assert_eq!(outcome, Ok(()));
}

#[test]
fn a_version_label_is_one_string() {
    let injected = "1.2\"\n<urn:s> <urn:p> <urn:o> .\n#";
    let quad = triple("urn:a", "urn:p", iri("urn:b"));
    let mut table = Table::default();
    for format in [
        RdfFormat::NTriples,
        RdfFormat::NQuads,
        RdfFormat::Turtle,
        RdfFormat::TriG,
    ] {
        // (guard, label, header): "1.2" was written so already.
        for (guard, label, header) in [
            (
                false,
                injected,
                r#"VERSION "1.2\"\n<urn:s> <urn:p> <urn:o> .\n#""#,
            ),
            (false, "a\"b\\c\rd", r#"VERSION "a\"b\\c\rd""#),
            (true, "1.2", r#"VERSION "1.2""#),
        ] {
            for statements in [vec![], vec![quad.clone()]] {
                let mut serializer = RdfSerializer::from_format(format)
                    .with_version(label)
                    .for_writer(Vec::new());
                let outcome = statements
                    .iter()
                    .try_for_each(|quad| serializer.serialize_quad(quad))
                    .and_then(|()| serializer.finish())
                    .map_err(|e| e.to_string())
                    .and_then(|document| String::from_utf8(document).map_err(|e| e.to_string()))
                    .and_then(|text| {
                        if !text.starts_with(&format!("{header}\n")) {
                            return Err(format!("the header of {text:?}"));
                        }
                        let read: Vec<Quad> = RdfParser::from_format(format)
                            .for_slice(text.as_bytes())
                            .collect::<Result<_, _>>()
                            .map_err(|e| format!("{e} in {text:?}"))?;
                        same(read, statements.clone())
                    });
                table.row(guard, (format, label, statements.len()), outcome);
            }
        }
    }
    table.done();
}
