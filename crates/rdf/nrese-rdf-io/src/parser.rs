//! The parser: settings, then a document from a slice, a reader, or in chunks for parsing
//! in parallel.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Take};
use std::path::Path;

use memchr::memchr2;
use nrese_rdf::{GraphName, Iri, IriParseError, Quad, QuadRef, Term};

use crate::binary::BinaryParser;
use crate::blank::{BlankNodes, NameKey};
use crate::error::{RdfParseError, RdfSyntaxError, TextPosition};
use crate::format::RdfFormat;
use crate::input::{Before, Lines};
use crate::jsonld::JsonLdOptions;
use crate::jsonld::parser::{JsonLdParser, JsonLdSettings};
use crate::ntriples::LineParser;
use crate::rdfxml::{RdfXmlParser, RdfXmlSettings};
use crate::repair::{LanguageStrings, as_plain};
use crate::turtle::split::{Cut, Skim, Skimmer, directives_before};
use crate::turtle::{TurtleParser, TurtleSettings};

/// How to read a document: its format, and the settings that apply to every format.
///
/// **Triple-term depth is unchecked in Turtle and TriG.** Their reader bounds the nesting a
/// document writes ([`Self::with_max_nesting`]); it doesn't hold what it reads to
/// [`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`]. An annotation reifies its statement with a triple
/// term around the statement's object, a level deeper than that object: around an object
/// written at the ceiling, a term one level past it, which the reader passes on as it is, as
/// the standard allows; so does a written term under a nesting limit raised past the ceiling.
/// A consumer that holds terms to the ceiling checks each quad it takes
/// ([`nrese_rdf::check_term_depth`]); a store refuses such a quad at the quad, on every route
/// that writes to it.
#[derive(Debug, Clone)]
pub struct RdfParser {
    format: RdfFormat,
    base_iri: Option<Iri<String>>,
    default_graph: GraphName,
    without_named_graphs: bool,
    blank_nodes: BlankNodes,
    unnamed_key: NameKey,
    unchecked: bool,
    language_strings: LanguageStrings,
    max_nesting: usize,
    json_ld: JsonLdOptions,
    recover: bool,
}

/// How deep `[ … ]` and `( … )` may nest in Turtle and TriG by default: far beyond real
/// data (lists are flat), and safe for the stack of any thread, debug builds included.
const MAX_NESTING: usize = 128;

impl RdfParser {
    pub fn from_format(format: RdfFormat) -> Self {
        Self {
            format,
            base_iri: None,
            default_graph: GraphName::DefaultGraph,
            without_named_graphs: false,
            blank_nodes: BlankNodes::AsWritten,
            unnamed_key: NameKey::Random,
            unchecked: false,
            language_strings: LanguageStrings::default(),
            max_nesting: MAX_NESTING,
            json_ld: JsonLdOptions::default(),
            recover: false,
        }
    }

    pub fn format(&self) -> RdfFormat {
        self.format
    }

    /// The base IRI relative IRIs are resolved against (formats that have them).
    pub fn with_base_iri(mut self, base_iri: impl Into<String>) -> Result<Self, IriParseError> {
        self.base_iri = Some(Iri::parse(base_iri.into())?);
        Ok(self)
    }

    /// The graph for statements the document puts in the default graph.
    pub fn with_default_graph(mut self, graph: impl Into<GraphName>) -> Self {
        self.default_graph = graph.into();
        self
    }

    /// A statement in a named graph is an error (for a payload that is one graph).
    pub fn without_named_graphs(mut self) -> Self {
        self.without_named_graphs = true;
        self
    }

    /// Fresh blank nodes for this document: a label means the same node throughout the
    /// document, and another one than in any other document.
    pub fn rename_blank_nodes(mut self) -> Self {
        self.blank_nodes = BlankNodes::fresh();
        self
    }

