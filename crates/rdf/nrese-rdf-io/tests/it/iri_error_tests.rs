//! What a user reads when an IRI in `<...>` is refused, in the line formats and in Turtle and
//! TriG: the error's text, its line, column and byte offset, and the statement a recovering
//! parse skips (what bulk load's quarantine keeps). The first fault from the left is named
//! (`IRIREF`, N-Triples §2.2 and Turtle §6.5: the characters and escapes it can hold); an IRI
//! without one that still isn't an IRI is refused as a whole.

use std::io::Read;

use nrese_rdf::escape::unicode_escape;
use nrese_rdf::{Iri, Term};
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

/// The first fault of an IRI as written, by the grammar's `IRIREF` alone
/// (`[^#x00-#x20<>"{}|^`\] | UCHAR`; an escape may not stand for what it leaves out): its byte
/// and the line formats' words for it. Without one, the IRI with its escapes decoded.
fn first_fault(written: &str) -> Result<String, (usize, &'static str)> {
    let left_out = |c: char| c <= ' ' || "<>\"{}|^`\\".contains(c);
    let (mut decoded, mut rest) = (String::new(), written);
    while let Some(c) = rest.chars().next() {
        let at = written.len() - rest.len();
        let (c, width) = match c {
            '\\' => {
                let escaped = unicode_escape(rest.as_bytes(), 0).ok_or((at, ESCAPE))?;
                if left_out(escaped) {
                    return Err((at, ESCAPED));
                }
                (escaped, if rest.starts_with("\\u") { 6 } else { 10 })
            }
            c if left_out(c) => return Err((at, CHARACTER)),
            c => (c, c.len_utf8()),
        };
        decoded.push(c);
        rest = &rest[width..];
    }
    Ok(decoded)
}

/// An IRI, absolute or relative, with one piece put in at any place, is read as it is, or refused
/// at its first fault, wherever in the statement it stands: `first_fault`, then RFC 3987 for the
/// whole (`nrese_rdf::Iri`, which has its own tests).
#[test]
fn an_iri_with_anything_put_in_is_read_or_refused_at_its_first_fault() {
    let places = [
        "<{}> <http://e/p> <http://e/o> .\n",
        "<http://e/ü> <{}> <http://e/o> .\n",
        "<http://e/ü> <http://e/p> <{}> .\n",
        "<http://e/ü> <http://e/p> \"v\"^^<{}> .\n",
    ];
    let whole = "http://u:p@h.example:80/a/../b?q=1#f http://[2001:db8::7]:8/x urn:a:b http://e/ü \
                 ../a/./b?q#f //h/p #f ";
    let pieces = "< \" { } | ^ ` \\ \\u0061 \\U0001F980 \\u00 \\uD800 \\u0020 \\u003C \\u007F \
                  \\U00110000 % %4 %41 %zz [ ] : @ / // ? # 1 .. \u{7F} é \u{E000} \u{FFFE} 🦀 ";
    let controls: String = ('\0'..=' ').filter(|c| !"\n\r".contains(*c)).collect();
    let controls = controls.split_inclusive(|_: char| true);
    let pieces: Vec<&str> = pieces.split(' ').chain(controls).collect();
    let mut iris = Vec::new();
    for iri in whole.split(' ') {
        for at in (0..=iri.len()).filter(|&at| iri.is_char_boundary(at)) {
            iris.extend(
                pieces
                    .iter()
                    .map(|p| format!("{}{p}{}", &iri[..at], &iri[at..])),
            );
        }
    }
    // `<<` opens another construct.
    iris.retain(|iri| !iri.starts_with('<'));

    let base = Iri::parse("http://b/c/d?e").unwrap();
    let turtle = RdfParser::from_format(RdfFormat::Turtle);
    let based = turtle.clone().with_base_iri(base.as_str()).unwrap();
    let parsers = [RdfParser::from_format(RdfFormat::NTriples), turtle, based];
    let mut table = Table::default();
    for (i, written) in iris.iter().enumerate() {
        let place = i % places.len();
        let start = places[place].find("{}").unwrap();
        let line = places[place].replace("{}", written);
        let at = |i: usize| position(line.as_bytes(), start + i);
        let refuse = |message: &str, from, to| Err((message.to_owned(), at(from)..at(to)));
        // The line formats, then Turtle without a base and with one.
        let expected = match first_fault(written) {
            Err((from, message)) => {
                let to = from + if message == CHARACTER { 1 } else { 2 };
                let turtle = refuse(TURTLE, from, from);
                [refuse(message, from, to), turtle.clone(), turtle]
            }
            Ok(iri) => {
                let absolute = |message, to| match Iri::parse(iri.as_str()) {
                    Ok(iri) => Ok(format!("<{iri}>")),
                    Err(_) => refuse(message, 0, to),
                };
                let resolved = match base.resolve(&iri) {
                    Ok(iri) => Ok(format!("<{iri}>")),
                    Err(error) => refuse(&format!("an invalid IRI: {error}"), 0, 0),
                };
                [
                    absolute(NOT_ABSOLUTE, written.len()),
                    absolute(NO_BASE, 0),
                    resolved,
                ]
            }
        };
        for ((k, parser), expected) in parsers.iter().enumerate().zip(expected) {
            let got = match parser.clone().for_slice(line.as_bytes()).next() {
                Some(Ok(quad)) => Ok(match (place, &quad.object) {
                    (0, _) => quad.subject.to_string(),
                    (1, _) => quad.predicate.to_string(),
                    (_, Term::Literal(literal)) => literal.datatype().to_string(),
                    (_, object) => object.to_string(),
                }),
                Some(Err(RdfParseError::Syntax(error))) => {
                    Err((error.message().to_owned(), error.location()))
                }
                other => panic!("{line}: {other:?}"),
            };
            table.row(true, (k, written), same(got, expected));
        }
    }
    table.done();
}
