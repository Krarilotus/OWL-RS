//! SPARQL Query Results XML: written as bytes (the layout `sparesults` writes), read from
//! `quick-xml` events one solution at a time.
//!
//! Reading goes by namespace and local name (Namespaces in XML), so the results namespace
//! may be the default one or have any prefix, elements of other namespaces are never the
//! format's, and a literal's direction is `dir` in the ITS namespace alone. The document
//! is `sparql` holding one `head`, then one `results` or `boolean`, and nothing else.

use std::io::BufRead;
use std::sync::Arc;

use nrese_rdf::vocab::xsd;
use nrese_rdf::{
    BlankNode, Datatype, Literal, MAX_TRIPLE_TERM_DEPTH, NamedNode, NamedOrBlankNodeRef, Term,
    TermRef, Variable,
};
use quick_xml::NsReader;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::{Namespace, NamespaceResolver, ResolveResult};

use crate::error::{QueryResultsParseError, QueryResultsSyntaxError, XmlUnrepresentable};
use crate::triple::{OpenTriple, Part};

const NAMESPACE: &str = "http://www.w3.org/2005/sparql-results#";
const ITS: &str = "http://www.w3.org/2005/11/its";

// ---------------------------------------------------------------------------------------
// Writing

/// `text` with `& < > ' "` escaped and CR as a reference (a raw CR reads as LF, XML 1.0
/// §2.11); a character XML 1.0 can't hold at all (§2.2) is refused.
fn escaped(out: &mut Vec<u8>, text: &str) -> Result<(), XmlUnrepresentable> {
    let bytes = text.as_bytes();
    let mut run = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let entity: &[u8] = match b {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'\'' => b"&apos;",
            b'"' => b"&quot;",
            b'\r' => b"&#13;",
            b'\t' | b'\n' => continue,
            0..=0x1F => return Err(XmlUnrepresentable(char::from(b))),
            // U+FFFE and U+FFFF are EF BF BE and EF BF BF.
            0xEF => match bytes.get(i + 1..i + 3) {
                Some([0xBF, 0xBE]) => return Err(XmlUnrepresentable('\u{FFFE}')),
                Some([0xBF, 0xBF]) => return Err(XmlUnrepresentable('\u{FFFF}')),
                _ => continue,
            },
            _ => continue,
        };
        out.extend_from_slice(&bytes[run..i]);
        out.extend_from_slice(entity);
        run = i + 1;
    }
    out.extend_from_slice(&bytes[run..]);
    Ok(())
}

/// A literal's text: escaped, and whitespace at either end as character references, so
/// that no reader takes it for layout.
fn literal_text(out: &mut Vec<u8>, text: &str) -> Result<(), XmlUnrepresentable> {
    let blank = |c: char| matches!(c, '\t' | '\n' | '\r' | ' ');
    let trimmed = text.trim_matches(blank);
    let reference = |out: &mut Vec<u8>, c: char| {
        out.extend_from_slice(match c {
            '\t' => b"&#9;",
            '\n' => b"&#10;",
            '\r' => b"&#13;",
            _ => b"&#32;",
        });
    };
    let leading = text.len() - text.trim_start_matches(blank).len();
    text[..leading].chars().for_each(|c| reference(out, c));
    escaped(out, trimmed)?;
    if !trimmed.is_empty() {
        let end = leading + trimmed.len();
        text[end..].chars().for_each(|c| reference(out, c));
    }
    Ok(())
}

pub(crate) fn write_boolean(out: &mut Vec<u8>, value: bool) {
    out.extend_from_slice(b"<?xml version=\"1.0\"?><sparql xmlns=\"");
    out.extend_from_slice(NAMESPACE.as_bytes());
    out.extend_from_slice(b"\"><head></head><boolean>");
    out.extend_from_slice(if value { b"true" } else { b"false" });
    out.extend_from_slice(b"</boolean></sparql>");
}

