//! How many statements a load lost with what its parser skipped: those the corrected text would
//! give and the load didn't get (docs/design/quarantine.md, section 1). It reads the file once more
//! with a parser of its own and touches nothing of the load's.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use nrese_rdf_io::{MAX_STATEMENT_TEXT, RdfFormat, RdfParseError, RdfParser, RdfSyntaxError};

use super::{LoadFile, percent_encode_iris, rdf_end_tag};
use crate::error::StoreResult;

/// The most of a skipped text that is read to count it, whatever the quarantine keeps of it.
pub(super) const MAX_TEXT: u64 = MAX_STATEMENT_TEXT as u64;

/// What a line of N-Triples or N-Quads refused at its byte `at` held: one statement. There may be
/// more if one ended before that byte, as where files are joined without a line end. A line that
/// starts with `VERSION`, a directive, holds none itself: no statement starts with a letter. `line`
/// is its first [`MAX_TEXT`] bytes or more, which aren't read.
pub(super) fn of_line(line: &[u8], at: u64) -> (u64, bool) {
    let line = &line[..line.len().min(MAX_STATEMENT_TEXT)];
    let word = line.trim_ascii_start().get(..7);
    let directive = word.is_some_and(|word| word.eq_ignore_ascii_case(b"version"));
    let before = usize::try_from(at).ok().and_then(|at| line.get(..at));
    let ended = before.is_none_or(|before| before.trim_ascii_end().ends_with(b"."));
    (u64::from(!directive), directive || ended)
}

/// Whether `text`, of Turtle or TriG, starts with a directive.
fn starts_with_directive(text: &str) -> bool {
    let word = text.split([' ', '\t', '\r', '\n', '<', '"', '\'']).next();
    let is = |name: &&str| word.is_some_and(|word| word.eq_ignore_ascii_case(name));
    text.starts_with('@') || ["prefix", "base", "version"].iter().any(is)
}

/// The statements lost with what `error` skipped, and whether there may be more: a count is exact
/// only where it is certain. The skipped text is read as it stands but for its IRIs and language
/// tags, which aren't checked: where that reads to its end, only such a term was wrong, and it
/// gives what its corrected text would. Any other count is a lower bound.
pub(super) fn count(source: &LoadFile, error: &RdfSyntaxError) -> StoreResult<(u64, bool)> {
    let skipped = match (error.statement(), source.format) {
        (Some(skipped), RdfFormat::RdfXml | RdfFormat::Turtle | RdfFormat::TriG) => skipped,
        // A JSON-LD element counts as one; a line is for [`of_line`].
        _ => return Ok((1, true)),
    };
    let (from, context) = (skipped.span.start.offset, &skipped.context);
    let length = skipped.span.end.offset.saturating_sub(from);
    let mut file = File::open(&source.path)?;
    file.seek(SeekFrom::Start(from))?;
    if source.format == RdfFormat::RdfXml {
        // The statements before the error were loaded.
        let before = (context.len() as u64 + error.location().start.offset).saturating_sub(from);
        let end = rdf_end_tag(context);
        let text = context
            .as_bytes()
            .chain(file.take(length))
            .chain(end.as_bytes());
        return read(source, text, before);
    }
    let mut kept = Vec::new();
    file.take(length.min(MAX_TEXT)).read_to_end(&mut kept)?;
    let text = String::from_utf8_lossy(&kept);
    if starts_with_directive(&text) {
        // Without its dot it may have taken a statement with it.
        return Ok((0, true));
    }
    let read = |text: &str| read(source, context.as_bytes().chain(text.as_bytes()), 0);
    match read(&text)? {
        (lost, false) if length <= MAX_TEXT => Ok((lost, false)),
        _ => Ok((read(&percent_encode_iris(&text))?.0, true)),
    }
}

/// The statements `text` gives from the byte `before` on. `true` if it can't be read to its end:
/// then those it gave, or one.
fn read(source: &LoadFile, text: impl Read, before: u64) -> StoreResult<(u64, bool)> {
    let mut parser = RdfParser::from_format(source.format)
        .unchecked()
        .repairing(|_, _| ());
    if let Some(base) = &source.base {
        parser = parser.with_base_iri(base).map_err(io::Error::other)?;
    }
    let mut quads = parser.for_reader(text);
    let mut lost = 0;
    loop {
        match quads.next_ref() {
            Some(Ok(_)) => lost += u64::from(quads.reached() >= Some(before)),
            Some(Err(RdfParseError::Io(error))) => return Err(error.into()),
            Some(Err(_)) => return Ok((lost.max(1), true)),
            None => return Ok((lost, false)),
        }
    }
}
