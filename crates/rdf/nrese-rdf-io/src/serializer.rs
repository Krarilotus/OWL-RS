//! The serialiser: settings, then statements written to any `Write`.

use crate::binary::BinaryWriter;
use std::io::{self, Write};

use nrese_rdf::{GraphNameRef, Iri, Quad, QuadRef, TermRef, TripleRef};

use crate::format::RdfFormat;
use crate::jsonld::writer::JsonLdWriter;
use crate::jsonld::{FromRdfOptions, from_rdf};
use crate::ntriples;
use crate::rdfxml::RdfXmlWriter;
use crate::turtle::TurtleWriter;

/// How to write a document.
#[derive(Debug, Clone)]
pub struct RdfSerializer {
    format: RdfFormat,
    prefixes: Vec<(String, String)>,
    json_ld_expanded: Option<FromRdfOptions>,
    version: Option<String>,
}

impl RdfSerializer {
    pub fn from_format(format: RdfFormat) -> Self {
        Self {
            format,
            prefixes: Vec::new(),
            json_ld_expanded: None,
            version: None,
        }
    }

    /// Announces the document's RDF version (`"1.2"`, `"1.2-basic"`: RDF 1.2 Concepts §2.1)
    /// in-line, before any statement: `VERSION "…"` in Turtle, TriG, N-Triples and N-Quads.
    /// Only documents that use RDF 1.2 should announce it.
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// JSON-LD in expanded form, by the specification's algorithm (Serialize RDF as
    /// JSON-LD): collections as `@list`, and the options' native types. It needs the whole
    /// dataset, so the quads are kept until [`QuadSerializer::finish`]. Without this, JSON-LD
    /// is written as it comes, compacted with the prefixes (the streaming profile).
    pub fn with_json_ld_expanded(mut self, options: FromRdfOptions) -> Self {
        self.json_ld_expanded = Some(options);
        self
    }

    pub fn format(&self) -> RdfFormat {
        self.format
    }

    /// A prefix for IRIs in that namespace (Turtle, TriG, RDF/XML, JSON-LD): `name` empty or a prefix name
    /// (`PN_PREFIX`), `iri` absolute. Formats without prefixes ignore it.
    pub fn with_prefix(
        mut self,
        name: impl Into<String>,
        iri: impl Into<String>,
    ) -> io::Result<Self> {
        let (name, iri) = (name.into(), iri.into());
        let valid_name = name.is_empty()
            || (name.starts_with(|c: char| c.is_ascii_alphabetic())
                && !name.ends_with('.')
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
        if !valid_name {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("an invalid prefix name: {name}"),
            ));
        }
        Iri::parse(iri.as_str()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.prefixes.retain(|(n, _)| *n != name);
        self.prefixes.push((name, iri));
        Ok(self)
    }

    /// Writes to `writer`, through a buffer of its own (an unbuffered writer is fine).
    pub fn for_writer<W: Write>(self, writer: W) -> QuadSerializer<W> {
        let (turtle, rdf_xml) = match self.format {
            RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::N3 => (
                Some(TurtleWriter::new(
                    self.format == RdfFormat::TriG,
                    self.prefixes.clone(),
                )),
                None,
            ),
            RdfFormat::RdfXml => (None, Some(RdfXmlWriter::new(self.prefixes.clone()))),
            _ => (None, None),
        };
        let json_ld = match (self.format, self.json_ld_expanded) {
            (RdfFormat::JsonLd, Some(options)) => Some(JsonLd::Expanded(options, Vec::new())),
            (RdfFormat::JsonLd, None) => Some(JsonLd::Streaming(JsonLdWriter::new(self.prefixes))),
            _ => None,
        };
        let mut buffer = Vec::with_capacity(BUFFER);
        if let Some(version) = &self.version
            && matches!(
                self.format,
                RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::NTriples | RdfFormat::NQuads
            )
        {
            // One string, escaped as N-Triples writes one: the label can't end the
            // directive or start a statement.
            buffer.extend_from_slice(b"VERSION ");
            ntriples::quoted(&mut buffer, version);
            buffer.push(b'\n');
        }
        QuadSerializer {
            format: self.format,
            writer,
            buffer,
            turtle,
            rdf_xml,
            json_ld,
            binary: (self.format == RdfFormat::BinaryRdf).then(BinaryWriter::new),
            failed: false,
        }
    }
}

/// Bytes collected before they go to the writer.
const BUFFER: usize = 64 * 1024;