pub(crate) fn write_head(
    out: &mut Vec<u8>,
    variables: &[Variable],
) -> Result<(), XmlUnrepresentable> {
    out.extend_from_slice(b"<?xml version=\"1.0\"?><sparql xmlns=\"");
    out.extend_from_slice(NAMESPACE.as_bytes());
    out.extend_from_slice(b"\"><head>");
    for variable in variables {
        out.extend_from_slice(b"<variable name=\"");
        escaped(out, variable.as_str())?;
        out.extend_from_slice(b"\"/>");
    }
    out.extend_from_slice(b"</head><results>");
    Ok(())
}

/// One `<result>`; on a refusal `out` may hold part of it, which the caller drops.
pub(crate) fn write_row(
    out: &mut Vec<u8>,
    variables: &[Variable],
    row: &[Option<TermRef<'_>>],
) -> Result<(), XmlUnrepresentable> {
    out.extend_from_slice(b"<result>");
    for (variable, value) in variables.iter().zip(row) {
        let Some(value) = value else { continue };
        out.extend_from_slice(b"<binding name=\"");
        escaped(out, variable.as_str())?;
        out.extend_from_slice(b"\">");
        write_term(out, *value)?;
        out.extend_from_slice(b"</binding>");
    }
    out.extend_from_slice(b"</result>");
    Ok(())
}

pub(crate) fn write_end(out: &mut Vec<u8>) {
    out.extend_from_slice(b"</results></sparql>");
}

/// One term element; on a refusal `out` may hold part of it, which the caller drops.
pub(crate) fn write_term(out: &mut Vec<u8>, term: TermRef<'_>) -> Result<(), XmlUnrepresentable> {
    match term {
        TermRef::NamedNode(iri) => {
            out.extend_from_slice(b"<uri>");
            escaped(out, iri.as_str())?;
            out.extend_from_slice(b"</uri>");
        }
        TermRef::BlankNode(b) => {
            out.extend_from_slice(b"<bnode>");
            escaped(out, b.as_str())?;
            out.extend_from_slice(b"</bnode>");
        }
        TermRef::Literal(literal) => {
            out.extend_from_slice(b"<literal");
            if let Some(language) = literal.language() {
                out.extend_from_slice(b" xml:lang=\"");
                escaped(out, language)?;
                out.push(b'"');
                if let Some(direction) = literal.direction() {
                    out.extend_from_slice(b" its:dir=\"");
                    out.extend_from_slice(direction.as_str().as_bytes());
                    out.extend_from_slice(b"\" xmlns:its=\"");
                    out.extend_from_slice(ITS.as_bytes());
                    out.extend_from_slice(b"\" its:version=\"2.0\"");
                }
            } else if literal.datatype() != xsd::STRING {
                out.extend_from_slice(b" datatype=\"");
                escaped(out, literal.datatype().as_str())?;
                out.push(b'"');
            }
            out.push(b'>');
            literal_text(out, literal.value())?;
            out.extend_from_slice(b"</literal>");
        }
        TermRef::Triple(triple) => {
            out.extend_from_slice(b"<triple><subject>");
            write_term(out, NamedOrBlankNodeRef::from(&triple.subject).into())?;
            out.extend_from_slice(b"</subject><predicate>");
            write_term(out, (&triple.predicate).into())?;
            out.extend_from_slice(b"</predicate><object>");
            write_term(out, (&triple.object).into())?;
            out.extend_from_slice(b"</object></triple>");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Reading

fn syntax(message: impl Into<String>) -> QueryResultsParseError {
    QueryResultsSyntaxError::msg(message).into()
}

/// The local part of a qualified name.
fn local(name: &[u8]) -> &[u8] {
    name.iter()
        .position(|&b| b == b':')
        .map_or(name, |i| &name[i + 1..])
}

/// Whether a resolved name is in `namespace`. A declaration's value is as written, so a
/// reference in it (`&#x23;` for `#`) is resolved before comparing.
fn in_namespace(resolved: &ResolveResult<'_>, namespace: &str) -> bool {
    let ResolveResult::Bound(Namespace(value)) = resolved else {
        return false;
    };
    *value == namespace
        || (value.contains('&')
            && quick_xml::escape::unescape(value).is_ok_and(|value| value == namespace))
}

/// A name with an undeclared prefix: not XML with namespaces (Namespaces in XML §5).
fn undeclared(resolved: &ResolveResult<'_>) -> Result<(), QueryResultsParseError> {
    match resolved {
        ResolveResult::Unknown(prefix) => Err(syntax(format!(
            "the undeclared namespace prefix {prefix:?}"
        ))),
        _ => Ok(()),
    }
}

/// The elements of the format, by local name in the results namespace.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    Sparql,
    Head,
    Variable,
    Boolean,
    Results,
    Result,
    Binding,
    Uri,
    Bnode,
    Literal,
    Triple,
    Subject,
    Predicate,
    Object,
    Other,
}

impl Tag {
    fn of(local: &str) -> Self {
        match local.as_bytes() {
            b"sparql" => Self::Sparql,
            b"head" => Self::Head,
            b"variable" => Self::Variable,
            b"boolean" => Self::Boolean,
            b"results" => Self::Results,
            b"result" => Self::Result,
            b"binding" => Self::Binding,
            b"uri" => Self::Uri,
            b"bnode" => Self::Bnode,
            b"literal" => Self::Literal,
            b"triple" => Self::Triple,
            b"subject" => Self::Subject,
            b"predicate" => Self::Predicate,
            b"object" => Self::Object,
            _ => Self::Other,
        }
    }
}

/// What an element or the end of one is, without the layout between them. The name and
/// attributes of a start are kept in the reader's reused buffers until the next item.
enum Item {
    Start(Tag),
    End,
    Eof,
}

/// What the start of a document says.
pub(crate) enum Start {
    Boolean(bool),
    Solutions,
}

/// The attributes of the last element start: names and values one after the other in
/// two buffers, and where each ends. Reused, so reading allocates nothing per element.
#[derive(Default)]
struct Attributes {
    keys: Vec<u8>,
    values: String,
    /// The end of each key in `keys` and of each value in `values`.
    ends: Vec<(usize, usize)>,
    /// Which one is `dir` in the ITS namespace, if any.
    direction: Option<usize>,
}

impl Attributes {
    fn clear(&mut self) {
        self.keys.clear();
        self.values.clear();
        self.ends.clear();
        self.direction = None;
    }

    /// The value of `dir` in the ITS namespace.
    fn direction(&self) -> Option<&str> {
        let i = self.direction?;
        let start = i.checked_sub(1).map_or(0, |j| self.ends[j].1);
        Some(&self.values[start..self.ends[i].1])
    }

    fn iter(&self) -> impl Iterator<Item = (&[u8], &str)> {
        let mut start = (0, 0);
        self.ends.iter().map(move |&(key, value)| {
            let item = (&self.keys[start.0..key], &self.values[start.1..value]);
            start = (key, value);
            item
        })
    }

    fn get(&self, name: &[u8]) -> Option<&str> {
        self.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value)
    }

    fn read(
        &mut self,
        start: &BytesStart<'_>,
        resolver: &NamespaceResolver,
    ) -> Result<(), QueryResultsParseError> {
        self.clear();
        for attribute in start.attributes().with_checks(true) {
            let attribute = attribute.map_err(|e| syntax(format!("a malformed attribute: {e}")))?;
            let value = attribute
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|e| syntax(format!("an invalid attribute value: {e}")))?;
            let key = attribute.key.as_ref().as_bytes();
            // Unprefixed attributes are in no namespace, and `xml:`/`xmlns:` are fixed:
            // only the other prefixed ones are resolved.
            if key.contains(&b':') && !key.starts_with(b"xml:") && !key.starts_with(b"xmlns:") {
                let (namespace, name) = resolver.resolve_attribute(attribute.key);
                undeclared(&namespace)?;
                if name.as_ref() == "dir" && in_namespace(&namespace, ITS) {
                    if self.direction.is_some() {
                        return Err(syntax("its:dir twice on one element"));
                    }
                    self.direction = Some(self.ends.len());
                }
            }
            self.keys.extend_from_slice(key);
            self.values.push_str(&value);
            self.ends.push((self.keys.len(), self.values.len()));
        }
        Ok(())
    }
}

/// Solutions read from an XML document.
pub(crate) struct XmlSolutions<R: BufRead> {
    reader: NsReader<R>,
    buffer: Vec<u8>,
    /// The name of the last element start.
    name: Vec<u8>,
    attributes: Attributes,
    variables: Arc<[Variable]>,
    done: bool,
}

impl<R: BufRead> XmlSolutions<R> {
    /// Reads up to the first result (or the whole document, for a boolean).
    pub(crate) fn start(input: R) -> Result<(Start, Self), QueryResultsParseError> {
        let mut reader = NsReader::from_reader(input);
        let config = reader.config_mut();
        config.expand_empty_elements = true;
        config.check_end_names = true;
        let mut this = Self {
            reader,
            buffer: Vec::new(),
            name: Vec::new(),
            attributes: Attributes::default(),
            variables: Arc::from(Vec::new()),
            done: false,
        };
        if !matches!(this.item()?, Item::Start(Tag::Sparql)) {
            return Err(syntax("expected <sparql> in the results namespace"));
        }
        if !matches!(this.item()?, Item::Start(Tag::Head)) {
            return Err(syntax("expected <head> first in <sparql>"));
        }
        let mut variables = Vec::new();
        loop {
            match this.item()? {
                Item::Start(tag) => {
                    if tag == Tag::Variable {
                        let name = this
                            .attributes
                            .get(b"name")
                            .ok_or_else(|| syntax("<variable> without name"))?;
                        let variable = Variable::new(name)
                            .map_err(|e| syntax(format!("an invalid variable: {e}")))?;
                        if variables.contains(&variable) {
                            return Err(syntax(format!("the variable {variable} twice")));
                        }
                        variables.push(variable);
                    }
                    this.skip()?;
                }
                Item::End => break,
                Item::Eof => return Err(syntax("the document ends in <head>")),
            }
        }
        match this.item()? {
            Item::Start(Tag::Boolean) => {
                let text = this.text()?;
                let value = match text.trim() {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    other => return Err(syntax(format!("not a boolean: {other:?}"))),
                };
                this.finish()?;
                Ok((Start::Boolean(value), this))
            }
            Item::Start(Tag::Results) => {
                this.variables = variables.into();
                Ok((Start::Solutions, this))
            }
            _ => Err(syntax("expected <results> or <boolean> after <head>")),
        }
    }

    pub(crate) fn variables(&self) -> &Arc<[Variable]> {
        &self.variables
    }

    /// The next solution's values, or `None` after the last.
    pub(crate) fn next_row(&mut self) -> Result<Option<Vec<Option<Term>>>, QueryResultsParseError> {
        if self.done {
            return Ok(None);
        }
        loop {
            match self.item()? {
                Item::Start(Tag::Result) => break,
                Item::Start(_) => self.skip()?,
                Item::End => {
                    // </results>: the rest of the document.
                    self.done = true;
                    self.finish()?;
                    return Ok(None);
                }
                Item::Eof => return Err(syntax("the document ends in <results>")),
            }
        }
        let mut row = vec![None; self.variables.len()];
        // Bindings usually come in the variables' order: try the next one first.
        let mut next = 0;
        loop {
            match self.item()? {
                Item::Start(Tag::Binding) => {
                    let variable = self
                        .attributes
                        .get(b"name")
                        .ok_or_else(|| syntax("<binding> without name"))?;
                    let i = match self.variables.get(next) {
                        Some(v) if v.as_str() == variable => next,
                        _ => self
                            .variables
                            .iter()
                            .position(|v| v.as_str() == variable)
                            .ok_or_else(|| {
                                syntax(format!("the variable {variable} isn't in <head>"))
                            })?,
                    };
                    next = i + 1;
                    let term = self.term_element()?;
                    match self.item()? {
                        Item::End => {}
                        _ => return Err(syntax("more than one term in a <binding>")),
                    }
                    if row[i].replace(term).is_some() {
                        return Err(syntax(format!(
                            "the variable {} twice in a result",
                            self.variables[i]
                        )));
                    }
                }
                Item::Start(_) => self.skip()?,
                Item::End => return Ok(Some(row)),
                Item::Eof => return Err(syntax("the document ends in <result>")),
            }
        }
    }

    /// The next term element and its content.
    fn term_element(&mut self) -> Result<Term, QueryResultsParseError> {
        match self.item()? {
            Item::Start(Tag::Triple) => self.triple(),
            Item::Start(tag) => self.leaf(tag),
            _ => Err(syntax("expected a term")),
        }
    }

    /// The triple term whose `<triple>` was read, to its end.
    fn triple(&mut self) -> Result<Term, QueryResultsParseError> {
        let mut triple = OpenTriple::default();
        // The triples around this one.
        let mut open: Vec<OpenTriple> = Vec::new();
        loop {
            // A term, and with it the part it is of the triple at hand.
            let term = match self.item()? {
                Item::Start(part) => {
                    triple.next = match part {
                        Tag::Subject => Part::Subject,
                        Tag::Predicate => Part::Predicate,
                        Tag::Object => Part::Object,
                        _ => return Err(syntax("an unknown part of a triple")),
                    };
                    match self.item()? {
                        Item::Start(Tag::Triple) => {
                            if open.len() + 1 >= MAX_TRIPLE_TERM_DEPTH {
                                return Err(syntax("triple terms nested too deeply"));
                            }
                            open.push(std::mem::take(&mut triple));
                            continue;
                        }
                        Item::Start(tag) => self.leaf(tag)?,
                        _ => return Err(syntax("expected a term")),
                    }
                }
                Item::End => {
                    let term = triple.close().map_err(syntax)?;
                    let Some(outer) = open.pop() else {
                        return Ok(term);
                    };
                    triple = outer;
                    term
                }
                Item::Eof => return Err(syntax("the document ends in <triple>")),
            };
            if !matches!(self.item()?, Item::End) {
                return Err(syntax("more than one term in a part of a triple"));
            }
            triple.put(term);
        }
    }

    /// The term of an element that holds no other, after its start.
    fn leaf(&mut self, tag: Tag) -> Result<Term, QueryResultsParseError> {
        Ok(match tag {
            Tag::Uri => NamedNode::new(self.text()?)
                .map_err(|e| syntax(format!("an invalid IRI: {e}")))?
                .into(),
            Tag::Bnode => BlankNode::new(self.text()?)
                .map_err(|e| syntax(format!("an invalid blank node: {e}")))?
                .into(),
            Tag::Literal => {
                // The attributes before the text: reading it doesn't touch them, but they
                // are needed owned anyway.
                let language = self.attributes.get(b"xml:lang").map(str::to_owned);
                let direction = self.attributes.direction().map(str::parse);
                let datatype = self.attributes.get(b"datatype").map(str::to_owned);
                let value = self.text()?;
                match (language, direction, datatype) {
                    (Some(language), Some(direction), _) => {
                        let direction = direction
                            .map_err(|e: nrese_rdf::TermParseError| syntax(e.to_string()))?;
                        Literal::new_directional_language_tagged_literal(value, language, direction)
                            .map_err(|e| syntax(e.to_string()))?
                            .into()
                    }
                    (Some(language), None, _) => {
                        Literal::new_language_tagged_literal(value, language)
                            .map_err(|e| syntax(e.to_string()))?
                            .into()
                    }
                    (None, _, Some(datatype)) => {
                        let datatype = NamedNode::new(datatype)
                            .map_err(|e| syntax(format!("an invalid datatype: {e}")))?;
                        let datatype = Datatype::new(datatype)
                            .map_err(|_| syntax("a language-string datatype without xml:lang"))?;
                        Literal::new_typed_literal(value, datatype).into()
                    }
                    (None, _, None) => Literal::new_simple_literal(value).into(),
                }
            }
            _ => {
                return Err(syntax(format!(
                    "an unknown term <{}>",
                    String::from_utf8_lossy(local(&self.name))
                )));
            }
        })
    }

    /// The next element start or end, skipping layout, comments and processing
    /// instructions.
    fn item(&mut self) -> Result<Item, QueryResultsParseError> {
        loop {
            self.buffer.clear();
            match self.reader.read_event_into(&mut self.buffer)? {
                Event::Start(start) => {
                    self.name.clear();
                    self.name
                        .extend_from_slice(start.name().as_ref().as_bytes());
                    let resolver = self.reader.resolver();
                    let (namespace, local) = resolver.resolve_element(start.name());
                    undeclared(&namespace)?;
                    let tag = if in_namespace(&namespace, NAMESPACE) {
                        Tag::of(local.as_ref())
                    } else {
                        Tag::Other
                    };
                    self.attributes.read(&start, resolver)?;
                    return Ok(Item::Start(tag));
                }
                Event::End(_) => return Ok(Item::End),
                Event::Eof => return Ok(Item::Eof),
                Event::Text(text) => {
                    if !text.bytes().all(|b| b.is_ascii_whitespace()) {
                        return Err(syntax("text where only elements may stand"));
                    }
                }
                Event::CData(_) | Event::GeneralRef(_) => {
                    return Err(syntax("text where only elements may stand"));
                }
                _ => {}
            }
        }
    }

    /// The text up to the end of the current element (references resolved).
    fn text(&mut self) -> Result<String, QueryResultsParseError> {
        let mut out = String::new();
        loop {
            self.buffer.clear();
            match self.reader.read_event_into(&mut self.buffer)? {
                Event::Text(text) => {
                    let text = text.xml10_content();
                    if out.is_empty() {
                        // Most terms are one piece of text: take it without a copy when
                        // it is already owned.
                        out = text.into_owned();
                    } else {
                        out.push_str(&text);
                    }
                }
                Event::CData(data) => out.push_str(&data.xml10_content()),
                Event::GeneralRef(reference) => match reference.resolve_char_ref() {
                    Ok(Some(c)) => out.push(c),
                    Ok(None) => {
                        let name = reference.xml10_content();
                        out.push_str(match name.as_ref() {
                            "lt" => "<",
                            "gt" => ">",
                            "amp" => "&",
                            "apos" => "'",
                            "quot" => "\"",
                            other => return Err(syntax(format!("an undeclared entity &{other};"))),
                        });
                    }
                    Err(e) => return Err(syntax(format!("an invalid character reference: {e}"))),
                },
                Event::End(_) => {
                    // Grown piece by piece, it has more room than text: a copy hasn't. Shrunk, it
                    // may stay in the block it had.
                    return Ok(match out.capacity() > out.len() {
                        true => out.as_str().to_owned(),
                        false => out,
                    });
                }
                Event::Start(_) => return Err(syntax("an element inside a term's text")),
                Event::Eof => return Err(syntax("the document ends in a term")),
                _ => {}
            }
        }
    }

    /// Skips the rest of the current element.
    fn skip(&mut self) -> Result<(), QueryResultsParseError> {
        let mut depth = 1_usize;
        loop {
            self.buffer.clear();
            match self.reader.read_event_into(&mut self.buffer)? {
                Event::Start(_) => depth += 1,
                Event::End(_) => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Event::Eof => return Err(syntax("the document ends inside an element")),
                _ => {}
            }
        }
    }

    /// The rest of the document after `<results>` or `<boolean>`: the end of `<sparql>`
    /// and nothing more.
    fn finish(&mut self) -> Result<(), QueryResultsParseError> {
        match self.item()? {
            Item::End => {}
            Item::Start(_) => return Err(syntax("an element after <results> or <boolean>")),
            Item::Eof => return Err(syntax("the document ends inside <sparql>")),
        }
        match self.item()? {
            Item::Eof => Ok(()),
            _ => Err(syntax("content after </sparql>")),
        }
    }
}
