//! RDF4J's Binary RDF format (`application/x-binary-rdf`): what RDF4J's HTTP client sends
//! when it uploads statements and asks for when it reads them. A stream of records after a
//! header:
//!
//! ```text
//! "BRDF" | version: i32 (big-endian, 1 or 2) | [version 2: charset name: string]
//! record*: type byte, then
//!   0 namespace  prefix: string, namespace: string
//!   1 statement  subject, predicate, object, context (each a value; context may be null)
//!   2 comment    text: string
//!   3 value decl id, value (later referred to by id)
//!   127 end of data
//! value: type byte, then
//!   0 null | 1 IRI string | 2 blank node label | 3 plain literal label
//!   4 language literal label, tag | 5 typed literal label, datatype IRI
//!   6 reference id | 7 triple term subject, predicate, object (values)
//! version 1: ids are i32, strings an i32 count of UTF-16 code units and UTF-16BE bytes;
//! version 2: ids are unsigned varints (7 bits a byte, low first), strings a varint byte
//! count and bytes in the declared charset.
//! ```
//!
//! The reader takes both versions (UTF-8 and UTF-16 charsets); the writer writes version 2
//! in UTF-8, declaring each IRI and blank node on its first use and referring to it after
//! (a table bounded in entries and in bytes: [`WRITER_TABLE`], [`WRITER_TABLE_BYTES`]), as
//! RDF4J's own writer does for repeated values.

use std::collections::HashMap;
use std::io::{self, Read};
use std::sync::Arc;

use nrese_rdf::{
    BlankNode, GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, QuadRef, Term, TermRef,
    Triple,
};

use crate::blank::{BlankNodes, NameKey, Unnamed};
use crate::error::{RdfParseError, RdfSyntaxError, TextPosition};
use crate::repair::LanguageStrings;

const MAGIC: &[u8; 4] = b"BRDF";
const NAMESPACE_DECL: u8 = 0;
const STATEMENT: u8 = 1;
const COMMENT: u8 = 2;
const VALUE_DECL: u8 = 3;
const END_OF_DATA: u8 = 127;
const NULL_VALUE: u8 = 0;
const URI_VALUE: u8 = 1;
const BNODE_VALUE: u8 = 2;
const PLAIN_LITERAL_VALUE: u8 = 3;
const LANG_LITERAL_VALUE: u8 = 4;
const DATATYPE_LITERAL_VALUE: u8 = 5;
const VALUE_REF: u8 = 6;
const TRIPLE_VALUE: u8 = 7;

/// Values a document may declare: more is an error rather than unbounded memory.
const MAX_DECLARED: usize = 1 << 26;
/// The longest string read (a literal of 1 GiB).
const MAX_STRING: usize = 1 << 30;
/// Reads up to this long take their buffer at once; longer ones grow it as their bytes
/// arrive, so a record's declared length never allocates more than the document holds.
const EAGER: usize = 1 << 16;

const NO_SUBJECT: &str = "a subject that is no IRI or blank node";
const NO_PREDICATE: &str = "a predicate that is no IRI";
const NO_OBJECT: &str = "a statement without an object";
const NO_CONTEXT: &str = "a context that is no IRI or blank node";

/// A value as read: a term, a triple term as its values (built when a statement gives it), or
/// a declared one, shared as it was when the reference was read.
enum Value {
    Term(Term),
    Triple(Box<[Value; 3]>),
    Shared(Arc<Value>),
}

impl Value {
    /// The term it is, if it isn't a triple term.
    fn term(&self) -> Option<&Term> {
        match self {
            Self::Term(term) => Some(term),
            Self::Triple(_) => None,
            Self::Shared(shared) => shared.term(),
        }
    }

    /// The term it gives, a triple term built along its objects from the innermost out.
    fn build(&self) -> Term {
        let (mut levels, mut value) = (Vec::new(), self);
        let last = loop {
            match value {
                Self::Shared(shared) => value = shared.as_ref(),
                Self::Term(term) => break term.clone(),
                Self::Triple(parts) => {
                    levels.push(parts);
                    value = &parts[2];
                }
            }
        };
        levels.into_iter().rev().fold(last, |object, parts| {
            let subject = NamedOrBlankNode::try_from(parts[0].build()).expect("checked as read");
            let Term::NamedNode(predicate) = parts[1].build() else {
                unreachable!("checked as read")
            };
            Triple::new(subject, predicate, object).into()
        })
    }
}