    /// Names the nodes a document gives no label (`[]`, a list's cells, a JSON-LD node object
    /// without an `@id`) from `key`, where by default a key random for each document does; and so
    /// a label N-Triples can't write, or that begins as these names do. With its labels as
    /// written, the same document read whole with the same key has the same names, in every
    /// version of this library; two documents read with one key share them. A document read in
    /// parts doesn't take the key.
    pub fn with_unnamed_key(mut self, key: u128) -> Self {
        self.unnamed_key = NameKey::Given(key);
        self
    }

    /// The names of a store's startup preload, for it alone: it reads its ontology file again at each
    /// start, into a store that holds the names of the last one, of an earlier version too. As they
    /// have always been: JSON-LD's node objects without an `@id` are counted from `jg0`, and its
    /// labels that begin with `j` or that N-Triples can't write become `jx` and their bytes in
    /// hexadecimal; Binary RDF's labels stay whatever they are, one N-Triples can't write too. The
    /// other formats' nodes without a label, and an RDF/XML `rdf:nodeID` that N-Triples can't
    /// write, are named from `key`, the file's own.
    pub fn with_preload_names(mut self, key: u128) -> Self {
        self.unnamed_key = NameKey::Preload(key);
        self
    }

    /// Takes IRIs as they are written, without checking they are well formed: faster, for
    /// input known to be valid.
    pub fn unchecked(mut self) -> Self {
        self.unchecked = true;
        self
    }

    /// Goes on after a syntax error: the error is returned, the statements after it follow.
    /// Turtle and TriG skip the rest of the statement (up to the `.` ending it, or the `}`
    /// ending its graph block); RDF/XML skips the rest of the outermost node element the
    /// error is in, unless the XML isn't well-formed; JSON-LD skips an element of a
    /// top-level array (or of a top-level object's `@graph` array) that fails to expand,
    /// unless the JSON is malformed. N-Triples and N-Quads go on after a bad line anyway;
    /// other formats stop at the first error. A read error always stops. An error the
    /// document ends with says so ([`RdfParseError::ends_document`]), and where the input
    /// ended inside a statement (the last line of N-Triples or N-Quads without its line end,
    /// a Turtle or TriG statement that recovery finds no end of), that it may be cut off.
    pub fn recovering(mut self) -> Self {
        self.recover = true;
        self
    }

    /// For a file an earlier version wrote: `"x"^^rdf:langString` or `rdf:dirLangString`
    /// without its language tag, which is no literal and else a syntax error, is read as the
    /// plain string `"x"`, inside triple terms too. As the statement after it is asked for,
    /// `report` gets up to 100 characters each of such a statement's subject and predicate, as
    /// N-Triples writes them, and of the literal's text, then the datatype (no graph, no triple
    /// terms around it), and the byte the reader had reached after the statement (JSON-LD: none).
    pub fn repairing(
        mut self,
        report: impl Fn(String, Option<u64>) + Send + Sync + 'static,
    ) -> Self {
        self.language_strings = LanguageStrings::repaired_with(Box::new(report));
        self
    }

    /// How deep blank node property lists and collections may nest (Turtle, TriG): deeper
    /// input is an error rather than a risk to the stack. 128 by default; parsing is
    /// recursive, so a higher limit needs a thread with a stack to match.
    pub fn with_max_nesting(mut self, depth: usize) -> Self {
        self.max_nesting = depth;
        self
    }

    /// The JSON-LD settings: processing mode, `rdfDirection`, an expand context, and the
    /// loader of remote contexts (none by default).
    pub fn with_json_ld_options(mut self, options: JsonLdOptions) -> Self {
        self.json_ld = options;
        self
    }

