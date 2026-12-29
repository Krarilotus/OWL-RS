//! The Turtle and TriG parser: a statement at a time, by recursive descent, into an arena.
//! It also reads Notation3 ([`n3`]), whose grammar extends Turtle's.
//!
//! - **Statements.** [`TurtleParser::next_ref`] parses one statement (a directive, or the
//!   triples of one subject; in TriG, also the opening and closing of a graph block), then
//!   hands out its triples one by one. Their terms are ranges of one text arena, cleared
//!   for the next statement, so nothing is allocated per term once it has grown.
//! - **Input** refills only between tokens (see [`super::lexer`]); a token's text is copied
//!   or decoded into the arena before the buffer moves on.
//! - **Nesting** (`[ … ]`, `( … )`) is recursive, and limited (`max_depth`): hostile input
//!   gets an error, not a stack overflow.
//! - **Generated blank nodes** (`[]`, lists) are named from a key random per document (or the
//!   caller's) and a counter, and meet no label the document writes ([`Unnamed`]).
//! - **RDF 1.2** triple terms (`<<( s p o )>>`), reified triples (`<< s p o ~ r >>`) and
//!   annotations (`s p o ~ r {| … |}`) are terms of the statement's table of triple terms;
//!   the statement's triples borrow owned copies of them, built once per statement.
//!   `max_depth` bounds what is written; the term an annotation builds wraps its
//!   statement's object, a level deeper than that object, and is passed on unchecked (see
//!   [`crate::RdfParser`]).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Read};

use nrese_rdf::vocab::{rdf, xsd};
use nrese_rdf::{
    BaseDirection, BlankNodeRef, DatatypeRef, GraphNameRef, Iri, LiteralRef, NamedNodeRef,
    NamedOrBlankNodeRef, QuadRef, TermRef, TripleRef,
};

use super::lexer::{
    Brackets, Kind, Lexed, Malformed, Token, characters, lex, malformed, pair, space,
};
use super::split::Cut;
use crate::blank::{BlankNodes, NameKey, Unnamed};
use crate::error::{
    MAX_STATEMENT_TEXT, RdfParseError, RdfSyntaxError, SkippedStatement, TextPosition,
};
use crate::repair::{LanguageStrings, UNTAGGED, read_datatype};
use crate::text::{NOT_IN_IRI, decode_iri, decode_string};

mod n3;

/// The settings a Turtle or TriG parser takes from [`crate::RdfParser`].
#[derive(Debug, Clone)]
pub(crate) struct TurtleSettings {
    pub(crate) trig: bool,
    pub(crate) base: Option<Iri<String>>,
    pub(crate) blank_nodes: BlankNodes,
    pub(crate) unnamed_key: NameKey,
    pub(crate) unchecked: bool,
    pub(crate) language_strings: LanguageStrings,
    pub(crate) max_depth: usize,
    /// Notation3 rather than Turtle or TriG.
    pub(crate) n3: bool,
    /// After a syntax error, go on with the next statement ([`crate::RdfParser::recovering`];
    /// not for Notation3).
    pub(crate) recover: bool,
}

// ---------------------------------------------------------------------------------------
// Input

enum Source<'a, R> {
    Slice(&'a [u8]),
    Reader {
        reader: R,
        buffer: Vec<u8>,
        end: usize,
        eof: bool,
    },
}

/// What ends a failed statement besides a `.` with nothing open (and the `}` of the TriG
/// block it is in), by its form: noted as it fails (`TurtleParser::ends_with`), read by
/// `resync`. A statement that parses never touches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// Only that.
    Dot,
    /// It has ended: a SPARQL-style `PREFIX` or `BASE` whose IRI was taken.
    Ended,
    /// A SPARQL-style `PREFIX` or `BASE` without its IRI yet: after the next IRI.
    Iri,
    /// A SPARQL-style `VERSION` without its string yet: after the next short string.
    String,
    /// A TriG graph block's head whose graph name failed: if `{` follows, its block is the
    /// statement's, which ends at the `}` closing it.
    Head,
    /// Inside that block: a `.` ends nothing.
    Block,
}

/// Where a statement starts, as `TurtleParser::statement_start` keeps it: the document offsets
/// of its first token and of the input's position then, and the input's line counters.
#[derive(Clone, Copy)]
struct Start {
    offset: u64,
    from: u64,
    line: u64,
    line_start: u64,
}

/// The input, buffered: `data()[position..]` is unconsumed. Refilling keeps the unconsumed
/// bytes (moved to the front) and reads more.
struct Input<'a, R> {
    source: Source<'a, R>,
    position: usize,
    /// The document offset of `data()[0]`, and of the start of the current line; the
    /// number of line breaks consumed.
    base: u64,
    line: u64,
    line_start: u64,
    /// The start of the line `data()[0]` is in, and that line's characters before it: a
    /// column counts characters, also where its line began before the buffer (a chunk's
    /// first line, a long line across refills).
    first_line_start: u64,
    first_line_chars: u64,
    /// A read error met while recovery read ahead: the next `refill` returns it, or the
    /// parser does once it has stopped, so it is never lost (see `skip_malformed`).
    held: Option<io::Error>,
}

impl<R: Read> Input<'_, R> {
    fn data(&self) -> &[u8] {
        match &self.source {
            Source::Slice(bytes) => bytes,
            Source::Reader { buffer, end, .. } => &buffer[..*end],
        }
    }

    fn eof(&self) -> bool {
        match &self.source {
            Source::Slice(_) => true,
            Source::Reader { eof, .. } => *eof,
        }
    }

    fn refill(&mut self) -> io::Result<()> {
        if let Some(error) = self.held.take() {
            return Err(error);
        }
        let Source::Reader {
            reader,
            buffer,
            end,
            eof,
        } = &mut self.source
        else {
            return Ok(());
        };
        if self.position > 0 {
            // The line the new `data()[0]` is in, and its characters before it.
            let gone = &buffer[..self.position];
            match memchr::memrchr(b'\n', gone) {
                Some(k) => {
                    self.first_line_start = self.base + k as u64 + 1;
                    self.first_line_chars = characters(&gone[k + 1..]);
                }
                None => self.first_line_chars += characters(gone),
            }
            buffer.copy_within(self.position..*end, 0);
            *end -= self.position;
            self.base += self.position as u64;
            self.position = 0;
        }
        if *end == buffer.len() {
            buffer.resize(buffer.len() * 2, 0);
        }
        loop {
            match reader.read(&mut buffer[*end..]) {
                Ok(0) => *eof = true,
                Ok(n) => *end += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
            return Ok(());
        }
    }

    /// Consumes `n` bytes, counting the line breaks in them.
    fn consume(&mut self, n: usize) {
        let consumed = &self.data()[self.position..self.position + n];
        let breaks = memchr::memchr_iter(b'\n', consumed).count() as u64;
        if breaks > 0 {
            let last = memchr::memrchr(b'\n', consumed).unwrap_or(0);
            self.line += breaks;
            self.line_start = self.base + (self.position + last + 1) as u64;
        }
        self.position += n;
    }

    /// The text position of `start`, its column in bytes. Exact while the bytes between the
    /// position it was taken at and it are buffered (always for slices); after a reader's
    /// buffer moved past them, its line is the one of that position. A statement's start is
    /// taken at its first token (`TurtleParser::statement_start`), so nothing lies between.
    fn resolve(&self, start: Start) -> TextPosition {
        let Some(from) = start.from.checked_sub(self.base) else {
            return TextPosition {
                line: start.line,
                column: start.offset.saturating_sub(start.line_start),
                offset: start.offset,
            };
        };
        let data = self.data();
        let (from, at) = (from as usize, (start.offset - self.base) as usize);
        let before = &data[from.min(data.len())..at.min(data.len())];
        let breaks = memchr::memchr_iter(b'\n', before).count() as u64;
        let line_start = match memchr::memrchr(b'\n', before) {
            Some(i) => self.base + (from + i + 1) as u64,
            None => start.line_start,
        };
        TextPosition {
            line: start.line + breaks,
            column: start.offset.saturating_sub(line_start),
            offset: start.offset,
        }
    }

    /// The text position of the current position, its column in bytes.
    fn here(&self) -> TextPosition {
        let offset = self.base + self.position as u64;
        TextPosition {
            line: self.line,
            column: offset.saturating_sub(self.line_start),
            offset,
        }
    }

    /// The text position of `data()[at]`: at or after the current position, or behind it
    /// (in a token already consumed, which may span line breaks).
    fn position_at(&self, at: usize) -> TextPosition {
        let data = self.data();
        let at = at.min(data.len());
        let offset = self.base + at as u64;
        let (line, line_start) = if at >= self.position {
            let before = &data[self.position..at];
            let breaks = memchr::memchr_iter(b'\n', before).count() as u64;
            let line_start = match memchr::memrchr(b'\n', before) {
                Some(i) => self.base + (self.position + i + 1) as u64,
                None => self.line_start,
            };
            (self.line + breaks, line_start)
        } else {
            // Back over the line breaks between `at` and the position.
            let breaks = memchr::memchr_iter(b'\n', &data[at..self.position]).count() as u64;
            let line_start = if breaks == 0 {
                self.line_start
            } else {
                // The line began before the buffer where no break precedes `at` in it.
                memchr::memrchr(b'\n', &data[..at])
                    .map_or(self.first_line_start, |i| self.base + i as u64 + 1)
            };
            (self.line.saturating_sub(breaks), line_start)
        };
        // Characters from the line's start: in the buffer, or before it too where the line
        // began earlier (then it is the line `data()[0]` is in).
        let column = match line_start.checked_sub(self.base) {
            Some(from) if line_start <= offset => characters(&data[from as usize..at]),
            Some(_) => 0,
            None => self.first_line_chars + characters(&data[..at]),
        };
        TextPosition {
            line,
            column,
            offset,
        }
    }
}

