//! Input: the bytes of a document, from a slice or a reader, a line at a time.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::path::PathBuf;

use memchr::{memchr2, memchr2_iter};

use crate::RdfParseError;

/// Where the input comes from.
enum Source<'a, R> {
    Slice(&'a [u8]),
    Reader {
        reader: R,
        buffer: Vec<u8>,
        /// The unread bytes are `buffer[start..end]`.
        start: usize,
        end: usize,
        eof: bool,
    },
}

/// The lines of the document before a chunk's first line, counted only when an error has to
/// name its line: a parallel parse cuts the document at byte offsets, and counting the line
/// ends before every cut would put a pass over the whole input on the parse's path.
pub(crate) enum Before<'a> {
    /// A whole document, or a chunk whose first line is known.
    Lines(u64),
    /// The document's bytes, and where the chunk begins in them.
    Bytes(&'a [u8], usize),
    /// The file's first `.1` bytes.
    File(PathBuf, u64),
}

impl Before<'_> {
    /// The number of lines before the chunk: the line ends there, as [`Lines::next`] counts them
    /// (a chunk starts after one, or between its `\r` and `\n`).
    fn count(&self) -> io::Result<u64> {
        let (lines, last, next) = match self {
            Before::Lines(n) => return Ok(*n),
            Before::File(_, 0) => return Ok(0),
            Before::Bytes(bytes, start) => {
                let (before, chunk) = bytes.split_at(*start);
                let last = before.last().copied().unwrap_or_default();
                (line_ends(before, 0), last, chunk.first().copied())
            }
            Before::File(path, length) => {
                // Asked before it is opened: a pipe in its place would wait.
                if !std::fs::metadata(path)?.is_file() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let mut file = File::open(path)?.take(*length);
                let mut buffer = vec![0_u8; COUNTED];
                let (mut lines, mut last) = (0, 0);
                loop {
                    match file.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            lines += line_ends(&buffer[..n], last);
                            last = buffer[n - 1];
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error),
                    }
                }
                let next = file.into_inner().read(&mut buffer[..1])?;
                (lines, last, (next == 1).then_some(buffer[0]))
            }
        };
        // A chunk that begins between the two returns the `\n` as an empty line, and counts it.
        Ok(lines - u64::from((last, next) == (b'\r', Some(b'\n'))))
    }
}

/// What is read of a file at a time to count its lines.
const COUNTED: usize = 1 << 20;

/// The line ends in `text`, which follows the byte `before`: each `\n` and each `\r`, but one
/// for the two of `\r\n`.
fn line_ends(text: &[u8], before: u8) -> u64 {
    let after_return = |i: usize| i.checked_sub(1).map_or(before, |i| text[i]) == b'\r';
    memchr2_iter(b'\n', b'\r', text)
        .filter(|&i| text[i] == b'\r' || !after_return(i))
        .count() as u64
}

/// Whether the byte `at` is the `\n` of a `\r\n`, whose `\r` ended the line before. Only an
/// empty line has to ask.
#[cold]
fn follows_return(text: &[u8], at: usize) -> bool {
    at > 0 && text[at - 1..=at] == *b"\r\n"
}

/// Lines of a document (ending at `\n`, `\r` or `\r\n`, as N-Triples' `EOL` allows). A line is
/// returned as a range, to borrow with [`Lines::slice`] until the next call: callers can
/// skip lines without holding a borrow. The reader's buffer grows for a line longer than it.
pub(crate) struct Lines<'a, R> {
    source: Source<'a, R>,
    /// The document's lines before these: an error's line is the document's.
    before: Before<'a>,
    /// Their number, once counted: every error after the first takes it from here.
    counted: Cell<Option<u64>>,
    /// The byte offset of the next line, and the number of lines returned so far.
    offset: u64,
    line: u64,
    /// The offset of the line returned last.
    line_start: u64,
    /// Where the slice's next line starts.
    position: usize,
    /// The line returned last has no terminator: the input ended inside it.
    pub(crate) unterminated: bool,
}

const INITIAL_BUFFER: usize = 64 * 1024;

impl<'a> Lines<'a, io::Empty> {
    /// The lines of `bytes`, which start at byte `offset` of the document.
    pub(crate) fn from_slice(bytes: &'a [u8], offset: u64) -> Self {
        Self {
            source: Source::Slice(bytes),
            before: Before::Lines(0),
            counted: Cell::new(None),
            offset,
            line: 0,
            line_start: offset,
            position: 0,
            unterminated: false,
        }
    }
}

impl<R: Read> Lines<'static, R> {
    /// The lines `reader` gives, which start at byte `offset` of the document.
    pub(crate) fn from_reader(reader: R, offset: u64) -> Self {
        Self {
            source: Source::Reader {
                reader,
                buffer: vec![0; INITIAL_BUFFER],
                start: 0,
                end: 0,
                eof: false,
            },
            before: Before::Lines(0),
            counted: Cell::new(None),
            offset,
            line: 0,
            line_start: offset,
            position: 0,
            unterminated: false,
        }
    }
}