    /// Parses `bytes`.
    pub fn for_slice(self, bytes: &[u8]) -> QuadParser<'_, io::Empty> {
        match self.format {
            RdfFormat::N3 => {
                let settings = self.turtle_settings();
                self.wrap(Inner::N3(TurtleParser::from_slice(bytes, settings), None))
            }
            RdfFormat::JsonLd => {
                let settings = self.json_ld_settings();
                self.wrap(Inner::JsonLd(Box::new(JsonLdParser::new(
                    Cow::Borrowed(bytes),
                    settings,
                ))))
            }
            RdfFormat::Turtle | RdfFormat::TriG => {
                let settings = self.turtle_settings();
                self.wrap(Inner::Turtle(TurtleParser::from_slice(bytes, settings)))
            }
            RdfFormat::RdfXml => {
                let settings = self.rdf_xml_settings();
                self.wrap(Inner::RdfXmlSlice(RdfXmlParser::new(bytes, settings)))
            }
            RdfFormat::BinaryRdf => {
                let parser = BinaryParser::new(
                    bytes,
                    self.blank_nodes.clone(),
                    self.unnamed_key,
                    self.unchecked,
                    self.language_strings.clone(),
                );
                self.wrap(Inner::BinarySlice(parser))
            }
            _ => self.parser(Lines::from_slice(bytes, 0)),
        }
    }

    /// Parses what `reader` gives (buffered here: an unbuffered reader is fine).
    pub fn for_reader<R: Read>(self, reader: R) -> QuadParser<'static, R> {
        match self.format {
            RdfFormat::N3 => {
                let settings = self.turtle_settings();
                self.wrap(Inner::N3(TurtleParser::from_reader(reader, settings), None))
            }
            RdfFormat::JsonLd => {
                let settings = self.json_ld_settings();
                self.wrap(Inner::JsonLdReader(Some((reader, settings)), None))
            }
            RdfFormat::Turtle | RdfFormat::TriG => {
                let settings = self.turtle_settings();
                self.wrap(Inner::Turtle(TurtleParser::from_reader(reader, settings)))
            }
            RdfFormat::RdfXml => {
                let settings = self.rdf_xml_settings();
                self.wrap(Inner::RdfXmlReader(RdfXmlParser::new(
                    BufReader::new(reader),
                    settings,
                )))
            }
            RdfFormat::BinaryRdf => {
                let parser = BinaryParser::new(
                    BufReader::new(reader),
                    self.blank_nodes.clone(),
                    self.unnamed_key,
                    self.unchecked,
                    self.language_strings.clone(),
                );
                self.wrap(Inner::BinaryReader(parser))
            }
            _ => self.parser(Lines::from_reader(reader, 0)),
        }
    }

    fn turtle_settings(&self) -> TurtleSettings {
        TurtleSettings {
            trig: self.format == RdfFormat::TriG,
            base: self.base_iri.clone(),
            blank_nodes: self.blank_nodes.clone(),
            unnamed_key: self.unnamed_key,
            unchecked: self.unchecked,
            language_strings: self.language_strings.clone(),
            max_depth: self.max_nesting,
            n3: self.format == RdfFormat::N3,
            recover: self.recover,
        }
    }

    fn json_ld_settings(&self) -> JsonLdSettings {
        JsonLdSettings {
            base: self.base_iri.clone(),
            blank_nodes: self.blank_nodes.clone(),
            unnamed_key: self.unnamed_key,
            unchecked: self.unchecked,
            language_strings: self.language_strings.clone(),
            max_depth: self.max_nesting,
            options: self.json_ld.clone(),
            recover: self.recover,
        }
    }

    fn rdf_xml_settings(&self) -> RdfXmlSettings {
        RdfXmlSettings {
            base: self.base_iri.clone(),
            blank_nodes: self.blank_nodes.clone(),
            unnamed_key: self.unnamed_key,
            unchecked: self.unchecked,
            language_strings: self.language_strings.clone(),
            recover: self.recover,
        }
    }

    fn wrap<'a, R: Read>(self, inner: Inner<'a, R>) -> QuadParser<'a, R> {
        // The formats that go on after a syntax error (see `recovering`).
        let recovers = match self.format {
            RdfFormat::NTriples | RdfFormat::NQuads => true,
            RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::RdfXml | RdfFormat::JsonLd => {
                self.recover
            }
            _ => false,
        };
        QuadParser {
            inner,
            default_graph: self.default_graph,
            without_named_graphs: self.without_named_graphs,
            recovers,
            done: false,
            language_strings: self.language_strings,
            repaired: None,
        }
    }

    /// `bytes` in up to `parts` chunks that parse independently, for parsing in parallel:
    /// N-Triples and N-Quads cut at line ends; Turtle and TriG at statement ends found by
    /// a skim of the document (exact, see `crate::turtle::split`), each chunk starting
    /// with the prefixes and base in force there. With renamed blank nodes, every chunk
    /// names a label alike.
    pub fn split_slice_for_parallel_parsing(
        self,
        bytes: &[u8],
        parts: usize,
    ) -> Result<Vec<QuadParser<'_, io::Empty>>, RdfParseError> {
        if matches!(self.format, RdfFormat::Turtle | RdfFormat::TriG) {
            let trig = self.format == RdfFormat::TriG;
            let mut skimmer = Skimmer::new(bytes.len() as u64, parts, trig);
            skimmer.feed(bytes);
            let skim = skimmer.finish();
            return self.turtle_chunks(bytes, &skim, &skim.cuts);
        }
        self.line_based()?;
        let bounds = boundaries(bytes.len() as u64, parts, |at| {
            Ok(memchr2(b'\n', b'\r', &bytes[at as usize..])
                .map_or(bytes.len() as u64, |i| at + i as u64 + 1))
        })?;
        Ok(bounds
            .windows(2)
            .map(|w| {
                let (start, end) = (w[0] as usize, w[1] as usize);
                self.clone().parser(
                    Lines::from_slice(&bytes[start..end], w[0]).after(Before::Bytes(bytes, start)),
                )
            })
            .collect())
    }

    /// Turtle or TriG `bytes` in chunks starting at `cuts` (cuts of `skim`, the skim of
    /// `bytes`), each starting with the directives in force there.
    fn turtle_chunks<'b>(
        &self,
        bytes: &'b [u8],
        skim: &Skim,
        cuts: &[Cut],
    ) -> Result<Vec<QuadParser<'b, io::Empty>>, RdfParseError> {
        let mut starts = vec![Cut::START];
        starts.extend(cuts.iter().copied());
        let mut parsers = Vec::with_capacity(starts.len());
        for (i, &cut) in starts.iter().enumerate() {
            let end = starts.get(i + 1).map_or(bytes.len() as u64, |s| s.offset);
            let parser = TurtleParser::from_slice(
                &bytes[cut.offset as usize..end as usize],
                self.turtle_settings(),
            )
            .for_chunk(cut, &directives_before(skim, cut.offset))?;
            parsers.push(self.clone().wrap(Inner::Turtle(parser)));
        }
        Ok(parsers)
    }

    /// The file at `path` in up to `parts` chunks that parse independently, each read
    /// through its own handle (see [`RdfParser::split_slice_for_parallel_parsing`]).
    pub fn split_file_for_parallel_parsing(
        self,
        path: &Path,
        parts: usize,
    ) -> Result<Vec<QuadParser<'static, Take<BufReader<File>>>>, RdfParseError> {
        if matches!(self.format, RdfFormat::Turtle | RdfFormat::TriG) {
            // The skim reads the file once, in large pieces.
            let mut file = BufReader::with_capacity(1 << 20, File::open(path)?);
            let length = file.get_ref().metadata()?.len();
            let trig = self.format == RdfFormat::TriG;
            let mut skimmer = Skimmer::new(length, parts, trig);
            let mut buffer = vec![0_u8; 1 << 20];
            loop {
                let read = file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                skimmer.feed(&buffer[..read]);
            }
            let skim = skimmer.finish();
            let mut starts = vec![Cut::START];
            starts.extend(skim.cuts.iter().copied());
            let mut parsers = Vec::with_capacity(starts.len());
            for (i, &cut) in starts.iter().enumerate() {
                let end = starts.get(i + 1).map_or(length, |s| s.offset);
                let mut file = File::open(path)?;
                file.seek(SeekFrom::Start(cut.offset))?;
                let reader = BufReader::with_capacity(256 * 1024, file).take(end - cut.offset);
                let parser = TurtleParser::from_reader(reader, self.turtle_settings())
                    .for_chunk(cut, &directives_before(&skim, cut.offset))?;
                parsers.push(self.clone().wrap(Inner::Turtle(parser)));
            }
            return Ok(parsers);
        }
        self.line_based()?;
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        let mut probe = [0_u8; 4096];
        let bounds = boundaries(length, parts, |at| {
            // The first line end at or after `at`.
            file.seek(SeekFrom::Start(at))?;
            let mut position = at;
            loop {
                let read = file.read(&mut probe)?;
                if read == 0 {
                    return Ok(length);
                }
                if let Some(i) = memchr2(b'\n', b'\r', &probe[..read]) {
                    return Ok(position + i as u64 + 1);
                }
                position += read as u64;
            }
        })?;
        bounds
            .windows(2)
            .map(|w| {
                let mut file = File::open(path)?;
                file.seek(SeekFrom::Start(w[0]))?;
                let reader = BufReader::with_capacity(256 * 1024, file).take(w[1] - w[0]);
                Ok(self.clone().parser(
                    Lines::from_reader(reader, w[0]).after(Before::File(path.to_path_buf(), w[0])),
                ))
            })
            .collect()
    }

    fn line_based(&self) -> Result<(), RdfParseError> {
        match self.format {
            RdfFormat::NTriples | RdfFormat::NQuads => Ok(()),
            other => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{other} can't be split for parallel parsing"),
            )
            .into()),
        }
    }

    fn parser<'a, R: Read>(self, lines: Lines<'a, R>) -> QuadParser<'a, R> {
        let inner = match self.format {
            RdfFormat::NTriples | RdfFormat::NQuads => Inner::Lines {
                lines,
                parser: LineParser::new(
                    self.format == RdfFormat::NQuads,
                    self.unchecked,
                    self.blank_nodes.clone(),
                    self.language_strings.clone(),
                ),
            },
            other => Inner::Unsupported(Some(other)),
        };
        self.wrap(inner)
    }
}