// ---------------------------------------------------------------------------------------
// The arena

/// A range of the arena.
#[derive(Clone, Copy)]
struct Span {
    start: u32,
    end: u32,
}

#[derive(Clone, Copy)]
enum Term {
    Iri(Span),
    Static(NamedNodeRef<'static>),
    Blank(Span),
    Literal {
        value: Span,
        kind: Lit,
    },
    /// An N3 quick variable (`?name`): its name.
    Variable(Span),
    /// A triple term: its index in the statement's table of triple terms.
    Triple(u32),
}

#[derive(Clone, Copy)]
enum Lit {
    Simple,
    Language(Span),
    DirectionalLanguage(Span, BaseDirection),
    Typed(Span),
    TypedStatic(DatatypeRef<'static>),
}

#[derive(Clone, Copy)]
struct Triple {
    subject: Term,
    predicate: Term,
    object: Term,
    /// The N3 formula the triple is in (its blank node); `None` outside formulas.
    formula: Option<Term>,
}

/// The first term of a statement that a recovering parser refused, reading on
/// ([`TurtleParser::refuse`]).
struct Refused {
    error: RdfParseError,
    /// Whether each term refused ends where it ends in the corrected text: no `>` or quote is
    /// missing that would have it hold a part of the next statement.
    whole: bool,
}

/// The graph a TriG block's statements go to.
enum GraphLabel {
    Iri(String),
    Blank(String),
}

// ---------------------------------------------------------------------------------------
// The parser

pub(crate) struct TurtleParser<'a, R> {
    input: Input<'a, R>,
    settings: TurtleSettings,
    prefixes: HashMap<String, String>,
    base: Option<Iri<String>>,
    unnamed: Unnamed,
    lookahead: Option<Token>,
    after_string: bool,
    /// Debug builds only, for `resync`'s check: the current statement's `[`, `(`, `<<(`, `<<`
    /// and `{|` not closed yet, and whether the token taken last was a `.` with none open.
    /// Release builds keep no count per token: what recovery needs is noted on errors only.
    #[cfg(debug_assertions)]
    open: i64,
    #[cfg(debug_assertions)]
    ended: bool,
    /// When a statement fails: the brackets it left open, by pair ([`pair`]), noted as its
    /// error unwinds out of the routines that took them, innermost first (`within`); and
    /// its failing token, when that was itself an opener, a closer or a `.` (`unexpected`).
    /// Written on an error only, read by `resync`, cleared at the error: a statement that
    /// parses never touches them.
    unclosed: Vec<usize>,
    failed: Option<Kind>,
    /// When a statement fails: what its form says ends it besides a `.` (see [`Ending`]),
    /// noted as it fails (`ends_with`); read and cleared as `unclosed` is.
    ending: Ending,
    /// Written by a refused term and by a directive that fails, read and cleared by
    /// `statement_failed`.
    refused: Option<Box<Refused>>,
    directive: bool,
    /// The triples of a refused graph's block, dropped as they were read (`refused_block`).
    unseen: u64,
    /// The current statement.
    arena: String,
    triples: Vec<Triple>,
    handed_out: usize,
    /// TriG: inside `{ … }`, and the graph of that block.
    in_block: bool,
    graph: Option<GraphLabel>,
    done: bool,
    /// Reused buffers: an IRI being decoded, and resolved.
    scratch: String,
    resolved: String,
    /// Whether a byte order mark at the start has been looked for.
    started: bool,
    /// N3: the formulas being read, innermost last.
    formulas: Vec<Term>,
    /// The statement's triple terms (inner ones first), and owned copies of them that its
    /// triples borrow.
    triple_terms: Vec<Triple>,
    owned_triple_terms: Vec<nrese_rdf::Triple>,
}

const INITIAL_BUFFER: usize = 64 * 1024;

impl<'a> TurtleParser<'a, io::Empty> {
    pub(crate) fn from_slice(bytes: &'a [u8], settings: TurtleSettings) -> Self {
        Self::new(Source::Slice(bytes), settings)
    }
}

impl<R: Read> TurtleParser<'static, R> {
    pub(crate) fn from_reader(reader: R, settings: TurtleSettings) -> Self {
        Self::new(
            Source::Reader {
                reader,
                buffer: vec![0; INITIAL_BUFFER],
                end: 0,
                eof: false,
            },
            settings,
        )
    }
}

/// The result of a parsing step.
type Step<T> = Result<T, RdfParseError>;

impl<'a, R: Read> TurtleParser<'a, R> {
    /// This parser for a chunk of a larger document ([`super::split`]): where the chunk
    /// starts there (`cut`: so errors give the document's lines and columns), and the
    /// directives in force at its start, read now.
    pub(crate) fn for_chunk(mut self, cut: Cut, directives: &str) -> Result<Self, RdfParseError> {
        self.input.base = cut.offset;
        self.input.line = cut.line;
        self.input.line_start = cut.line_start;
        self.input.first_line_start = cut.line_start;
        self.input.first_line_chars = cut.column;
        // A byte order mark can only be at the document's start.
        self.started = cut.offset > 0;
        // Each chunk counts from one: a key of its own keeps their names apart, and no chunk
        // takes a given key, whose names the others wouldn't know to keep labels from.
        self.unnamed = Unnamed::new('g', NameKey::Random);
        if !directives.is_empty() {
            let mut header = TurtleParser::from_slice(directives.as_bytes(), self.settings.clone());
            while let Some(step) = header.next_ref() {
                match step {
                    // Recovering, a directive that fails is the error of the chunk that holds
                    // it; here it puts in force what it set before failing, as in the
                    // sequential parse.
                    Err(RdfParseError::Syntax(_)) if self.settings.recover => {}
                    step => {
                        step?;
                    }
                }
            }
            self.prefixes = header.prefixes;
            self.base = header.base;
        }
        Ok(self)
    }

    fn new(source: Source<'a, R>, settings: TurtleSettings) -> Self {
        let input = Input {
            source,
            position: 0,
            base: 0,
            line: 0,
            line_start: 0,
            first_line_start: 0,
            first_line_chars: 0,
            held: None,
        };
        Self {
            input,
            base: settings.base.clone(),
            unnamed: Unnamed::new('g', settings.unnamed_key),
            settings,
            prefixes: HashMap::new(),
            lookahead: None,
            after_string: false,
            #[cfg(debug_assertions)]
            open: 0,
            #[cfg(debug_assertions)]
            ended: false,
            unclosed: Vec::new(),
            failed: None,
            ending: Ending::Dot,
            refused: None,
            directive: false,
            unseen: 0,
            arena: String::new(),
            triples: Vec::new(),
            handed_out: 0,
            in_block: false,
            graph: None,
            done: false,
            scratch: String::new(),
            resolved: String::new(),
            started: false,
            formulas: Vec::new(),
            triple_terms: Vec::new(),
            owned_triple_terms: Vec::new(),
        }
    }

    pub(crate) fn reader(&self) -> Option<&R> {
        match &self.input.source {
            Source::Slice(_) => None,
            Source::Reader { reader, .. } => Some(reader),
        }
    }

    /// The byte reached: past the current statement.
    pub(crate) fn offset(&self) -> u64 {
        self.input.here().offset
    }

