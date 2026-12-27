//! How many statements a load lost with what its parser skipped: those the corrected text would
//! give and the load didn't get (docs/design/quarantine.md, section 1). It reads the skipped text
//! once more with a parser of its own and touches nothing of the load's.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use nrese_rdf_io::{
    MAX_STATEMENT_TEXT, QuadParser, RdfFormat, RdfParseError, RdfParser, RdfSyntaxError,
    SkippedStatement,
};

use super::{FileVersion, LoadFile, percent_encode_iris, rdf_end_tag};

/// The most of a skipped line that is read to count it, whatever the quarantine keeps of it.
pub(super) const MAX_TEXT: u64 = MAX_STATEMENT_TEXT as u64;

/// The most of any other skipped text: its parser holds all that a list in it makes, up to 200
/// times its bytes, and a file is read on several threads.
const MAX_AGAIN: u64 = 64 << 10;

/// What a line of N-Triples or N-Quads held, `line` being its first [`MAX_TEXT`] bytes or more:
/// none where it doesn't start as a statement does, a byte order mark aside, else one. The one is
/// exact where the line reads as a single statement once its IRIs are percent-encoded. Any other
/// may hold a second one, as where files are joined without a line end, or be the first line of one
/// that was broken.
pub(super) fn of_line(source: &LoadFile, line: &[u8]) -> (u64, bool) {
    let start = &line[..line.len().min(MAX_STATEMENT_TEXT)];
    let start = start.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(start);
    if !matches!(start.trim_ascii_start().first(), Some(b'<' | b'_')) {
        return (0, true);
    }
    if line.len() > MAX_STATEMENT_TEXT {
        return (1, true);
    }
    let text = percent_encode_iris(&String::from_utf8_lossy(line)) + "\n";
    let read = parser(source).and_then(|parser| read(parser.for_slice(text.as_bytes()), 0));
    // A `<` in an IRI, percent-encoded now, starts another one: the first has no end.
    let one = read.is_ok_and(|read| read == (1, false)) && !text.contains("%3C");
    (1, !one)
}

/// Whether `text`, of Turtle or TriG, starts with a directive.
fn starts_with_directive(text: &str) -> bool {
    let word = text.split([' ', '\t', '\r', '\n', '<', '"', '\'']).next();
    let is = |name: &&str| word.is_some_and(|word| word.eq_ignore_ascii_case(name));
    text.starts_with('@') || ["prefix", "base", "version"].iter().any(is)
}

/// The statements lost with what `error` skipped, and whether there may be more: a count is exact
/// only where it is certain. Where the file can't be read again, or isn't `version`, the one the
/// load read, any more, it is one, or more: the load has what it needs and goes on.
pub(super) fn count(
    source: &LoadFile,
    version: Option<FileVersion>,
    error: &RdfSyntaxError,
) -> (u64, bool) {
    match (error.statement(), source.format) {
        (Some(skipped), RdfFormat::RdfXml | RdfFormat::Turtle | RdfFormat::TriG) => {
            let count = version.and_then(|version| {
                let file = version.open(&source.path)?;
                let count = read_again(source, &file, error, skipped).ok()?;
                version.is(&file).then_some(count)
            });
            count.unwrap_or((1, true))
        }
        // A JSON-LD element counts as one; a line is for [`of_line`].
        _ => (1, true),
    }
}

/// [`count`] of an RDF/XML element, or a Turtle or TriG statement. The skipped text, its first
/// [`MAX_AGAIN`] bytes, is read as it stands but for its IRIs and language tags, which aren't
/// checked: where that reads to its end, only such a term was wrong, and it gives what its
/// corrected text would. Any other count is a lower bound.
fn read_again(
    source: &LoadFile,
    mut file: &File,
    error: &RdfSyntaxError,
    skipped: &SkippedStatement,
) -> io::Result<(u64, bool)> {
    let (from, context) = (skipped.span.start.offset, &skipped.context);
    let length = skipped.span.end.offset.saturating_sub(from);
    file.seek(SeekFrom::Start(from))?;
    let mut start = file.take(length.min(MAX_AGAIN));
    if source.format == RdfFormat::RdfXml {
        // The statements before the error were loaded.
        let before = (context.len() as u64 + error.location().start.offset).saturating_sub(from);
        let end = rdf_end_tag(context);
        let text = context.as_bytes().chain(start).chain(end.as_bytes());
        let (lost, more) = read(parser(source)?.for_reader(text), before)?;
        return Ok((lost, more || length > MAX_AGAIN));
    }
    let mut kept = Vec::new();
    start.read_to_end(&mut kept)?;
    let text = String::from_utf8_lossy(&kept);
    if starts_with_directive(&text) {
        // Without its dot it may have taken a statement with it.
        return Ok((0, true));
    }
    let read = |text: &str| {
        // In one piece: a reader would clear 64 KiB for its window at each statement.
        let text = [context.as_str(), text].concat();
        read(parser(source)?.for_slice(text.as_bytes()), 0)
    };
    match read(&text)? {
        (lost, false) if length <= MAX_AGAIN => Ok((lost, false)),
        _ => Ok((read(&percent_encode_iris(&text))?.0, true)),
    }
}

fn parser(source: &LoadFile) -> io::Result<RdfParser> {
    let parser = RdfParser::from_format(source.format)
        .unchecked()
        .repairing(|_, _| ());
    match &source.base {
        Some(base) => parser.with_base_iri(base).map_err(io::Error::other),
        None => Ok(parser),
    }
}

/// The statements `quads` gives from the byte `before` on. `true` if it can't be read to its end:
/// then those it gave, or one.
fn read<R: Read>(mut quads: QuadParser<'_, R>, before: u64) -> io::Result<(u64, bool)> {
    let mut lost = 0;
    loop {
        match quads.next_ref() {
            Some(Ok(_)) => lost += u64::from(quads.reached() >= Some(before)),
            Some(Err(RdfParseError::Io(error))) => return Err(error),
            Some(Err(_)) => return Ok((lost.max(1), true)),
            None => return Ok((lost, false)),
        }
    }
}