/// Chunk bounds: `0`, a line end at or after each `length × k / parts`, then `length`.
fn boundaries(
    length: u64,
    parts: usize,
    mut line_end_from: impl FnMut(u64) -> io::Result<u64>,
) -> io::Result<Vec<u64>> {
    let parts = parts.max(1) as u64;
    let mut bounds = vec![0];
    for k in 1..parts {
        let nominal = length * k / parts;
        let last = *bounds.last().unwrap_or(&0);
        if nominal <= last {
            continue;
        }
        let at = line_end_from(nominal)?;
        if at > last && at < length {
            bounds.push(at);
        }
    }
    bounds.push(length);
    Ok(bounds)
}

// One per parser, never in a collection: boxing the large variant would only add an
// indirection on the hot path.
enum Inner<'a, R: Read> {
    Lines {
        lines: Lines<'a, R>,
        parser: LineParser,
    },
    Turtle(TurtleParser<'a, R>),
    /// N3 read as RDF: the current quad, owned (N3 statements are converted one by one).
    N3(TurtleParser<'a, R>, Option<Quad>),
    RdfXmlSlice(RdfXmlParser<&'a [u8]>),
    RdfXmlReader(RdfXmlParser<BufReader<R>>),
    BinarySlice(BinaryParser<&'a [u8]>),
    BinaryReader(BinaryParser<BufReader<R>>),
    JsonLd(Box<JsonLdParser<'a>>),
    /// JSON-LD from a reader: read whole at the first call (see [`crate::jsonld`]).
    JsonLdReader(
        Option<(R, JsonLdSettings)>,
        Option<Box<JsonLdParser<'static>>>,
    ),
    /// A format this crate doesn't read yet: one error, then the end.
    Unsupported(Option<RdfFormat>),
}

impl<R: Read> Inner<'_, R> {
    /// The byte the reader had reached after the statement handed out last.
    fn end(&self) -> Option<u64> {
        match self {
            Self::Lines { lines, .. } => Some(lines.end()),
            Self::Turtle(parser) | Self::N3(parser, _) => Some(parser.offset()),
            Self::RdfXmlSlice(parser) => Some(parser.offset()),
            Self::RdfXmlReader(parser) => Some(parser.offset()),
            Self::BinarySlice(parser) => Some(parser.offset),
            Self::BinaryReader(parser) => Some(parser.offset),
            Self::JsonLd(_) | Self::JsonLdReader(..) | Self::Unsupported(_) => None,
        }
    }
}

/// The quads of one document. [`QuadParser::next_ref`] borrows each quad from the parser's
/// buffers (no allocation per term); as an `Iterator` it gives owned quads.
pub struct QuadParser<'a, R: Read> {
    inner: Inner<'a, R>,
    default_graph: GraphName,
    without_named_graphs: bool,
    /// Whether the format goes on after a syntax error.
    recovers: bool,
    /// After an error that stops the document: nothing more.
    done: bool,
    language_strings: LanguageStrings,
    /// Where the current quad was repaired ([`RdfParser::repairing`]): its start as it was
    /// read, and the object it is given out with.
    repaired: Option<(String, Term)>,
}

impl<R: Read> QuadParser<'_, R> {
    /// The next quad, borrowed until the next call; `None` at the end. A read error always
    /// ends the document, and so does a syntax error unless the format goes on after one
    /// ([`RdfParser::recovering`]), whichever layer found it.
    pub fn next_ref(&mut self) -> Option<Result<QuadRef<'_>, RdfParseError>> {
        let Self {
            inner,
            default_graph,
            without_named_graphs,
            recovers,
            done,
            language_strings,
            repaired,
        } = self;
        if repaired.is_some() {
            tell(inner, language_strings, repaired);
        }
        if *done {
            return None;
        }
        match next_quad(inner, default_graph, *without_named_graphs) {
            // The error ends the document if the format or the parser goes no further: it
            // says so, for a consumer that would otherwise skip it.
            Some(Err(error)) => {
                *done = error.ends_document() || !*recovers;
                Some(Err(error.ending(*done, false)))
            }
            Some(Ok(quad)) if language_strings.found() => Some(Ok(as_plain(quad, repaired))),
            step => step,
        }
    }

    /// The byte the reader had reached after the statement handed out last (JSON-LD: none). In
    /// RDF/XML the end of the tag that completed it, so an error's own place tells which
    /// statements stand before it.
    pub fn reached(&self) -> Option<u64> {
        self.inner.end()
    }

    /// What N-Triples, N-Quads, Turtle or TriG is read from (other formats and slices: none).
    pub fn reader(&self) -> Option<&R> {
        match &self.inner {
            Inner::Lines { lines, .. } => lines.reader(),
            Inner::Turtle(parser) => parser.reader(),
            _ => None,
        }
    }
}