    /// The next quad, borrowed until the next call; `None` at the end.
    pub(crate) fn next_ref(&mut self) -> Option<Step<QuadRef<'_>>> {
        loop {
            if self.handed_out < self.triples.len() {
                let triple = self.triples[self.handed_out];
                self.handed_out += 1;
                return Some(Ok(self.quad(triple)));
            }
            if self.done {
                // A read error recovery met before it stopped comes after its syntax error.
                return self.input.held.take().map(|error| Err(error.into()));
            }
            self.arena.clear();
            self.triples.clear();
            self.triple_terms.clear();
            self.handed_out = 0;
            #[cfg(debug_assertions)]
            {
                self.open = 0;
                self.ended = false;
            }
            // Where the statement starts (its first token), for an error's statement.
            let start = match self.statement_start() {
                Ok(start) => start,
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            };
            let read = self.statement();
            if read.is_err() || self.refused.is_some() {
                return Some(Err(self.statement_failed(read, start)));
            }
            self.own_triple_terms();
        }
    }

    /// The error of the statement from `start`: the first term refused in it, else what `read`
    /// says; recovering, what is left of the statement is skipped.
    #[cold]
    #[inline(never)]
    fn statement_failed(&mut self, read: Step<()>, start: Start) -> RdfParseError {
        // Its triples are what it would give, up to where it can't be read.
        let read_whole = read.is_ok();
        let given = std::mem::take(&mut self.unseen) + self.triples.len() as u64;
        let given = match std::mem::take(&mut self.directive) {
            // It gives none; without its dot it may have taken a statement with it.
            true => 0,
            // A refused graph's block may be empty; what can't be read may hold one.
            false if read_whole => given,
            false => given.max(1),
        };
        self.abort_statement();
        let start = self.input.resolve(start);
        let (error, whole) = match (self.refused.take(), read) {
            (Some(refused), Err(RdfParseError::Io(error))) => {
                self.input.held = Some(error);
                (refused.error, false)
            }
            (Some(refused), _) => (refused.error, refused.whole && read_whole),
            (None, Err(error)) => (error, false),
            (None, Ok(())) => unreachable!("called for a statement that failed"),
        };
        let syntax = matches!(error, RdfParseError::Syntax(_));
        // A statement whose failing token was its own `.` has ended there already:
        // recovery goes on right after it, skipping nothing more (`resync`).
        let recovers = syntax && self.settings.recover && !self.settings.n3;
        self.done = !(read_whole || recovers && self.input.held.is_none() && self.resync());
        // Recovery stopped with no read error: it found no end of the statement before
        // the input's (it may be cut off), or a string's closing quote isn't within
        // the window (`skip_malformed`). Either ends the document.
        let ends = recovers && self.done && self.input.held.is_none();
        self.unclosed.clear();
        self.failed = None;
        self.ending = Ending::Dot;
        let error = match error {
            RdfParseError::Syntax(error) => {
                RdfParseError::Syntax(self.skipped(error, start, (given, !whole)))
            }
            other => other,
        };
        error.ending(ends, self.input.eof())
    }

    /// `error`, a term's, whose end is known (`whole`: for certain): recovering, it is noted, the
    /// statement's first, and the statement is read on for what it would give; else it is the
    /// statement's end.
    #[cold]
    #[inline(never)]
    fn refuse(&mut self, error: RdfParseError, whole: bool) -> Step<()> {
        if !self.settings.recover || self.settings.n3 {
            return Err(error);
        }
        match &mut self.refused {
            Some(refused) => refused.whole &= whole,
            None => self.refused = Some(Box::new(Refused { error, whole })),
        }
        Ok(())
    }

    /// Where the next statement starts: its first token, or the position where lexing it
    /// fails. Kept as copies of the input's counters; `Input::resolve` makes it a text
    /// position, for an error only. (The statement reads its first token anyway, and meets
    /// a lexing error again; a read error is returned here, since reading again could go
    /// on past it.)
    fn statement_start(&mut self) -> Step<Start> {
        let at = match self.fill() {
            // What is before its first token is consumed now, so its line is counted while it
            // is buffered: a refill inside the statement drops it.
            Ok(()) => {
                let token = self.lookahead.as_mut().expect("`fill` sets the lookahead");
                let gap = token.start - self.input.position;
                token.consumed -= gap;
                self.input.consume(gap);
                token.start
            }
            Err(error @ RdfParseError::Io(_)) => return Err(error),
            // The token that fails to lex: what is before it consumed the same way.
            Err(_) => {
                let data = &self.input.data()[self.input.position..];
                let gap = space(data, self.input.eof()).unwrap_or(0);
                self.input.consume(gap);
                self.input.position
            }
        };
        Ok(Start {
            offset: self.input.base + at as u64,
            from: self.input.base + self.input.position as u64,
            line: self.input.line,
            line_start: self.input.line_start,
        })
    }

    /// `error` with the statement it is in, from `start` to where parsing resumes, and the
    /// directives and graph block in effect (built on an error only); `lost`: what it held.
    fn skipped(
        &self,
        error: RdfSyntaxError,
        start: TextPosition,
        lost: (u64, bool),
    ) -> RdfSyntaxError {
        let mut context = String::new();
        if let Some(base) = &self.base {
            let _ = writeln!(context, "@base <{}> .", base.as_str());
        }
        let mut prefixes: Vec<_> = self.prefixes.iter().collect();
        prefixes.sort();
        for (prefix, iri) in prefixes {
            let _ = writeln!(context, "@prefix {prefix}: <{iri}> .");
        }
        let graph = self.graph.as_ref().map(|graph| match graph {
            GraphLabel::Iri(iri) => format!("<{iri}>"),
            GraphLabel::Blank(label) => format!("_:{label}"),
        });
        let end = self.input.here();
        error.with_statement(SkippedStatement {
            span: start..end,
            context,
            graph,
            lost,
        })
    }

    /// A statement failed: what it queued is not output (its triples are emitted before
    /// its end is checked), whether parsing then stops or recovers.
    fn abort_statement(&mut self) {
        self.triples.clear();
        self.triple_terms.clear();
        self.handed_out = 0;
    }

    /// After a syntax error: skips to the end of the statement, a `.` outside brackets (or
    /// the `}` closing the TriG block it is in), so that parsing goes on with the next one.
    /// What is open while skipping, readable tokens or not, is one stack of brackets with
    /// their kinds (see [`Brackets::apply`]):
    /// - at its bottom, the brackets the statement had open when it failed (`unclosed`),
    ///   so a `.` inside them ends nothing; then its failing token if that was an opener, a
    ///   closer (braces included) or a `.` (`failed`), counted as the first token skipped: a
    ///   failing `.` with nothing open has ended the statement, and nothing more is skipped;
    /// - above them, the brackets opened while skipping. A closer closes the innermost open
    ///   bracket of its own pair, with those opened inside it; with none of its pair open it
    ///   closes nothing.
    ///
    /// A token the lexer can't read is skipped whole where its end is known, and nothing
    /// open is forgotten (see `skip_malformed`): nothing inside the failed statement is ever
    /// emitted, and its span, to where parsing resumes, is the error's skipped statement. A
    /// string open at the end of the input isn't skipped: the document ends inside it.
    /// `false` at the end of the input, or on a read error.
    /// Cold, and never inlined: recovery stays out of the parsing path.
    #[cold]
    #[inline(never)]
    fn resync(&mut self) -> bool {
        self.lookahead = None;
        self.arena.clear();
        self.triples.clear();
        self.triple_terms.clear();
        // Outermost first: `unclosed` was noted innermost first, as the error unwound.
        let mut open = Brackets::default();
        for &pair in self.unclosed.iter().rev() {
            open.push(pair);
        }
        // The allocation is kept for the next failed statement.
        self.unclosed.clear();
        let failed = self.failed.take();
        // Debug builds: every opener `take` counted is still open in a routine that noted it,
        // or is the failing token; every closer it counted closed its own routine's opener, or
        // is the failing token; and the statement ended at its failing token exactly when that
        // is a `.` taken with nothing open. A routine taking an opener without `within`, or a
        // site rejecting a token without `unexpected`, breaks this.
        #[cfg(debug_assertions)]
        {
            assert_eq!(
                self.open,
                open.len() as i64
                    + match failed {
                        Some(opener!()) => 1,
                        Some(closer!()) => -1,
                        _ => 0,
                    },
                "the brackets noted open disagree with those taken",
            );
            assert_eq!(
                self.ended,
                failed == Some(Kind::Dot) && open.is_empty(),
                "the statement's end noted disagrees with the one taken",
            );
        }
        let mut braces = 0i64;
        let mut ending = std::mem::replace(&mut self.ending, Ending::Dot);
        // The failing token counts as the first one skipped: a `}` closing the TriG block
        // ends the statement right there.
        let ended = ending == Ending::Ended
            || failed
                .is_some_and(|kind| self.skip_token(kind, &mut open, &mut braces, &mut ending));
        ended || self.skip_rest(&mut open, &mut braces, &mut ending)
    }

    /// The rest of a failed statement, skipped token by token (`skip_token`) up to its end:
    /// `true` there, `false` at the end of the input or on a read error (see `resync`). A
    /// failed `PREFIX` or `BASE` ends after its next IRI, a failed `VERSION` after its next
    /// short string (`ending`).
    fn skip_rest(&mut self, open: &mut Brackets, braces: &mut i64, ending: &mut Ending) -> bool {
        loop {
            match self.fill() {
                Ok(()) => {}
                Err(RdfParseError::Io(error)) => {
                    // Recovery stops; the parser returns the read error after the syntax
                    // error (`next_ref`).
                    self.input.held = Some(error);
                    break false;
                }
                Err(_) => {
                    self.lookahead = None;
                    // Bytes the lexer can't read after a graph block's head: no block.
                    if *ending == Ending::Head {
                        *ending = Ending::Dot;
                    }
                    if !self.skip_malformed() {
                        break false;
                    }
                    continue;
                }
            }
            let Some(token) = self.lookahead.take() else {
                break false;
            };
            self.input.consume(token.consumed);
            self.after_string = matches!(token.kind, Kind::String { .. });
            if token.kind == Kind::Eof {
                break false;
            }
            let directive_end = match *ending {
                Ending::Iri => matches!(token.kind, Kind::IriRef { .. }),
                Ending::String => {
                    matches!(token.kind, Kind::String { .. }) && token.text.start == token.start + 1
                }
                _ => false,
            };
            if directive_end {
                // A version label isn't a literal: no language tag follows it (as in
                // `version`), and the next statement starts as a chunk does.
                self.after_string = false;
                break true;
            }
            if self.skip_token(token.kind, open, braces, ending) {
                break true;
            }
        }
    }

    /// One token of a failed statement, its failing token or one of its rest, applied to
    /// what is open there: brackets (`open`, see [`Brackets::apply`]), the `{` opened in it
    /// (`braces`) and the block of a failed graph block's head (`ending`). `true` when it
    /// ends the statement: the `}` closing the TriG block it is in, or the one its own head
    /// opened (open brackets or not), or a `.` with nothing open outside that block.
    fn skip_token(
        &mut self,
        kind: Kind,
        open: &mut Brackets,
        braces: &mut i64,
        ending: &mut Ending,
    ) -> bool {
        // A graph block's head that failed: the `{` right after it opens its block all the
        // same; anything else, no block.
        if *ending == Ending::Head {
            *ending = Ending::Dot;
            if kind == Kind::OpenBrace {
                *ending = Ending::Block;
                return false;
            }
        }
        match kind {
            Kind::OpenBrace => *braces += 1,
            Kind::CloseBrace if *braces > 0 => *braces -= 1,
            Kind::CloseBrace if *ending == Ending::Block => return true,
            Kind::CloseBrace if self.settings.trig && self.in_block => {
                self.in_block = false;
                self.graph = None;
                return true;
            }
            Kind::Dot => return open.is_empty() && *braces == 0 && *ending != Ending::Block,
            opener!() | closer!() => open.apply(kind),
            _ => {}
        }
        false
    }

    /// Skips the token the lexer couldn't read, where `fill` stopped: a string up to its
    /// closing quote, by the lexer's own string rules with line breaks allowed
    /// ([`malformed`]); anything else, one byte. Before searching again for more input, it
    /// reads at least as much again as it has, so a long string costs linear work even from
    /// a reader that gives a byte at a time. A read error while reading ahead is held
    /// (`Input::held`) and the search goes on with what was read: the error comes when the
    /// input is next needed, after what it already holds. `false` at the end of the input;
    /// for a string still open there, whatever follows its quote (the document ends inside
    /// it: skipping only the quote would read the string's text as statements); when the
    /// string's end can't be read (the error then held); or when it isn't within
    /// [`MAX_STATEMENT_TEXT`] bytes: the search would hold the rest of the document.
    fn skip_malformed(&mut self) -> bool {
        loop {
            let data = &self.input.data()[self.input.position..];
            // The search reads at most the window, in bytes from where the token's text starts
            // (the whitespace before it included), whatever the input already holds past it:
            // its end is the input's only if the input ends within it.
            let within = data.len() <= MAX_STATEMENT_TEXT;
            let window = &data[..data.len().min(MAX_STATEMENT_TEXT)];
            match malformed(window, self.input.eof() && within) {
                Malformed::Skip(0) | Malformed::Unclosed => return false,
                Malformed::Skip(n) => {
                    self.input.consume(n);
                    return true;
                }
                Malformed::NeedMore => {
                    // The end can't be read (the error comes next), or isn't within the window:
                    // recovery stops.
                    if self.input.held.is_some() || !within {
                        return false;
                    }
                    let wanted = (2 * data.len() + 1).min(MAX_STATEMENT_TEXT + 1);
                    while self.input.data().len() - self.input.position < wanted
                        && !self.input.eof()
                    {
                        if let Err(error) = self.input.refill() {
                            self.input.held = Some(error);
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Owned copies of the statement's triple terms, for its triples to borrow. An inner
    /// term comes before the terms holding it, so its copy is there when they need it.
    fn own_triple_terms(&mut self) {
        self.owned_triple_terms.clear();
        for i in 0..self.triple_terms.len() {
            let owned = TripleRef::from(self.quad(self.triple_terms[i])).into_owned();
            self.owned_triple_terms.push(owned);
        }
    }

    fn quad(&self, triple: Triple) -> QuadRef<'_> {
        let text = |s: Span| &self.arena[s.start as usize..s.end as usize];
        let term = |t: Term| -> TermRef<'_> {
            match t {
                Term::Iri(s) => NamedNodeRef::new_unchecked(text(s)).into(),
                Term::Static(n) => n.into(),
                Term::Blank(s) => BlankNodeRef::new_unchecked(text(s)).into(),
                Term::Variable(_) => unreachable!("variables only come out of an N3 parser"),
                Term::Literal { value, kind } => match kind {
                    Lit::Simple => LiteralRef::new_simple_literal(text(value)).into(),
                    Lit::Language(tag) => {
                        LiteralRef::new_language_tagged_literal_unchecked(text(value), text(tag))
                            .into()
                    }
                    Lit::DirectionalLanguage(tag, direction) => {
                        LiteralRef::new_directional_language_tagged_literal_unchecked(
                            text(value),
                            text(tag),
                            direction,
                        )
                        .into()
                    }
                    Lit::Typed(datatype) => {
                        LiteralRef::new_typed_literal(text(value), read_datatype(text(datatype)))
                            .into()
                    }
                    Lit::TypedStatic(datatype) => {
                        LiteralRef::new_typed_literal(text(value), datatype).into()
                    }
                },
                Term::Triple(i) => (&self.owned_triple_terms[i as usize]).into(),
            }
        };
        let subject = match term(triple.subject) {
            TermRef::NamedNode(n) => NamedOrBlankNodeRef::NamedNode(n),
            TermRef::BlankNode(b) => NamedOrBlankNodeRef::BlankNode(b),
            TermRef::Literal(_) | TermRef::Triple(_) => unreachable!("subjects are nodes"),
        };
        let TermRef::NamedNode(predicate) = term(triple.predicate) else {
            unreachable!("predicates are IRIs")
        };
        let graph_name = match &self.graph {
            None => GraphNameRef::DefaultGraph,
            Some(GraphLabel::Iri(iri)) => NamedNodeRef::new_unchecked(iri).into(),
            Some(GraphLabel::Blank(label)) => BlankNodeRef::new_unchecked(label).into(),
        };
        QuadRef::new(subject, predicate, term(triple.object), graph_name)
    }

    // --- Tokens ----------------------------------------------------------------------

    fn fill(&mut self) -> Step<()> {
        if self.lookahead.is_some() {
            return Ok(());
        }
        if !self.started {
            // A byte order mark at the start is no text.
            self.started = true;
            while self.input.data().len() < 3 && !self.input.eof() {
                self.input.refill()?;
            }
            if self.input.data().starts_with("\u{FEFF}".as_bytes()) {
                self.input.consume(3);
            }
        }
        loop {
            let position = self.input.position;
            let lexed = lex(
                &self.input.data()[position..],
                self.input.eof(),
                self.after_string,
                self.settings.n3,
            );
            match lexed {
                Lexed::Token(mut token) => {
                    token.start += position;
                    token.text = token.text.start + position..token.text.end + position;
                    self.lookahead = Some(token);
                    return Ok(());
                }
                Lexed::NeedMore => self.input.refill()?,
                Lexed::Error(at, message) => return Err(self.error(position + at, message)),
            }
        }
    }

    /// The kind of the next token.
    fn peek(&mut self) -> Step<Kind> {
        self.fill()?;
        Ok(self.lookahead.as_ref().map_or(Kind::Eof, |t| t.kind))
    }

    /// The next token, consumed: its text stays readable until the next `fill`.
    fn take(&mut self) -> Step<Token> {
        self.fill()?;
        let token = self.lookahead.take().expect("filled");
        self.input.consume(token.consumed);
        self.after_string = matches!(token.kind, Kind::String { .. });
        // Debug builds: what of the statement is open, and whether this token is its end (a
        // `.` with nothing open), for `resync`'s check of what errors note.
        #[cfg(debug_assertions)]
        {
            match token.kind {
                opener!() => self.open += 1,
                closer!() => self.open -= 1,
                _ => {}
            }
            self.ended = token.kind == Kind::Dot && self.open == 0;
        }
        Ok(token)
    }

    fn expect(&mut self, kind: Kind, what: &'static str) -> Step<Token> {
        let token = self.take()?;
        if token.kind != kind {
            return Err(self.unexpected(&token, what));
        }
        Ok(token)
    }

    /// The error for `token`, taken where the grammar has no place for it. An opener or a
    /// closer, braces included, or a `.` is noted (`failed`): it opens, closes or ends in the
    /// document though no routine took it as such, and recovery counts it (`resync`).
    #[cold]
    fn unexpected(&mut self, token: &Token, what: impl Into<String>) -> RdfParseError {
        if matches!(
            token.kind,
            opener!() | closer!() | Kind::OpenBrace | Kind::CloseBrace | Kind::Dot
        ) {
            self.failed = Some(token.kind);
        }
        self.error(token.start, what)
    }

    /// `inside`, the part of a statement right after `opener` was taken, up to and with its
    /// closer. On an error the opener is still open: it is noted (`unclosed`, as the error
    /// unwinds, so innermost first) for recovery to keep it open (`resync`). On success
    /// nothing is added to what `?` does.
    #[inline(always)]
    fn within<T>(&mut self, opener: Kind, inside: impl FnOnce(&mut Self) -> Step<T>) -> Step<T> {
        match inside(self) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.still_open(opener, error)),
        }
    }

    #[cold]
    fn still_open(&mut self, opener: Kind, error: RdfParseError) -> RdfParseError {
        self.unclosed.push(pair(opener));
        error
    }

    /// `inside`, a statement's part whose form says where the statement ends if it fails
    /// there (`ending`, see [`Ending`]): noted on an error, unless a closer reading was noted
    /// inside. On success nothing is added to what `?` does.
    #[inline(always)]
    fn ends_with<T>(
        &mut self,
        ending: Ending,
        inside: impl FnOnce(&mut Self) -> Step<T>,
    ) -> Step<T> {
        match inside(self) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.ending_noted(ending, error)),
        }
    }

    /// `inside`, a directive: noted on an error, as `ends_with` does.
    #[inline(always)]
    fn directive(&mut self, inside: impl FnOnce(&mut Self) -> Step<()>) -> Step<()> {
        let read = inside(self);
        if read.is_err() {
            self.directive = true;
        }
        read
    }

    #[cold]
    fn ending_noted(&mut self, ending: Ending, error: RdfParseError) -> RdfParseError {
        if self.ending == Ending::Dot {
            self.ending = ending;
        }
        error
    }

    /// `error`, in a SPARQL-style directive (not `dot`) whose IRI has been taken: the
    /// directive has ended there.
    #[cold]
    fn ended_with(&mut self, dot: bool, error: RdfParseError) -> RdfParseError {
        if !dot {
            self.ending = Ending::Ended;
        }
        error
    }

    /// The text of a token taken last.
    fn text(&self, token: &Token) -> Step<&str> {
        std::str::from_utf8(&self.input.data()[token.text.clone()])
            .map_err(|e| self.error(token.text.start + e.valid_up_to(), "invalid UTF-8"))
    }

    fn error(&self, at: usize, message: impl Into<String>) -> RdfParseError {
        // Behind a refused term no other error is told: its place isn't worked out, which reads the
        // line from its start.
        let position = match &self.refused {
            None => self.input.position_at(at),
            Some(_) => TextPosition::default(),
        };
        RdfSyntaxError::new(message, position..position).into()
    }

    // --- Terms into the arena ----------------------------------------------------------
    //
    // Text goes from the input buffer to the arena directly: these functions borrow
    // `self.input` and write `self.arena` (or a scratch string) at once, through the fields,
    // so nothing is allocated per term.

    fn span_from(&self, start: usize) -> Span {
        Span {
            start: start as u32,
            end: self.arena.len() as u32,
        }
    }

    /// The token's text, copied into the arena.
    fn push_text(&mut self, token: &Token) -> Step<Span> {
        let start = self.arena.len();
        match std::str::from_utf8(&self.input.data()[token.text.clone()]) {
            Ok(text) => self.arena.push_str(text),
            Err(e) => return Err(self.error(token.text.start + e.valid_up_to(), "invalid UTF-8")),
        }
        Ok(self.span_from(start))
    }

    /// A string token's content, its escapes decoded, into the arena.
    fn push_string(&mut self, token: &Token, escaped: bool) -> Step<Span> {
        if !escaped {
            return self.push_text(token);
        }
        let start = self.arena.len();
        let decoded = match std::str::from_utf8(&self.input.data()[token.text.clone()]) {
            Ok(text) => decode_string(text, &mut self.arena),
            Err(e) => return Err(self.error(token.text.start + e.valid_up_to(), "invalid UTF-8")),
        };
        decoded.map_err(|i| self.error(token.text.start + i, "an invalid escape"))?;
        Ok(self.span_from(start))
    }

    /// An IRI reference, decoded and resolved against the base, into `self.resolved`.
    fn resolve_iri(&mut self, token: &Token) -> Step<()> {
        let escaped = matches!(token.kind, Kind::IriRef { escaped: true });
        // Checked once: neither accepts a byte of `NOT_IN_IRI`. What they refuse is read again
        // below, for its first fault.
        if !escaped
            && !self.settings.unchecked
            && let Ok(text) = std::str::from_utf8(&self.input.data()[token.text.clone()])
        {
            match &self.base {
                Some(base) if base.resolve_into(text, &mut self.resolved).is_ok() => return Ok(()),
                None if Iri::parse(text).is_ok() => {
                    self.resolved.clear();
                    self.resolved.push_str(text);
                    return Ok(());
                }
                _ => {}
            }
        }
        self.scratch.clear();
        let checked = match std::str::from_utf8(&self.input.data()[token.text.clone()]) {
            Ok(text) if escaped => decode_iri(text, &mut self.scratch),
            Ok(text) => match text.bytes().position(|b| NOT_IN_IRI[b as usize]) {
                Some(i) => Err(i),
                None => {
                    self.scratch.push_str(text);
                    Ok(())
                }
            },
            Err(e) => return Err(self.error(token.text.start + e.valid_up_to(), "invalid UTF-8")),
        };
        checked.map_err(|i| {
            self.error(
                token.text.start + i,
                "a character or escape IRIs can't hold",
            )
        })?;
        match &self.base {
            Some(base) if self.settings.unchecked => {
                self.resolved = base.resolve_unchecked(&self.scratch).into_inner();
            }
            Some(base) => {
                if let Err(e) = base.resolve_into(&self.scratch, &mut self.resolved) {
                    return Err(self.error(token.text.start, format!("an invalid IRI: {e}")));
                }
            }
            None => {
                if !self.settings.unchecked && Iri::parse(self.scratch.as_str()).is_err() {
                    return Err(
                        self.error(token.text.start, "a relative or invalid IRI without a base")
                    );
                }
                std::mem::swap(&mut self.scratch, &mut self.resolved);
            }
        }
        Ok(())
    }

    /// [`Self::iri`], of a term of triples or a graph's name: one that is refused leaves the statement to be read on
    /// ([`Self::refuse`]), with no text.
    #[inline]
    fn term_iri(&mut self, token: &Token) -> Step<Span> {
        match self.iri(token) {
            Ok(span) => Ok(span),
            Err(error) => self.refused_iri(token, error),
        }
    }

    #[cold]
    #[inline(never)]
    fn refused_iri(&mut self, token: &Token, error: RdfParseError) -> Step<Span> {
        let text = std::str::from_utf8(&self.input.data()[token.text.clone()]);
        // An escape that is none and a prefix that isn't declared may stand in a comment, behind a
        // `>` or a quote that is missing: they end the count.
        let whole = match token.kind {
            Kind::IriRef { escaped: true }
                if text.is_ok_and(|text| decode_iri(text, &mut String::new()).is_ok()) =>
            {
                true
            }
            // So may a character IRIs can't hold: what follows is counted, but not for certain.
            Kind::IriRef { escaped: false } => {
                text.is_ok_and(|text| !text.bytes().any(|b| NOT_IN_IRI[b as usize]))
            }
            Kind::PrefixedName { colon, .. }
                if text.is_ok_and(|text| self.prefixes.contains_key(&text[..colon])) =>
            {
                true
            }
            _ => return Err(error),
        };
        self.refuse(error, whole)?;
        Ok(self.span_from(self.arena.len()))
    }

    /// The IRI of `<…>` or `prefix:local`, in the arena.
    fn iri(&mut self, token: &Token) -> Step<Span> {
        let start = self.arena.len();
        match token.kind {
            Kind::IriRef { .. } => {
                self.resolve_iri(token)?;
                self.arena.push_str(&self.resolved);
            }
            Kind::PrefixedName { colon, escaped } => {
                let text = match std::str::from_utf8(&self.input.data()[token.text.clone()]) {
                    Ok(text) => text,
                    Err(e) => {
                        return Err(self.error(token.text.start + e.valid_up_to(), "invalid UTF-8"));
                    }
                };
                let (prefix, local) = (&text[..colon], &text[colon + 1..]);
                let default;
                let namespace = match self.prefixes.get(prefix) {
                    Some(namespace) => namespace.as_str(),
                    // N3: an undeclared empty prefix is the document's own `<#>`.
                    None if self.settings.n3 && prefix.is_empty() => {
                        default = match &self.base {
                            Some(base) => base.resolve_unchecked("#").into_inner(),
                            None => "#".to_owned(),
                        };
                        default.as_str()
                    }
                    None => {
                        let message = format!("the prefix '{prefix}:' isn't declared");
                        return Err(self.error(token.start, message));
                    }
                };
                self.arena.push_str(namespace);
                if escaped {
                    // PN_LOCAL_ESC: the escaped character without its '\'.
                    let mut chars = local.chars();
                    while let Some(c) = chars.next() {
                        if c == '\\' {
                            self.arena.extend(chars.next());
                        } else {
                            self.arena.push(c);
                        }
                    }
                } else {
                    self.arena.push_str(local);
                }
                if !self.settings.unchecked && Iri::parse(&self.arena[start..]).is_err() {
                    return Err(self.error(token.start, "a prefixed name that isn't an IRI"));
                }
            }
            _ => return Err(self.unexpected(token, "expected an IRI")),
        }
        Ok(self.span_from(start))
    }

    /// A labelled blank node, named as the settings say, in the arena.
    fn blank_label(&mut self, token: &Token) -> Step<Span> {
        let start = self.arena.len();
        match std::str::from_utf8(&self.input.data()[token.text.clone()]) {
            Ok(label) => {
                // Turtle's labels are N-Triples'.
                let labels = &self.settings.blank_nodes;
                let name = (self.unnamed).label(label, true, labels, &mut self.scratch);
                self.arena.push_str(name);
            }
            Err(e) => return Err(self.error(token.text.start + e.valid_up_to(), "invalid UTF-8")),
        }
        Ok(self.span_from(start))
    }

    /// A blank node no label names (`[]`, list nodes).
    fn fresh(&mut self) -> Term {
        let start = self.arena.len();
        self.unnamed.name(&mut self.arena);
        Term::Blank(self.span_from(start))
    }

    fn emit(&mut self, subject: Term, predicate: Term, object: Term) {
        self.triples.push(Triple {
            subject,
            predicate,
            object,
            formula: self.formulas.last().copied(),
        });
    }

    // --- Statements ----------------------------------------------------------------------

    fn statement(&mut self) -> Step<()> {
        if self.settings.n3 {
            return self.n3_statement();
        }
        let token = match self.take() {
            Ok(token) => token,
            Err(error) => {
                // `@prfix`: a directive misspelt, no token.
                self.directive = self.input.data().get(self.input.position) == Some(&b'@');
                return Err(error);
            }
        };
        let trig = self.settings.trig;
        match token.kind {
            Kind::Eof => {
                if self.in_block {
                    return Err(self.error(token.start, "a graph block without its closing '}'"));
                }
                self.done = true;
                Ok(())
            }
            Kind::AtPrefix
            | Kind::Prefix
            | Kind::AtBase
            | Kind::Base
            | Kind::AtVersion
            | Kind::Version
                if self.in_block =>
            {
                self.directive = true;
                Err(self.error(token.start, "a directive inside a graph block"))
            }
            Kind::AtPrefix => self.directive(|p| p.prefix(true)),
            // The SPARQL forms end after their IRI or string, not at a `.`.
            Kind::Prefix => self.directive(|p| p.ends_with(Ending::Iri, |p| p.prefix(false))),
            Kind::AtBase => self.directive(|p| p.base(true)),
            Kind::Base => self.directive(|p| p.ends_with(Ending::Iri, |p| p.base(false))),
            Kind::AtVersion => self.directive(|p| p.version(true)),
            Kind::Version => self.directive(|p| p.ends_with(Ending::String, |p| p.version(false))),
            Kind::Graph if trig && !self.in_block => {
                let label = self.take()?;
                // A graph name that fails still heads its block.
                let label = match label.kind {
                    Kind::IriRef { .. } | Kind::PrefixedName { .. } | Kind::BlankLabel => {
                        self.ends_with(Ending::Head, |p| p.graph_label(&label))?
                    }
                    _ => self.graph_label(&label)?,
                };
                self.expect(Kind::OpenBrace, "expected '{' after the graph's name")?;
                if self.refused.is_some() {
                    return self.refused_block();
                }
                self.open_block(Some(label))
            }
            Kind::OpenBrace if trig && !self.in_block => self.open_block(None),
            Kind::CloseBrace if self.in_block => {
                self.in_block = false;
                self.graph = None;
                Ok(())
            }
            // A graph's name, or a subject: decoded first (a peek may refill the input and
            // move the token's text), then told apart by what follows.
            Kind::IriRef { .. } | Kind::PrefixedName { .. } | Kind::BlankLabel
                if trig && !self.in_block =>
            {
                // A graph name that fails still heads its block, if `{` follows (`Ending`).
                let term = match token.kind {
                    Kind::BlankLabel => {
                        Term::Blank(self.ends_with(Ending::Head, |p| p.blank_label(&token))?)
                    }
                    _ => Term::Iri(self.ends_with(Ending::Head, |p| p.term_iri(&token))?),
                };
                if self.peek()? == Kind::OpenBrace {
                    self.take()?;
                    if self.refused.is_some() {
                        return self.refused_block();
                    }
                    let label = match term {
                        Term::Iri(span) => GraphLabel::Iri(
                            self.arena[span.start as usize..span.end as usize].to_owned(),
                        ),
                        Term::Blank(span) => GraphLabel::Blank(
                            self.arena[span.start as usize..span.end as usize].to_owned(),
                        ),
                        _ => unreachable!("a node"),
                    };
                    return self.open_block(Some(label));
                }
                self.predicate_object_list(term, 0)?;
                self.end_of_triples()
            }
            Kind::OpenBracket
                if trig
                    && !self.in_block
                    && self.within(Kind::OpenBracket, Self::peek)? == Kind::CloseBracket =>
            {
                // `[]`: a graph's name, or the subject of triples.
                self.take()?;
                if self.peek()? == Kind::OpenBrace {
                    self.take()?;
                    let Term::Blank(span) = self.fresh() else {
                        unreachable!()
                    };
                    let label = self.arena[span.start as usize..span.end as usize].to_owned();
                    return self.open_block(Some(GraphLabel::Blank(label)));
                }
                let subject = self.fresh();
                self.predicate_object_list(subject, 0)?;
                self.end_of_triples()
            }
            _ => {
                self.triples_from(token)?;
                self.end_of_triples()
            }
        }
    }

    /// The '.' after triples; in a TriG block, optional before '}'.
    fn end_of_triples(&mut self) -> Step<()> {
        if self.in_block && self.peek()? == Kind::CloseBrace {
            return Ok(());
        }
        self.expect(Kind::Dot, "expected '.' at the end of the triples")
            .map(|_| ())
    }

    /// The block of a graph whose name is refused, past its `{`: read to its `}` for what it holds,
    /// a statement at a time, and none of it given.
    #[cold]
    #[inline(never)]
    fn refused_block(&mut self) -> Step<()> {
        self.in_block = true;
        let read = self.ends_with(Ending::Block, |p| {
            loop {
                p.unseen += p.triples.len() as u64;
                p.arena.clear();
                p.triples.clear();
                p.triple_terms.clear();
                #[cfg(debug_assertions)]
                {
                    p.ended = false;
                }
                let token = p.take()?;
                if token.kind == Kind::CloseBrace {
                    return Ok(());
                }
                p.triples_from(token)?;
                p.end_of_triples()?;
            }
        });
        self.in_block = false;
        read
    }

    fn open_block(&mut self, label: Option<GraphLabel>) -> Step<()> {
        self.in_block = true;
        self.graph = label;
        Ok(())
    }

    fn graph_label(&mut self, token: &Token) -> Step<GraphLabel> {
        match token.kind {
            Kind::IriRef { .. } | Kind::PrefixedName { .. } => {
                let span = self.term_iri(token)?;
                Ok(GraphLabel::Iri(
                    self.arena[span.start as usize..span.end as usize].to_owned(),
                ))
            }
            Kind::BlankLabel => {
                let span = self.blank_label(token)?;
                Ok(GraphLabel::Blank(
                    self.arena[span.start as usize..span.end as usize].to_owned(),
                ))
            }
            Kind::OpenBracket => {
                self.within(Kind::OpenBracket, |p| {
                    p.expect(Kind::CloseBracket, "expected '[]' as a graph's name")
                })?;
                let Term::Blank(span) = self.fresh() else {
                    unreachable!()
                };
                Ok(GraphLabel::Blank(
                    self.arena[span.start as usize..span.end as usize].to_owned(),
                ))
            }
            _ => Err(self.unexpected(token, "expected a graph's name")),
        }
    }

    /// `@prefix p: <iri> .` or `PREFIX p: <iri>`.
    fn prefix(&mut self, dot: bool) -> Step<()> {
        let name = self.take()?;
        let Kind::PrefixedName { colon, .. } = name.kind else {
            let error = self.unexpected(&name, "expected a prefix name ending with ':'");
            // `PREFIX <iri>`: the SPARQL form ends with its IRI.
            return Err(match name.kind {
                Kind::IriRef { .. } => self.ended_with(dot, error),
                _ => error,
            });
        };
        let text = self.text(&name)?;
        if text.len() != colon + 1 {
            return Err(self.error(name.start, "a prefix name can't have a local part"));
        }
        let prefix = text[..colon].to_owned();
        let iri = self.take()?;
        if !matches!(iri.kind, Kind::IriRef { .. }) {
            return Err(self.unexpected(&iri, "expected the prefix's IRI"));
        }
        if let Err(error) = self.resolve_iri(&iri) {
            return Err(self.ended_with(dot, error));
        }
        self.prefixes.insert(prefix, self.resolved.clone());
        if dot {
            self.expect(Kind::Dot, "expected '.' after @prefix")?;
        }
        Ok(())
    }

    /// `@base <iri> .` or `BASE <iri>`.
    fn base(&mut self, dot: bool) -> Step<()> {
        let iri = self.take()?;
        if !matches!(iri.kind, Kind::IriRef { .. }) {
            return Err(self.unexpected(&iri, "expected the base IRI"));
        }
        if let Err(error) = self.resolve_iri(&iri) {
            return Err(self.ended_with(dot, error));
        }
        match Iri::parse(self.resolved.clone()) {
            Ok(base) => self.base = Some(base),
            Err(e) => {
                let error = self.error(iri.text.start, format!("an invalid base IRI: {e}"));
                return Err(self.ended_with(dot, error));
            }
        }
        if dot {
            self.expect(Kind::Dot, "expected '.' after @base")?;
        }
        Ok(())
    }

    /// `@version "…" .` or `VERSION "…"`: a short string; every version label is accepted.
    fn version(&mut self, dot: bool) -> Step<()> {
        let label = self.take()?;
        // A version label isn't a literal: no language tag can follow it.
        self.after_string = false;
        let long = label.text.start - label.start == 3;
        if !matches!(label.kind, Kind::String { .. }) || long {
            return Err(self.unexpected(&label, "expected the version label as a short string"));
        }
        if dot {
            self.expect(Kind::Dot, "expected '.' after @version")?;
        }
        Ok(())
    }

    /// `triples ::= subject predicateObjectList | blankNodePropertyList predicateObjectList?
    /// | reifiedTriple predicateObjectList?`
    fn triples_from(&mut self, first: Token) -> Step<()> {
        match first.kind {
            Kind::ReifiedOpen => {
                let subject = self.within(Kind::ReifiedOpen, |p| p.reified_triple(0))?;
                if self.peek_is_verb()? {
                    self.predicate_object_list(subject, 0)?;
                }
                Ok(())
            }
            Kind::IriRef { .. } | Kind::PrefixedName { .. } => {
                let subject = Term::Iri(self.term_iri(&first)?);
                self.predicate_object_list(subject, 0)
            }
            Kind::BlankLabel => {
                let subject = Term::Blank(self.blank_label(&first)?);
                self.predicate_object_list(subject, 0)
            }
            Kind::OpenBracket => {
                let subject = self.fresh();
                if self.within(Kind::OpenBracket, Self::peek)? == Kind::CloseBracket {
                    // `[]` as subject: a predicate-object list must follow.
                    self.take()?;
                    return self.predicate_object_list(subject, 0);
                }
                self.within(Kind::OpenBracket, |p| {
                    p.predicate_object_list(subject, 1)?;
                    p.expect(Kind::CloseBracket, "expected ']'")
                })?;
                if self.peek_is_verb()? {
                    self.predicate_object_list(subject, 0)?;
                }
                Ok(())
            }
            Kind::OpenParen => {
                let subject = self.within(Kind::OpenParen, |p| p.collection(1))?;
                self.predicate_object_list(subject, 0)
            }
            _ => Err(self.unexpected(&first, "expected a subject")),
        }
    }

    fn peek_is_verb(&mut self) -> Step<bool> {
        Ok(matches!(
            self.peek()?,
            Kind::IriRef { .. } | Kind::PrefixedName { .. } | Kind::A
        ))
    }

    /// `verb objectList (';' (verb objectList)?)*`, each object with its annotation.
    fn predicate_object_list(&mut self, subject: Term, depth: usize) -> Step<()> {
        loop {
            let predicate = self.verb()?;
            let object = self.object(subject, predicate, depth)?;
            self.annotation(subject, predicate, object, depth)?;
            while self.peek()? == Kind::Comma {
                self.take()?;
                let object = self.object(subject, predicate, depth)?;
                self.annotation(subject, predicate, object, depth)?;
            }
            if self.peek()? != Kind::Semicolon {
                return Ok(());
            }
            while self.peek()? == Kind::Semicolon {
                self.take()?;
            }
            if !self.peek_is_verb()? {
                return Ok(());
            }
        }
    }

    fn deeper(&self, depth: usize, at: usize) -> Step<usize> {
        if depth >= self.settings.max_depth {
            return Err(self.error(
                at,
                format!("nesting deeper than {}", self.settings.max_depth),
            ));
        }
        Ok(depth + 1)
    }

    /// [`Self::deeper`] for a triple term: past the limit, the typed refusal a store gives
    /// for a term nested too deep ([`RdfSyntaxError::too_deep`]), which a quarantining load
    /// refuses and never skips.
    fn deeper_term(&self, depth: usize, at: usize) -> Step<usize> {
        let limit = self.settings.max_depth;
        if depth >= limit {
            let position = self.input.position_at(at);
            let refused = nrese_rdf::TermTooDeep {
                depth: limit + 1,
                limit,
            };
            return Err(RdfSyntaxError::too_deep(refused, position..position).into());
        }
        Ok(depth + 1)
    }

    /// `verb`: `a` or an IRI.
    fn verb(&mut self) -> Step<Term> {
        let verb = self.take()?;
        match verb.kind {
            Kind::A => Ok(Term::Static(rdf::TYPE)),
            Kind::IriRef { .. } | Kind::PrefixedName { .. } => Ok(Term::Iri(self.term_iri(&verb)?)),
            _ => Err(self.unexpected(&verb, "expected a predicate")),
        }
    }

    /// One object of `subject predicate`, emitted; the object, for its annotation.
    fn object(&mut self, subject: Term, predicate: Term, depth: usize) -> Step<Term> {
        let token = self.take()?;
        let object = match token.kind {
            Kind::IriRef { .. } | Kind::PrefixedName { .. } => Term::Iri(self.term_iri(&token)?),
            Kind::BlankLabel => Term::Blank(self.blank_label(&token)?),
            Kind::String { .. }
            | Kind::Integer
            | Kind::Decimal
            | Kind::Double
            | Kind::True
            | Kind::False => self.literal(&token)?,
            Kind::OpenBracket => {
                return self.within(Kind::OpenBracket, |p| {
                    let depth = p.deeper(depth, token.start)?;
                    let node = p.fresh();
                    p.emit(subject, predicate, node);
                    if p.peek()? != Kind::CloseBracket {
                        p.predicate_object_list(node, depth)?;
                    }
                    p.expect(Kind::CloseBracket, "expected ']'")?;
                    Ok(node)
                });
            }
            Kind::OpenParen => {
                let head = self.within(Kind::OpenParen, |p| {
                    let depth = p.deeper(depth, token.start)?;
                    p.collection(depth)
                })?;
                self.emit(subject, predicate, head);
                return Ok(head);
            }
            Kind::TripleTermOpen => self.within(Kind::TripleTermOpen, |p| {
                let depth = p.deeper_term(depth, token.start)?;
                p.triple_term(depth)
            })?,
            Kind::ReifiedOpen => self.within(Kind::ReifiedOpen, |p| {
                let depth = p.deeper(depth, token.start)?;
                p.reified_triple(depth)
            })?,
            _ => return Err(self.unexpected(&token, "expected an object")),
        };
        self.emit(subject, predicate, object);
        Ok(object)
    }

    /// The triple term of `subject predicate object`, added to the statement's table.
    fn add_triple_term(&mut self, subject: Term, predicate: Term, object: Term) -> Term {
        self.triple_terms.push(Triple {
            subject,
            predicate,
            object,
            formula: None,
        });
        Term::Triple(self.triple_terms.len() as u32 - 1)
    }

    /// An IRI or a blank node (a label or `[]`) from its first token: the subject of a
    /// triple term or a reified triple, or a reifier.
    fn node(&mut self, token: &Token, what: &'static str) -> Step<Term> {
        match token.kind {
            Kind::IriRef { .. } | Kind::PrefixedName { .. } => Ok(Term::Iri(self.term_iri(token)?)),
            Kind::BlankLabel => Ok(Term::Blank(self.blank_label(token)?)),
            Kind::OpenBracket => {
                self.within(Kind::OpenBracket, |p| {
                    p.expect(
                        Kind::CloseBracket,
                        "expected ']': only '[]' is allowed here",
                    )
                })?;
                Ok(self.fresh())
            }
            _ => Err(self.unexpected(token, what)),
        }
    }

    /// A literal's first token.
    fn starts_literal(kind: Kind) -> bool {
        matches!(
            kind,
            Kind::String { .. }
                | Kind::Integer
                | Kind::Decimal
                | Kind::Double
                | Kind::True
                | Kind::False
        )
    }

    /// `tripleTerm ::= '<<(' ttSubject verb ttObject ')>>'` after the '<<('.
    fn triple_term(&mut self, depth: usize) -> Step<Term> {
        let token = self.take()?;
        let subject = self.node(&token, "expected an IRI or a blank node as subject")?;
        let predicate = self.verb()?;
        let token = self.take()?;
        let object = match token.kind {
            Kind::TripleTermOpen => self.within(Kind::TripleTermOpen, |p| {
                let depth = p.deeper_term(depth, token.start)?;
                p.triple_term(depth)
            })?,
            kind if Self::starts_literal(kind) => self.literal(&token)?,
            _ => self.node(
                &token,
                "expected an IRI, a blank node, a literal or a triple term as object",
            )?,
        };
        self.expect(
            Kind::TripleTermClose,
            "expected ')>>' after the triple term",
        )?;
        Ok(self.add_triple_term(subject, predicate, object))
    }

    /// `reifiedTriple ::= '<<' rtSubject verb rtObject reifier? '>>'` after the '<<': emits
    /// `reifier rdf:reifies <<( s p o )>>`, and is the reifier.
    fn reified_triple(&mut self, depth: usize) -> Step<Term> {
        let token = self.take()?;
        let subject = match token.kind {
            Kind::ReifiedOpen => self.within(Kind::ReifiedOpen, |p| {
                let depth = p.deeper(depth, token.start)?;
                p.reified_triple(depth)
            })?,
            _ => self.node(
                &token,
                "expected an IRI, a blank node or a reified triple as subject",
            )?,
        };
        let predicate = self.verb()?;
        let token = self.take()?;
        let object = match token.kind {
            Kind::ReifiedOpen => self.within(Kind::ReifiedOpen, |p| {
                let depth = p.deeper(depth, token.start)?;
                p.reified_triple(depth)
            })?,
            Kind::TripleTermOpen => self.within(Kind::TripleTermOpen, |p| {
                let depth = p.deeper_term(depth, token.start)?;
                p.triple_term(depth)
            })?,
            kind if Self::starts_literal(kind) => self.literal(&token)?,
            _ => self.node(&token, "expected an object of the reified triple")?,
        };
        let reifier = if self.peek()? == Kind::Tilde {
            self.take()?;
            self.reifier()?
        } else {
            self.fresh()
        };
        self.expect(Kind::ReifiedClose, "expected '>>' after the reified triple")?;
        let term = self.add_triple_term(subject, predicate, object);
        self.emit(reifier, Term::Static(rdf::REIFIES), term);
        Ok(reifier)
    }

    /// `reifier ::= '~' (iri | BlankNode)?` after the '~': the named node, or a fresh one.
    fn reifier(&mut self) -> Step<Term> {
        match self.peek()? {
            Kind::IriRef { .. }
            | Kind::PrefixedName { .. }
            | Kind::BlankLabel
            | Kind::OpenBracket => {
                let token = self.take()?;
                self.node(&token, "expected an IRI or a blank node as the reifier")
            }
            _ => Ok(self.fresh()),
        }
    }

    /// `annotation ::= (reifier | annotationBlock)*` after `subject predicate object`: each
    /// reifier, and each block without one before it (a fresh one), reifies the triple.
    fn annotation(
        &mut self,
        subject: Term,
        predicate: Term,
        object: Term,
        depth: usize,
    ) -> Step<()> {
        let mut term = None;
        let mut reifier = None;
        loop {
            match self.peek()? {
                Kind::Tilde => {
                    self.take()?;
                    let named = self.reifier()?;
                    let triple = match term {
                        Some(triple) => triple,
                        None => *term.insert(self.add_triple_term(subject, predicate, object)),
                    };
                    self.emit(named, Term::Static(rdf::REIFIES), triple);
                    reifier = Some(named);
                }
                Kind::AnnotationOpen => {
                    let token = self.take()?;
                    self.within(Kind::AnnotationOpen, |p| {
                        let depth = p.deeper(depth, token.start)?;
                        let triple = match term {
                            Some(triple) => triple,
                            None => *term.insert(p.add_triple_term(subject, predicate, object)),
                        };
                        let block_subject = match reifier.take() {
                            Some(named) => named,
                            None => {
                                let fresh = p.fresh();
                                p.emit(fresh, Term::Static(rdf::REIFIES), triple);
                                fresh
                            }
                        };
                        p.predicate_object_list(block_subject, depth)?;
                        p.expect(Kind::AnnotationClose, "expected '|}' after the annotation")
                    })?;
                }
                _ => return Ok(()),
            }
        }
    }

    /// A literal from its first token (a string, a number, `true` or `false`); a string's
    /// language tag or datatype follows.
    fn literal(&mut self, token: &Token) -> Step<Term> {
        if let Kind::String { escaped } = token.kind {
            let value = self.push_string(token, escaped)?;
            let kind = match self.peek()? {
                Kind::LangTag { direction } => {
                    let tag = self.take()?;
                    let span = self.push_text(&tag)?;
                    self.arena[span.start as usize..span.end as usize].make_ascii_lowercase();
                    if !self.settings.unchecked
                        && !nrese_rdf::language::is_well_formed(
                            &self.arena[span.start as usize..span.end as usize],
                        )
                    {
                        let error =
                            self.error(tag.start, "a language tag that isn't well-formed BCP 47");
                        self.refuse(error, true)?;
                    }
                    match direction {
                        None => Lit::Language(span),
                        Some(direction) => Lit::DirectionalLanguage(span, direction),
                    }
                }
                Kind::Datatype => {
                    self.take()?;
                    let datatype = self.take()?;
                    let span = self.term_iri(&datatype)?;
                    let iri = &self.arena[span.start as usize..span.end as usize];
                    if self.settings.language_strings.check(iri).is_err() {
                        let error = self.error(datatype.start, UNTAGGED).untagged();
                        self.refuse(error, true)?;
                    }
                    Lit::Typed(span)
                }
                _ => Lit::Simple,
            };
            return Ok(Term::Literal { value, kind });
        }
        let value = self.push_text(token)?;
        let datatype = match token.kind {
            Kind::Integer => xsd::INTEGER,
            Kind::Decimal => xsd::DECIMAL,
            Kind::Double => xsd::DOUBLE,
            _ => xsd::BOOLEAN,
        };
        Ok(Term::Literal {
            value,
            kind: Lit::TypedStatic(datatype),
        })
    }

    /// `'(' object* ')'` after the '(': its first node, or `rdf:nil`.
    fn collection(&mut self, depth: usize) -> Step<Term> {
        let mut head = None;
        let mut last: Option<Term> = None;
        while self.peek()? != Kind::CloseParen {
            let node = self.fresh();
            match last {
                None => head = Some(node),
                Some(previous) => self.emit(previous, Term::Static(rdf::REST), node),
            }
            self.object(node, Term::Static(rdf::FIRST), depth)?;
            last = Some(node);
        }
        self.take()?;
        Ok(match (head, last) {
            (Some(head), Some(last)) => {
                self.emit(last, Term::Static(rdf::REST), Term::Static(rdf::NIL));
                head
            }
            _ => Term::Static(rdf::NIL),
        })
    }
}