/// The values a document declared, by id. RDF4J's writer numbers them from 0 and reuses
/// ids within its table, so they are dense: a `Vec`. An id past its end goes to a map, so
/// that memory follows the declarations made, never the largest id named.
#[derive(Default)]
struct Declared {
    dense: Vec<Option<(Arc<Value>, usize)>>,
    sparse: HashMap<usize, Option<(Arc<Value>, usize)>>,
}

impl Declared {
    fn get(&self, id: usize) -> Option<&(Arc<Value>, usize)> {
        match self.dense.get(id) {
            Some(value) => value.as_ref(),
            None => self.sparse.get(&id)?.as_ref(),
        }
    }

    fn set(&mut self, id: usize, value: Option<(Arc<Value>, usize)>) {
        if id < self.dense.len() {
            self.dense[id] = value;
        } else if id == self.dense.len() {
            self.dense.push(value);
            // What was declared past the end joins the dense part once it is reached.
            while !self.sparse.is_empty()
                && let Some(next) = self.sparse.remove(&self.dense.len())
            {
                self.dense.push(next);
            }
        } else {
            self.sparse.insert(id, value);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Charset {
    Utf8,
    Utf16Be,
}

/// Reads a Binary RDF document from a reader (buffer it: reads are small).
pub(crate) struct BinaryParser<R: Read> {
    reader: R,
    /// Bytes read so far, for error positions.
    pub(crate) offset: u64,
    version: Option<i32>,
    charset: Charset,
    declared: Declared,
    blank_nodes: BlankNodes,
    unnamed: Unnamed,
    unchecked: bool,
    language_strings: LanguageStrings,
    pub(crate) current: Option<Quad>,
    done: bool,
}

impl<R: Read> BinaryParser<R> {
    pub(crate) fn new(
        reader: R,
        blank_nodes: BlankNodes,
        unnamed_key: NameKey,
        unchecked: bool,
        language_strings: LanguageStrings,
    ) -> Self {
        Self {
            reader,
            offset: 0,
            version: None,
            charset: Charset::Utf8,
            declared: Declared::default(),
            blank_nodes,
            unnamed: Unnamed::new('d', unnamed_key),
            unchecked,
            language_strings,
            current: None,
            done: false,
        }
    }

    fn error(&self, message: impl Into<String>) -> RdfParseError {
        let at = TextPosition {
            line: 0,
            column: 0,
            offset: self.offset,
        };
        RdfSyntaxError::new(message, at..at).without_lines().into()
    }

    fn ended(&self) -> RdfParseError {
        self.error("the document ends in the middle of a record")
    }

    /// `buffer` filled with the next bytes. A byte or an integer is read so: most reads are, and
    /// an allocation for each would be most of their cost.
    fn fill(&mut self, buffer: &mut [u8]) -> Result<(), RdfParseError> {
        let read = self.reader.read_exact(buffer);
        read.map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => self.ended(),
            _ => error.into(),
        })?;
        self.offset += buffer.len() as u64;
        Ok(())
    }

    /// The next `n` bytes, in a buffer that holds no more than the bytes that came.
    fn bytes(&mut self, n: usize) -> Result<Vec<u8>, RdfParseError> {
        if n <= EAGER {
            let mut buffer = vec![0; n];
            self.fill(&mut buffer)?;
            return Ok(buffer);
        }
        let mut buffer = Vec::with_capacity(EAGER);
        Read::take(&mut self.reader, n as u64).read_to_end(&mut buffer)?;
        if buffer.len() < n {
            return Err(self.ended());
        }
        self.offset += n as u64;
        Ok(buffer)
    }

    fn byte(&mut self) -> Result<u8, RdfParseError> {
        let mut byte = [0];
        self.fill(&mut byte)?;
        Ok(byte[0])
    }

    fn int(&mut self) -> Result<i32, RdfParseError> {
        let mut bytes = [0; 4];
        self.fill(&mut bytes)?;
        Ok(i32::from_be_bytes(bytes))
    }

    fn varint(&mut self) -> Result<u32, RdfParseError> {
        let mut value: u32 = 0;
        for shift in (0..35).step_by(7) {
            let byte = self.byte()?;
            let payload = u32::from(byte & 0x7f);
            // The fifth byte has room for 4 bits: more would be lost by the shift.
            if shift == 28 && payload > 0xF {
                return Err(self.error("a variable-length integer longer than 32 bits"));
            }
            value |= payload << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(self.error("a variable-length integer longer than 32 bits"))
    }

    fn id(&mut self) -> Result<usize, RdfParseError> {
        let id = match self.version {
            Some(1) => {
                let id = self.int()?;
                usize::try_from(id).map_err(|_| self.error(format!("a negative value id {id}")))?
            }
            _ => self.varint()? as usize,
        };
        if id >= MAX_DECLARED {
            return Err(self.error(format!("value id {id} beyond {MAX_DECLARED}")));
        }
        Ok(id)
    }

    fn string(&mut self) -> Result<String, RdfParseError> {
        let (length, charset) = match self.version {
            // A count of UTF-16 code units.
            Some(1) => {
                let units = self.int()?;
                let units = usize::try_from(units)
                    .map_err(|_| self.error(format!("a negative string length {units}")))?;
                (units * 2, Charset::Utf16Be)
            }
            _ => (self.varint()? as usize, self.charset),
        };
        if length > MAX_STRING {
            return Err(self.error(format!("a string of {length} bytes")));
        }
        let bytes = self.bytes(length)?;
        match charset {
            Charset::Utf8 => {
                String::from_utf8(bytes).map_err(|_| self.error("a string that isn't UTF-8"))
            }
            Charset::Utf16Be => {
                if bytes.len() % 2 != 0 {
                    return Err(self.error("a UTF-16 string of an odd number of bytes"));
                }
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_be_bytes(*pair))
                    .collect();
                String::from_utf16(&units).map_err(|_| self.error("a string that isn't UTF-16"))
            }
        }
    }

    fn header(&mut self) -> Result<(), RdfParseError> {
        let magic = self.bytes(4)?;
        if magic != MAGIC {
            return Err(self.error("not a Binary RDF document (no BRDF magic number)"));
        }
        let version = self.int()?;
        self.version = Some(version);
        match version {
            1 => self.charset = Charset::Utf16Be,
            2 => {
                let name = self.string()?;
                self.charset = match name.to_ascii_uppercase().replace('_', "-").as_str() {
                    "UTF-8" | "UTF8" => Charset::Utf8,
                    "UTF-16BE" | "UTF-16" => Charset::Utf16Be,
                    other => return Err(self.error(format!("the charset {other} isn't supported"))),
                };
            }
            other => return Err(self.error(format!("Binary RDF version {other} isn't supported"))),
        }
        Ok(())
    }

    fn iri(&self, text: String) -> Result<NamedNode, RdfParseError> {
        if self.unchecked {
            return Ok(NamedNode::new_unchecked(text));
        }
        NamedNode::new(text).map_err(|error| self.error(error.to_string()))
    }

    /// The depth refusal, where a value would nest triple terms `depth` deep.
    fn within(&self, depth: usize) -> Result<(), RdfParseError> {
        let at = TextPosition {
            offset: self.offset,
            ..TextPosition::default()
        };
        nrese_rdf::check_triple_depth(depth, nrese_rdf::MAX_TRIPLE_TERM_DEPTH)
            .map_err(|refused| RdfSyntaxError::too_deep(refused, at..at).without_lines())?;
        Ok(())
    }

    /// The declared value referred to inside `above` triple terms, and how deep it nests them.
    fn reference(&mut self, above: usize) -> Result<&(Arc<Value>, usize), RdfParseError> {
        let id = self.id()?;
        let declared = self.declared.get(id);
        let declared = declared
            .ok_or_else(|| self.error(format!("a reference to value {id}, never declared")))?;
        self.within(above + declared.1)?;
        Ok(declared)
    }

    /// A value inside `above` triple terms, and how deep it nests triple terms itself, through
    /// references too: refused past the ceiling before anything is built.
    fn value(&mut self, above: usize) -> Result<Option<(Value, usize)>, RdfParseError> {
        Ok(Some(match self.byte()? {
            NULL_VALUE => return Ok(None),
            VALUE_REF => {
                let (value, depth) = self.reference(above)?;
                (Value::Shared(Arc::clone(value)), *depth)
            }
            TRIPLE_VALUE => self.triple(above)?,
            kind => (Value::Term(self.plain(kind)?), 0),
        }))
    }

    /// A statement's own value, taken as it is read. A declared one or a triple term is copied
    /// only if it `fits`, asked with the term it is (`None`: a triple term), else it is `refused`.
    fn term(
        &mut self,
        fits: fn(Option<&Term>) -> bool,
        refused: &str,
    ) -> Result<Option<Term>, RdfParseError> {
        let fits = |value: &Value| fits(value.term()).then(|| value.build());
        let term = match self.byte()? {
            NULL_VALUE => return Ok(None),
            VALUE_REF => fits(&self.reference(0)?.0),
            TRIPLE_VALUE => fits(&self.triple(0)?.0),
            kind => {
                let start = self.offset;
                let term = self.plain(kind)?;
                // Longer than `EAGER`, or of UTF-16, its strings may have room to spare: a copy has
                // none.
                if self.charset == Charset::Utf8 && self.offset - start <= EAGER as u64 {
                    Some(term)
                } else {
                    fits(&Value::Term(term))
                }
            }
        };
        term.map(Some).ok_or_else(|| self.error(refused))
    }

    fn triple(&mut self, above: usize) -> Result<(Value, usize), RdfParseError> {
        self.within(above + 1)?;
        let subject = self.node(above + 1, false)?;
        let predicate = self.node(above + 1, true)?;
        let (object, depth) = self
            .value(above + 1)?
            .ok_or_else(|| self.error("a triple term without an object"))?;
        let parts = Box::new([subject, predicate, object]);
        Ok((Value::Triple(parts), depth + 1))
    }

    /// The term of type `kind`, neither a reference nor a triple term.
    fn plain(&mut self, kind: u8) -> Result<Term, RdfParseError> {
        Ok(match kind {
            URI_VALUE => {
                let text = self.string()?;
                self.iri(text)?.into()
            }
            BNODE_VALUE => {
                let label = self.string()?;
                let (names, unnamed) = (&self.blank_nodes, &self.unnamed);
                let mut name = String::new();
                if let BlankNodes::Fresh(_) = names {
                    // Every label is hashed as it is, and no node here is without one.
                    names.name(&label, &mut name);
                } else if unnamed.stays(&label, unnamed.preload || valid_label(&label)) {
                    name = label;
                } else {
                    unnamed.label(&label, false, names, &mut name);
                }
                BlankNode::new_unchecked(name).into()
            }
            PLAIN_LITERAL_VALUE => Literal::new_simple_literal(self.string()?).into(),
            LANG_LITERAL_VALUE => {
                let label = self.string()?;
                let language = self.string()?;
                Literal::new_language_tagged_literal(label, language)
                    .map_err(|error| self.error(error.to_string()))?
                    .into()
            }
            DATATYPE_LITERAL_VALUE => {
                let label = self.string()?;
                let datatype = self.string()?;
                let datatype = self.language_strings.datatype(self.iri(datatype)?);
                let datatype =
                    datatype.map_err(|error| self.error(error.to_string()).untagged())?;
                Literal::new_typed_literal(label, datatype).into()
            }
            other => return Err(self.error(format!("unknown value type {other}"))),
        })
    }

    /// A triple term's subject, an IRI or a blank node; or, `iri`, its predicate, an IRI.
    fn node(&mut self, above: usize, iri: bool) -> Result<Value, RdfParseError> {
        match (self.value(above)?, iri) {
            (Some((value, _)), _) if matches!(value.term(), Some(Term::NamedNode(_))) => Ok(value),
            (Some((value, _)), false) if matches!(value.term(), Some(Term::BlankNode(_))) => {
                Ok(value)
            }
            (_, true) => Err(self.error(NO_PREDICATE)),
            (_, false) => Err(self.error(NO_SUBJECT)),
        }
    }

    /// Reads up to the next statement: `true` with it in `current`, `false` at the end.
    pub(crate) fn advance(&mut self) -> Result<bool, RdfParseError> {
        if self.done {
            return Ok(false);
        }
        if self.version.is_none()
            && let Err(error) = self.header()
        {
            self.done = true;
            return Err(error);
        }
        let result = self.record();
        if !matches!(result, Ok(true)) {
            self.done = true;
        }
        result
    }

    fn record(&mut self) -> Result<bool, RdfParseError> {
        loop {
            match self.byte()? {
                END_OF_DATA => return Ok(false),
                STATEMENT => {
                    let node = |term: Option<&Term>| {
                        matches!(term, Some(Term::NamedNode(_) | Term::BlankNode(_)))
                    };
                    let subject: NamedOrBlankNode = match self.term(node, NO_SUBJECT)? {
                        Some(Term::NamedNode(node)) => node.into(),
                        Some(Term::BlankNode(node)) => node.into(),
                        _ => return Err(self.error(NO_SUBJECT)),
                    };
                    let Some(Term::NamedNode(predicate)) = self.term(
                        |term| matches!(term, Some(Term::NamedNode(_))),
                        NO_PREDICATE,
                    )?
                    else {
                        return Err(self.error(NO_PREDICATE));
                    };
                    let object = self
                        .term(|_| true, NO_OBJECT)?
                        .ok_or_else(|| self.error(NO_OBJECT))?;
                    let graph = match self.term(node, NO_CONTEXT)? {
                        None => GraphName::DefaultGraph,
                        Some(Term::NamedNode(node)) => GraphName::NamedNode(node),
                        Some(Term::BlankNode(node)) => GraphName::BlankNode(node),
                        Some(_) => return Err(self.error(NO_CONTEXT)),
                    };
                    self.current = Some(Quad::new(subject, predicate, object, graph));
                    return Ok(true);
                }
                VALUE_DECL => {
                    let id = self.id()?;
                    // A reference declared again shares what it refers to: no chain of them.
                    let value = self.value(0)?.map(|(value, depth)| match value {
                        Value::Shared(shared) => (shared, depth),
                        value => (Arc::new(value), depth),
                    });
                    self.declared.set(id, value);
                }
                NAMESPACE_DECL => {
                    self.string()?;
                    self.string()?;
                }
                COMMENT => {
                    self.string()?;
                }
                other => return Err(self.error(format!("unknown record type {other}"))),
            }
        }
    }
}

/// Whether N-Triples can write `label`: RDF4J's labels are any string.
fn valid_label(label: &str) -> bool {
    nrese_rdf::BlankNodeRef::new(label).is_ok()
}

/// Values the writer refers to by id: the most it keeps at once.
const WRITER_TABLE: usize = 1 << 16;
/// The most bytes those values hold (the named bound `binary-rdf-idtable-bytes`): long IRIs
/// fill it before the count does. A value past either bound is written in full each time,
/// which reads back the same.
const WRITER_TABLE_BYTES: usize = 4 << 20;

/// Writes Binary RDF, version 2 in UTF-8.
pub(crate) struct BinaryWriter {
    started: bool,
    ids: HashMap<Term, u32>,
    /// What `ids` holds: each entry's slot and its value's text.
    held: usize,
    /// Where the record being written starts in the buffer: declarations go before it.
    record_start: usize,
}

fn varint(out: &mut Vec<u8>, mut value: u32) {
    while value > 0x7f {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn string(out: &mut Vec<u8>, text: &str) {
    varint(out, text.len() as u32);
    out.extend_from_slice(text.as_bytes());
}

impl BinaryWriter {
    pub(crate) fn new() -> Self {
        Self {
            started: false,
            ids: HashMap::new(),
            held: 0,
            record_start: 0,
        }
    }

    fn start(&mut self, out: &mut Vec<u8>) {
        if !self.started {
            out.extend_from_slice(MAGIC);
            out.extend_from_slice(&2_i32.to_be_bytes());
            string(out, "UTF-8");
            self.started = true;
        }
    }

    /// Writes `term`: by reference where declared before, declaring an IRI or blank node
    /// on its first use while the table has room.
    fn term(&mut self, out: &mut Vec<u8>, term: TermRef<'_>) -> io::Result<()> {
        let repeatable = matches!(term, TermRef::NamedNode(_) | TermRef::BlankNode(_));
        if repeatable {
            let owned = term.into_owned();
            if let Some(&id) = self.ids.get(&owned) {
                out.push(VALUE_REF);
                varint(out, id);
                return Ok(());
            }
            let text = match term {
                TermRef::NamedNode(node) => node.as_str().len(),
                TermRef::BlankNode(node) => node.as_str().len(),
                _ => 0,
            };
            let entry = std::mem::size_of::<(Term, u32)>() + text;
            if self.ids.len() < WRITER_TABLE && self.held + entry <= WRITER_TABLE_BYTES {
                self.held += entry;
                let id = self.ids.len() as u32;
                // The declaration goes before the record that uses it.
                let mut declaration = vec![VALUE_DECL];
                varint(&mut declaration, id);
                write_value(&mut declaration, term)?;
                out.splice(
                    self.record_start..self.record_start,
                    declaration.iter().copied(),
                );
                self.record_start += declaration.len();
                self.ids.insert(owned, id);
                out.push(VALUE_REF);
                varint(out, id);
                return Ok(());
            }
        }
        write_value(out, term)
    }

    pub(crate) fn write(&mut self, out: &mut Vec<u8>, quad: QuadRef<'_>) -> io::Result<()> {
        self.start(out);
        self.record_start = out.len();
        out.push(STATEMENT);
        self.term(out, quad.subject.into())?;
        self.term(out, quad.predicate.into())?;
        self.term(out, quad.object)?;
        match quad.graph_name {
            nrese_rdf::GraphNameRef::DefaultGraph => out.push(NULL_VALUE),
            nrese_rdf::GraphNameRef::NamedNode(node) => self.term(out, node.into())?,
            nrese_rdf::GraphNameRef::BlankNode(node) => self.term(out, node.into())?,
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self, out: &mut Vec<u8>) {
        self.start(out);
        out.push(END_OF_DATA);
    }
}

/// A value written in full.
fn write_value(out: &mut Vec<u8>, term: TermRef<'_>) -> io::Result<()> {
    match term {
        TermRef::NamedNode(node) => {
            out.push(URI_VALUE);
            string(out, node.as_str());
        }
        TermRef::BlankNode(node) => {
            out.push(BNODE_VALUE);
            string(out, node.as_str());
        }
        TermRef::Literal(literal) => {
            if literal.direction().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Binary RDF has no base directions: {literal}"),
                ));
            }
            if let Some(language) = literal.language() {
                out.push(LANG_LITERAL_VALUE);
                string(out, literal.value());
                string(out, language);
            } else if literal.datatype().as_str() == "http://www.w3.org/2001/XMLSchema#string" {
                out.push(PLAIN_LITERAL_VALUE);
                string(out, literal.value());
            } else {
                out.push(DATATYPE_LITERAL_VALUE);
                string(out, literal.value());
                string(out, literal.datatype().as_str());
            }
        }
        TermRef::Triple(triple) => {
            out.push(TRIPLE_VALUE);
            write_value(out, triple.subject.as_ref().into())?;
            write_value(out, triple.predicate.as_ref().into())?;
            write_value(out, triple.object.as_ref())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RdfFormat, RdfParser, RdfSerializer};

    fn quads() -> Vec<Quad> {
        let ex = |l: &str| NamedNode::new_unchecked(format!("http://example.com/{l}"));
        let triple = Triple::new(ex("a"), ex("p"), Literal::new_simple_literal("x"));
        vec![
            Quad::new(ex("a"), ex("p"), ex("b"), GraphName::DefaultGraph),
            Quad::new(
                ex("a"),
                ex("p"),
                Literal::new_simple_literal("ünïcödé 𝄞"),
                ex("g"),
            ),
            Quad::new(
                BlankNode::new_unchecked("n1"),
                ex("q"),
                Literal::new_language_tagged_literal("hallo", "de-AT").unwrap(),
                GraphName::DefaultGraph,
            ),
            Quad::new(
                ex("a"),
                ex("q"),
                Literal::new_typed_literal("7", nrese_rdf::vocab::xsd::INTEGER),
                GraphName::BlankNode(BlankNode::new_unchecked("g2")),
            ),
            Quad::new(
                ex("r"),
                ex("reifies"),
                Term::Triple(Box::new(triple)),
                GraphName::DefaultGraph,
            ),
        ]
    }

    #[test]
    fn written_documents_read_back() {
        let mut serializer =
            RdfSerializer::from_format(RdfFormat::BinaryRdf).for_writer(Vec::new());
        for quad in quads() {
            serializer.serialize_quad(&quad).unwrap();
        }
        let bytes = serializer.finish().unwrap();
        assert_eq!(&bytes[..4], b"BRDF");
        let read: Vec<Quad> = RdfParser::from_format(RdfFormat::BinaryRdf)
            .for_slice(&bytes)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(read, quads());
        let streamed: Vec<Quad> = RdfParser::from_format(RdfFormat::BinaryRdf)
            .for_reader(bytes.as_slice())
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(streamed, quads());
        // Repeated IRIs are declared once and referred to.
        let iri = b"http://example.com/a";
        let count = bytes.windows(iri.len()).filter(|w| w == iri).count();
        assert_eq!(count, 2, "once declared, once inside the triple term");
        // Cut short: an error, not a panic.
        let cut = RdfParser::from_format(RdfFormat::BinaryRdf)
            .for_slice(&bytes[..bytes.len() - 5])
            .collect::<Result<Vec<_>, _>>();
        assert!(cut.is_err());
    }

    /// IRIs whose text passes the table's byte bound (`binary-rdf-idtable-bytes`) before its
    /// count does: the later ones are written in full at every use, and the document reads
    /// back the same.
    #[test]
    fn values_past_the_table_bytes_are_written_in_full() {
        let iri =
            |i: usize| NamedNode::new_unchecked(format!("http://e/{i:04}/{}", "x".repeat(1024)));
        let count = 2 * WRITER_TABLE_BYTES / 1024;
        let p = NamedNode::new_unchecked("http://e/p");
        let quads: Vec<Quad> = (0..count)
            .map(|i| Quad::new(iri(i), p.clone(), iri(i), GraphName::DefaultGraph))
            .collect();
        let mut serializer =
            RdfSerializer::from_format(RdfFormat::BinaryRdf).for_writer(Vec::new());
        for quad in &quads {
            serializer.serialize_quad(quad).unwrap();
        }
        let bytes = serializer.finish().unwrap();
        let read: Vec<Quad> = RdfParser::from_format(RdfFormat::BinaryRdf)
            .for_slice(&bytes)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(read, quads);
        let occurrences = |i: usize| {
            let text = iri(i);
            let text = text.as_str().as_bytes();
            bytes.windows(text.len()).filter(|w| w == &text).count()
        };
        assert_eq!(occurrences(0), 1, "the first is declared once");
        assert_eq!(
            occurrences(count - 1),
            2,
            "the last is written in full twice"
        );
    }

    /// A version 1 document as RDF4J 2 wrote it: i32 ids, UTF-16 strings.
    #[test]
    fn version_1_documents_are_read() {
        let mut bytes = b"BRDF".to_vec();
        bytes.extend_from_slice(&1_i32.to_be_bytes());
        let utf16 = |out: &mut Vec<u8>, text: &str| {
            let units: Vec<u16> = text.encode_utf16().collect();
            out.extend_from_slice(&(units.len() as i32).to_be_bytes());
            for unit in units {
                out.extend_from_slice(&unit.to_be_bytes());
            }
        };
        bytes.push(VALUE_DECL);
        bytes.extend_from_slice(&0_i32.to_be_bytes());
        bytes.push(URI_VALUE);
        utf16(&mut bytes, "http://example.com/p");
        bytes.push(STATEMENT);
        bytes.push(URI_VALUE);
        utf16(&mut bytes, "http://example.com/s");
        bytes.push(VALUE_REF);
        bytes.extend_from_slice(&0_i32.to_be_bytes());
        bytes.push(PLAIN_LITERAL_VALUE);
        utf16(&mut bytes, "grüße");
        bytes.push(NULL_VALUE);
        bytes.push(END_OF_DATA);
        let read: Vec<Quad> = RdfParser::from_format(RdfFormat::BinaryRdf)
            .for_slice(&bytes)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(
            read[0].to_string(),
            "<http://example.com/s> <http://example.com/p> \"grüße\""
        );
    }
}