/// Writes statements in one format. Call [`QuadSerializer::finish`] at the end.
///
/// A statement the format can't hold, or a failed write, ends the document: a format writer
/// may have written part of the statement (or state it depends on) by then, and the writer
/// part of the buffer, so every later call fails too and [`QuadSerializer::finish`] never
/// reports a complete document. Only N-Triples' refusal of a named graph, made before
/// anything is written, leaves the serializer usable.
pub struct QuadSerializer<W: Write> {
    format: RdfFormat,
    writer: W,
    buffer: Vec<u8>,
    turtle: Option<TurtleWriter>,
    rdf_xml: Option<RdfXmlWriter>,
    json_ld: Option<JsonLd>,
    binary: Option<BinaryWriter>,
    /// A statement or a write failed: the document can't be completed.
    failed: bool,
}

/// What every call after a failure returns.
fn failed_before() -> io::Error {
    io::Error::other("an earlier statement or write failed: the document can't be completed")
}

enum JsonLd {
    Streaming(JsonLdWriter),
    Expanded(FromRdfOptions, Vec<Quad>),
}

impl<W: Write> QuadSerializer<W> {
    /// Writes a quad. A quad in a named graph is an error for a format without graphs.
    pub fn serialize_quad<'a>(&mut self, quad: impl Into<QuadRef<'a>>) -> io::Result<()> {
        if self.failed {
            return Err(failed_before());
        }
        let quad = quad.into();
        if self.format == RdfFormat::NTriples && !quad.graph_name.is_default_graph() {
            // Refused before anything is written: the serializer stays usable.
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("N-Triples has no named graphs: {quad}"),
            ));
        }
        let written = self.encode(quad).and_then(|()| self.flush_full());
        self.failed = written.is_err();
        written
    }

    /// The quad into the buffer, in the format.
    fn encode(&mut self, quad: QuadRef<'_>) -> io::Result<()> {
        match self.format {
            RdfFormat::NQuads => ntriples::write_quad(&mut self.buffer, quad)?,
            RdfFormat::NTriples => ntriples::write_triple(&mut self.buffer, quad.into())?,
            RdfFormat::N3 if matches!(quad.object, TermRef::Triple(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("N3 can't express the triple term {}", quad.object),
                ));
            }
            RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::N3 => {
                if let Some(turtle) = &mut self.turtle {
                    turtle.write(&mut self.buffer, quad)?;
                }
            }
            RdfFormat::RdfXml => {
                if let Some(rdf_xml) = &mut self.rdf_xml {
                    rdf_xml.write(&mut self.buffer, quad)?;
                }
            }
            RdfFormat::BinaryRdf => {
                if let Some(binary) = &mut self.binary {
                    binary.write(&mut self.buffer, quad)?;
                }
            }
            RdfFormat::JsonLd => match &mut self.json_ld {
                Some(JsonLd::Streaming(writer)) => writer.write(&mut self.buffer, quad)?,
                Some(JsonLd::Expanded(_, quads)) => quads.push(quad.into_owned()),
                None => {}
            },
        }
        Ok(())
    }

    /// Writes a triple (in the default graph).
    pub fn serialize_triple<'a>(&mut self, triple: impl Into<TripleRef<'a>>) -> io::Result<()> {
        self.serialize_quad(triple.into().in_graph(GraphNameRef::DefaultGraph))
    }

    /// Ends the document, and returns the writer; an error after an earlier failure.
    pub fn finish(mut self) -> io::Result<W> {
        if self.failed {
            return Err(failed_before());
        }
        if let Some(turtle) = &mut self.turtle {
            turtle.finish(&mut self.buffer);
        }
        if let Some(rdf_xml) = &mut self.rdf_xml {
            rdf_xml.finish(&mut self.buffer);
        }
        if let Some(binary) = &mut self.binary {
            binary.finish(&mut self.buffer);
        }
        match self.json_ld.take() {
            Some(JsonLd::Streaming(mut writer)) => writer.finish(&mut self.buffer)?,
            Some(JsonLd::Expanded(options, quads)) => {
                let document = from_rdf(quads.iter().map(Quad::as_ref), &options)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let mut text = String::new();
                nrese_json::write_value(&document, &mut text);
                self.buffer.extend_from_slice(text.as_bytes());
                self.buffer.push(b'\n');
            }
            None => {}
        }
        self.writer.write_all(&self.buffer)?;
        self.buffer.clear();
        self.writer.flush()?;
        Ok(self.writer)
    }

    fn flush_full(&mut self) -> io::Result<()> {
        if self.buffer.len() >= BUFFER {
            self.writer.write_all(&self.buffer)?;
            self.buffer.clear();
        }
        Ok(())
    }
}