/// Reports the statement handed out last, which was repaired. Like [`as_plain`] it stays out of
/// [`QuadParser::next_ref`], so that this is built into its caller's loop.
#[cold]
#[inline(never)]
fn tell<R: Read>(
    inner: &Inner<'_, R>,
    language_strings: &LanguageStrings,
    repaired: &mut Option<(String, Term)>,
) {
    if let Some((start, _)) = repaired.take() {
        language_strings.report(start, inner.end());
    }
}

/// The next quad of `inner`, in the graph the settings say.
fn next_quad<'p, R: Read>(
    inner: &'p mut Inner<'_, R>,
    default_graph: &'p GraphName,
    without_named_graphs: bool,
) -> Option<Result<QuadRef<'p>, RdfParseError>> {
    let (quad, at) = match inner {
        Inner::Unsupported(format) => {
            let format = format.take()?;
            return Some(Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("reading {format} is not implemented yet"),
            )
            .into()));
        }
        Inner::RdfXmlSlice(parser) => match parser.advance() {
            Ok(true) => (parser.current.as_ref()?.as_ref(), TextPosition::default()),
            Ok(false) => return None,
            Err(error) => return Some(Err(error)),
        },
        Inner::RdfXmlReader(parser) => match parser.advance() {
            Ok(true) => (parser.current.as_ref()?.as_ref(), TextPosition::default()),
            Ok(false) => return None,
            Err(error) => return Some(Err(error)),
        },
        Inner::BinarySlice(parser) => match parser.advance() {
            Ok(true) => (parser.current.as_ref()?.as_ref(), TextPosition::default()),
            Ok(false) => return None,
            Err(error) => return Some(Err(error)),
        },
        Inner::BinaryReader(parser) => match parser.advance() {
            Ok(true) => (parser.current.as_ref()?.as_ref(), TextPosition::default()),
            Ok(false) => return None,
            Err(error) => return Some(Err(error)),
        },
        Inner::JsonLd(parser) => match parser.next_ref()? {
            Ok(quad) => (quad, TextPosition::default()),
            Err(error) => return Some(Err(error)),
        },
        Inner::JsonLdReader(pending, parser) => {
            if let Some((mut reader, settings)) = pending.take() {
                let mut bytes = Vec::new();
                if let Err(error) = reader.read_to_end(&mut bytes) {
                    return Some(Err(error.into()));
                }
                *parser = Some(Box::new(JsonLdParser::new(Cow::Owned(bytes), settings)));
            }
            match parser.as_mut()?.next_ref()? {
                Ok(quad) => (quad, TextPosition::default()),
                Err(error) => return Some(Err(error)),
            }
        }
        Inner::N3(parser, current) => match parser.next_n3()? {
            Ok(quad) => match quad.into_quad() {
                Ok(quad) => (current.insert(quad).as_ref(), TextPosition::default()),
                Err(quad) => {
                    return Some(Err(RdfSyntaxError::new(
                        format!("not RDF (read it with nrese_rdf_io::n3): {quad}"),
                        TextPosition::default()..TextPosition::default(),
                    )
                    .into()));
                }
            },
            Err(error) => return Some(Err(error)),
        },
        Inner::Turtle(parser) => match parser.next_ref()? {
            Ok(quad) => (quad, TextPosition::default()),
            Err(error) => return Some(Err(error)),
        },
        Inner::Lines { lines, parser } => {
            // The next line with a statement. A `VERSION` directive (RDF 1.2) has none:
            // it is checked here and skipped (no statement starts with `VERSION`).
            let (range, line, offset) = loop {
                let range = match lines.next() {
                    Ok(Some(range)) => range,
                    Ok(None) => return None,
                    Err(error) => return Some(Err(error.into())),
                };
                let text = lines.slice(range.clone());
                if !has_statement(text) {
                    continue;
                }
                let (line, offset) = lines.position();
                if text.trim_ascii_start().starts_with(b"VERSION") {
                    match parser.parse(text, line, offset) {
                        Ok(None) => continue,
                        Ok(Some(_)) => unreachable!("a directive has no statement"),
                        Err(error) => return Some(Err(lines.failed(error.into()))),
                    }
                }
                break (range, line, offset);
            };
            match parser.parse(lines.slice(range), line, offset) {
                Ok(Some(quad)) => (
                    quad,
                    TextPosition {
                        line,
                        column: 0,
                        offset,
                    },
                ),
                Ok(None) => unreachable!("parsed to a statement above"),
                Err(error) => return Some(Err(lines.failed(error.into()))),
            }
        }
    };
    Some(place(quad, default_graph, without_named_graphs, at))
}

/// The quad in the graph the settings say.
fn place<'b>(
    mut quad: QuadRef<'b>,
    default_graph: &'b GraphName,
    without_named_graphs: bool,
    at: TextPosition,
) -> Result<QuadRef<'b>, RdfParseError> {
    if quad.graph_name.is_default_graph() {
        quad.graph_name = default_graph.as_ref();
    } else if without_named_graphs {
        return Err(RdfSyntaxError::new(
            format!("a statement in the named graph {}", quad.graph_name),
            at..at,
        )
        .into());
    }
    Ok(quad)
}

/// Whether a line holds a statement (not only whitespace or a comment).
fn has_statement(line: &[u8]) -> bool {
    match line.iter().find(|&&b| b != b' ' && b != b'\t') {
        None | Some(b'#') => false,
        Some(_) => true,
    }
}

impl<R: Read> Iterator for QuadParser<'_, R> {
    type Item = Result<Quad, RdfParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(self.next_ref()?.map(QuadRef::into_owned))
    }
}

#[cfg(test)]
mod split_cuts;