impl<'a, R: Read> Lines<'a, R> {
    /// These lines as a chunk after the document's lines `before`.
    pub(crate) fn after(mut self, before: Before<'a>) -> Self {
        self.before = before;
        self
    }

    /// `error`, a syntax error's line counted in the document, or unknown if the lines before
    /// can't be counted (an I/O error as it is).
    pub(crate) fn in_document(&self, error: RdfParseError) -> RdfParseError {
        match (error, &self.before) {
            (RdfParseError::Syntax(syntax), Before::Lines(0)) => RdfParseError::Syntax(syntax),
            (RdfParseError::Syntax(syntax), _) => match self.lines_before() {
                Ok(lines) => RdfParseError::Syntax(syntax.after_lines(lines)),
                Err(_) => RdfParseError::Syntax(syntax.without_lines()),
            },
            (error, _) => error,
        }
    }

    /// `error`, the line returned last failing, in the document ([`Self::in_document`]): a
    /// statement or a directive alike. Without its terminator the input ended inside it, so
    /// the error ends the document, which may be cut off.
    pub(crate) fn failed(&self, error: RdfParseError) -> RdfParseError {
        self.in_document(error).ending(self.unterminated, true)
    }

    /// The document's lines before these, counted at the first error and kept: counting
    /// reads the document up to the chunk, and a recovering parse can meet an error on every
    /// line (D16-546: N-Quads named `.nt`, each line counted again, took time quadratic in
    /// the file).
    fn lines_before(&self) -> io::Result<u64> {
        if let Some(lines) = self.counted.get() {
            return Ok(lines);
        }
        let lines = self.before.count()?;
        self.counted.set(Some(lines));
        Ok(lines)
    }
}

