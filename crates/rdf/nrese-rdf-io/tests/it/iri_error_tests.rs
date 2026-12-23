//! What a user reads when an IRI in `<...>` is refused, in the line formats and in Turtle and
//! TriG: the error's text, its line, column and byte offset, and the statement a recovering
//! parse skips (what bulk load's quarantine keeps). The first fault from the left is named
//! (`IRIREF`, N-Triples §2.2 and Turtle §6.5: the characters and escapes it can hold); an IRI
//! without one that still isn't an IRI is refused as a whole.

use std::io::Read;

use nrese_rdf_io::{QuadParser, RdfFormat, RdfParseError, RdfParser, RdfSyntaxError, TextPosition};

use crate::table::{Table, same};
use crate::turtle_tests::Trickle;

const CHARACTER: &str = "a character IRIs can't hold";
const ESCAPE: &str = "an invalid escape in an IRI";
const ESCAPED: &str = "an escape for a character IRIs can't hold";
const NOT_ABSOLUTE: &str = "not an absolute IRI";
const TURTLE: &str = "a character or escape IRIs can't hold";
const NO_BASE: &str = "a relative or invalid IRI without a base";

const GOOD: &str = "<http://e/s> <http://e/p> <http://e/o> .\n";

/// Where byte `offset` of `document` is: lines and characters counted from 0.
fn position(document: &[u8], offset: usize) -> TextPosition {
    let before = String::from_utf8_lossy(&document[..offset]);
    let line = before.rsplit('\n').next().unwrap_or_default();
    TextPosition {
        line: before.matches('\n').count() as u64,
        column: line.chars().count() as u64,
        offset: offset as u64,
    }
}

/// `None` for each statement read, and each syntax error.
fn outcomes<R: Read>(items: QuadParser<'_, R>) -> Vec<Option<RdfSyntaxError>> {
    let outcome = |item| match item {
        Ok(_) => None,
        Err(RdfParseError::Syntax(error)) => Some(error),
        Err(error) => panic!("a syntax error, not {error}"),
    };
    items.map(outcome).collect()
}

/// `statement`, between two good ones, is refused with `message` at its part in `⟦⟧` (which
/// aren't in the document; `¿` stands for a byte that isn't UTF-8), and skipped when recovering
/// and in the line formats: from a slice, a reader and a reader giving one byte at a time.
fn refused(parser: &RdfParser, statement: &str, message: &str) -> Result<(), String> {
    let [before, fault, after] = statement.split(['⟦', '⟧']).collect::<Vec<_>>()[..] else {
        return Err("one part in ⟦⟧".to_owned());
    };
    let bytes = |text: &str| {
        text.split('¿')
            .map(str::as_bytes)
            .collect::<Vec<_>>()
            .join(&0xFF)
    };
    let parts = [GOOD, before, fault, after, "\n", GOOD].map(bytes);
    let document = parts.concat();
    let after = |n: usize| position(&document, parts[..n].iter().map(Vec::len).sum());
    // Turtle names where the fault begins, the line formats its extent too.
    let lines = matches!(parser.format(), RdfFormat::NTriples | RdfFormat::NQuads);
    let place = after(2)..after(if lines { 3 } else { 2 });
    let (line, column) = (place.start.line + 1, place.start.column + 1);
    let text = format!("line {line}, column {column}: {message}");

    for (recovering, parser) in [(false, parser.clone()), (true, parser.clone().recovering())] {
        for items in [
            outcomes(parser.clone().for_slice(&document)),
            outcomes(parser.clone().for_reader(&document[..])),
            outcomes(parser.for_reader(Trickle(&document))),
        ] {
            let error = match (recovering || lines, items.as_slice()) {
                (false, [None, Some(error)]) | (true, [None, Some(error), None]) => error,
                _ => return Err(format!("recovering {recovering}: got {items:?}")),
            };
            same(error.location(), place.clone())?;
            same(error.to_string(), text.clone())?;
            if recovering {
                let span = &error.statement().ok_or("no skipped statement")?.span;
                // Its column is in bytes in Turtle, in characters in the line formats.
                let place = |at: &TextPosition| (at.line, at.offset);
                same(
                    [&span.start, &span.end].map(place),
                    [&after(1), &after(4)].map(place),
                )?;
            }
        }
    }
    Ok(())
}

#[test]
fn a_refused_iri_is_named_by_its_first_fault() {
    let lines = [RdfFormat::NTriples, RdfFormat::NQuads].map(RdfParser::from_format);
    let turtle = [RdfFormat::Turtle, RdfFormat::TriG].map(RdfParser::from_format);
    let based = turtle
        .clone()
        .map(|parser| parser.with_base_iri("http://b/c/d").unwrap());
    let mut table = Table::default();
    let mut check = |parsers: &[RdfParser], statement: &str, message: &str| {
        for parser in parsers {
            let outcome = refused(parser, statement, message);
            table.row(true, (parser.format(), statement, message), outcome);
        }
    };
    // The fault, and the line formats' words for it. The ü makes columns and offsets differ.
    for (iri, message) in [
        ("http://e/a⟦|⟧b", CHARACTER),
        ("http://e/ü⟦{⟧b}c d", CHARACTER),
        ("http://e/\\u0041⟦^⟧\\q", CHARACTER),
        ("a%zz⟦<⟧", CHARACTER),
        ("http://e/a⟦\\q⟧ b", ESCAPE),
        ("http://e/a⟦\\u⟧0020 b", ESCAPED),
    ] {
        let statement = format!("<http://e/ü> <http://e/p> <{iri}> .");
        check(&lines, &statement, message);
        check(&turtle, &statement, TURTLE);
        check(&based, &statement, TURTLE);
    }
    // No such fault, and not an IRI.
    for iri in ["http://e/a%zz", "http://e/\\u0061%zz"] {
        let statement = format!("<http://e/ü> <http://e/p> <⟦{iri}⟧> .");
        let percent = "an invalid IRI: invalid IRI: a malformed percent encoding at byte 10";
        check(&lines, &statement, NOT_ABSOLUTE);
        check(&turtle, &statement, NO_BASE);
        check(&based, &statement, percent);
    }
    // What only one side has: a line is read as UTF-8 before its terms, Turtle by the token; and
    // a line break ends the one and is a character in the other.
    let bad_line = "<http://e/a b> <http://e/p> <http://e/⟦¿⟧> .";
    let bad_token = "<http://e/ü> <http://e/p> <http://e/a b⟦¿⟧> .";
    let broken = "<http://e/ü> <http://e/p>\n <http://e/ü⟦\n⟧b> .";
    check(&lines, bad_line, "invalid UTF-8");
    check(&turtle, bad_token, "invalid UTF-8");
    check(&turtle, broken, TURTLE);
    for open in ["http://e/o", "http://e/\\u0061"] {
        let statement = format!("<http://e/ü> <http://e/p> ⟦<{open} .⟧");
        check(&lines, &statement, "an IRI without its closing '>'");
    }
    table.done();
}
