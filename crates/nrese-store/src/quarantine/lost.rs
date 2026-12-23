//! How many statements a load lost with what its parser skipped: those the corrected text would
//! give and the load didn't get (docs/design/quarantine.md, section 1). It reads the file once more
//! with a parser of its own and touches nothing of the load's.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use nrese_rdf_io::{RdfFormat, RdfParseError, RdfParser, RdfSyntaxError};

use super::{LoadFile, MAX_TEXT, percent_encode_iris, rdf_end_tag};
use crate::error::StoreResult;

/// Whether `text` is a directive, which holds no statement: none starts with one of these words.
pub(super) fn is_directive(text: &str) -> bool {
    let word = text
        .trim_start()
        .split([' ', '\t', '\r', '\n', '<', '"', '\''])
        .next();
    let word = word.unwrap_or_default().trim_start_matches('@');
    ["prefix", "base", "version"]
        .iter()
        .any(|name| word.eq_ignore_ascii_case(name))
}

/// The statements lost with what `error` skipped, and whether there may be more. The skipped text
/// is read with its IRIs and language tags unchecked, so that it gives what its corrected text
/// would. Where more than a term is wrong that reading fails too: at least what it gave, or one. A
/// JSON-LD element counts as one, and there may always be more.
pub(super) fn count(source: &LoadFile, error: &RdfSyntaxError) -> StoreResult<(u64, bool)> {
    let skipped = match (error.statement(), source.format) {
        (Some(skipped), RdfFormat::RdfXml | RdfFormat::Turtle | RdfFormat::TriG) => skipped,
        (_, RdfFormat::NTriples | RdfFormat::NQuads) => return Ok((1, false)),
        _ => return Ok((1, true)),
    };
    let (from, context) = (skipped.span.start.offset, &skipped.context);
    let length = skipped.span.end.offset.saturating_sub(from);
    let mut file = File::open(&source.path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut parser = RdfParser::from_format(source.format)
        .unchecked()
        .repairing(|_, _| ());
    let (mut before, mut more) = (0, false);
    let text: Box<dyn Read> = if source.format == RdfFormat::RdfXml {
        if let Some(base) = &source.base {
            parser = parser.with_base_iri(base).map_err(io::Error::other)?;
        }
        // The statements before the error were loaded.
        before = (context.len() as u64 + error.location().start.offset).saturating_sub(from);
        Box::new(file.take(length))
    } else {
        let mut kept = Vec::new();
        file.take(length.min(MAX_TEXT)).read_to_end(&mut kept)?;
        let kept = String::from_utf8_lossy(&kept);
        let encoded = percent_encode_iris(&kept);
        // Cut off, or a `<` inside an IRI: a missing `>` may have hidden what stands between.
        let opened = |text: &str| text.matches("%3C").count();
        more = length > MAX_TEXT || opened(&encoded) > opened(&kept);
        Box::new(io::Cursor::new(encoded))
    };
    let end = rdf_end_tag(context);
    let mut quads = parser.for_reader(context.as_bytes().chain(text).chain(end.as_bytes()));
    let mut lost = 0;
    loop {
        match quads.next_ref() {
            Some(Ok(_)) => lost += u64::from(quads.reached() >= Some(before)),
            Some(Err(RdfParseError::Io(error))) => return Err(error.into()),
            Some(Err(_)) => return Ok((lost.max(1), true)),
            None => return Ok((lost, more)),
        }
    }
}