impl<R: Read> Lines<'_, R> {
    /// The number of the line returned last (from 0 in this input), and its byte offset.
    pub(crate) fn position(&self) -> (u64, u64) {
        (self.line.saturating_sub(1), self.line_start)
    }

    pub(crate) fn reader(&self) -> Option<&R> {
        match &self.source {
            Source::Slice(_) => None,
            Source::Reader { reader, .. } => Some(reader),
        }
    }

    /// The byte offset the line returned last ends at, before its terminator.
    pub(crate) fn end(&self) -> u64 {
        self.offset - u64::from(!self.unterminated)
    }

    /// The line `range` (from [`Lines::next`]).
    pub(crate) fn slice(&self, range: Range<usize>) -> &[u8] {
        match &self.source {
            Source::Slice(bytes) => &bytes[range],
            Source::Reader { buffer, .. } => &buffer[range],
        }
    }

    /// The next line, without its terminator; `None` at the end.
    pub(crate) fn next(&mut self) -> io::Result<Option<Range<usize>>> {
        let (from, length, consumed) = match &mut self.source {
            Source::Slice(bytes) => {
                let (length, consumed) = loop {
                    let rest = &bytes[self.position..];
                    if rest.is_empty() {
                        return Ok(None);
                    }
                    match memchr2(b'\n', b'\r', rest) {
                        Some(0) if follows_return(bytes, self.position) => {
                            self.position += 1;
                            self.offset += 1;
                        }
                        Some(i) => break (i, i + 1),
                        None => break (rest.len(), rest.len()),
                    }
                };
                let from = self.position;
                self.position += consumed;
                (from, length, consumed)
            }
            Source::Reader {
                reader,
                buffer,
                start,
                end,
                eof,
            } => {
                let found = loop {
                    match memchr2(b'\n', b'\r', &buffer[*start..*end]) {
                        Some(0) if follows_return(buffer, *start) => {
                            *start += 1;
                            self.offset += 1;
                            continue;
                        }
                        Some(i) => break (*start, i, i + 1),
                        None => {}
                    }
                    if *eof {
                        if start == end {
                            return Ok(None);
                        }
                        break (*start, *end - *start, *end - *start);
                    }
                    // Keep the partial line and the byte before it, and make room for more.
                    if *start > 1 {
                        buffer.copy_within(*start - 1..*end, 0);
                        *end -= *start - 1;
                        *start = 1;
                    }
                    if *end == buffer.len() {
                        buffer.resize(buffer.len() * 2, 0);
                    }
                    match reader.read(&mut buffer[*end..]) {
                        Ok(0) => *eof = true,
                        Ok(n) => *end += n,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error),
                    }
                };
                *start = found.0 + found.2;
                found
            }
        };
        self.line_start = self.offset;
        self.offset += consumed as u64;
        self.line += 1;
        self.unterminated = consumed == length;
        Ok(Some(from..from + length))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all<R: Read>(mut lines: Lines<'_, R>) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(range) = lines.next().unwrap() {
            out.push(String::from_utf8(lines.slice(range).to_vec()).unwrap());
        }
        out
    }

    #[test]
    fn lines_end_at_either_terminator() {
        let text = b"a\nbb\r\nccc\rd";
        let expected = ["a", "bb", "ccc", "d"];
        assert_eq!(all(Lines::from_slice(text, 0)), expected);
        assert_eq!(all(Lines::from_reader(&text[..], 0)), expected);
    }

    /// `\r\n` is one line end where a buffer ends between the two, or a chunk begins there.
    #[test]
    fn a_line_end_in_two_pieces_is_one() {
        /// The number, from 0, of the document's line `b`.
        fn line<R: Read>(mut lines: Lines<'_, R>) -> u64 {
            while let Some(range) = lines.next().unwrap() {
                if lines.slice(range) == b"b" {
                    return lines.lines_before().unwrap() + lines.position().0;
                }
            }
            panic!("no line b")
        }
        let path =
            std::env::temp_dir().join(format!("nrese-rdf-io-ends-in-{}.nt", std::process::id()));
        let mut wrong = Vec::new();
        for piece in [INITIAL_BUFFER, COUNTED] {
            for length in piece - 3..=piece + 1 {
                // Four line ends: `\r\n` twice, `\r`, and `\r\n` again.
                let text = [&vec![b'x'; length][..], b"\r\n\r\n\r\r\nb\n"].concat();
                std::fs::write(&path, &text).unwrap();
                let mut told = vec![
                    line(Lines::from_slice(&text, 0)),
                    line(Lines::from_reader(&text[..], 0)),
                ];
                for start in length + 1..=length + 7 {
                    let chunk = || Lines::from_reader(&text[start..], start as u64);
                    told.push(line(chunk().after(Before::Bytes(&text, start))));
                    told.push(line(
                        chunk().after(Before::File(path.clone(), start as u64)),
                    ));
                }
                if told.iter().any(|&line| line != 4) {
                    wrong.push((length, told));
                }
            }
        }
        std::fs::remove_file(&path).unwrap();
        assert!(wrong.is_empty(), "{wrong:?}");
        assert_eq!(line(Lines::from_reader(Trickle(b"a\r\n\r\rb\r\n"), 0)), 3);
    }

    #[test]
    fn a_line_longer_than_the_buffer_grows_it() {
        let long = "x".repeat(INITIAL_BUFFER * 3);
        let text = format!("{long}\nshort\n");
        let lines = all(Lines::from_reader(text.as_bytes(), 0));
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), INITIAL_BUFFER * 3);
    }

    /// A reader that returns one byte per call.
    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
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
    fn short_reads_make_no_difference() {
        let text = b"one\ntwo\nthree";
        assert_eq!(
            all(Lines::from_reader(Trickle(text), 0)),
            ["one", "two", "three"]
        );
        let mut lines = Lines::from_reader(&text[..], 100);
        lines.next().unwrap();
        lines.next().unwrap();
        assert_eq!(lines.position(), (1, 104));
    }

    /// The lines before a chunk are counted in a plain file only: opening a pipe that came to
    /// its place would wait for somebody to write into it.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_the_files_place_isnt_waited_for() {
        let path = std::env::temp_dir().join(format!("nrese-rdf-io-pipe-{}", std::process::id()));
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success(), "setup: a pipe");
        let (tell, told) = std::sync::mpsc::channel();
        let pipe = path.clone();
        std::thread::spawn(move || {
            let lines = Lines::from_reader(io::empty(), 6).after(Before::File(pipe, 6));
            tell.send(lines.lines_before().is_err())
        });
        let refused = told.recv_timeout(std::time::Duration::from_secs(10));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(refused, Ok(true), "it waited, or counted lines in a pipe");
    }

    /// A chunk counts the document's lines before it once, at its first error, not again at
    /// each error after it (D16-546). The file changes under the chunk after the first error:
    /// a second count would see other lines.
    #[test]
    fn a_chunk_counts_the_lines_before_it_once() {
        let path =
            std::env::temp_dir().join(format!("nrese-rdf-io-before-{}.nt", std::process::id()));
        std::fs::write(&path, "a\nb\nc\n").unwrap();
        let lines = Lines::from_reader(io::empty(), 6).after(Before::File(path.clone(), 6));
        let line = |lines: &Lines<'_, io::Empty>| {
            let error = crate::RdfSyntaxError::new("bad", Default::default()..Default::default());
            match lines.in_document(error.into()) {
                RdfParseError::Syntax(syntax) => syntax.location().start.line,
                other => panic!("a syntax error, not {other}"),
            }
        };
        let first = line(&lines);
        std::fs::write(&path, "\n\n\n\n\n\n").unwrap();
        let second = line(&lines);
        std::fs::remove_file(&path).unwrap();
        assert_eq!((first, second), (3, 3), "the second counted again");
    }
}
