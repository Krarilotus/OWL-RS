//! Binary RDF allocates what a document holds, never what its records declare: a long
//! declared string and a large declared value id cost no more than their bytes, and a value
//! declared once and referred to many times is held once. Triple terms nest no deeper than
//! [`MAX_TRIPLE_TERM_DEPTH`], inline and through declarations alike; and RDF/XML holds no more
//! than the one statement an `rdf:parseType="Triple"` element describes. Measured
//! (`nrese_exec::measure`, every thread counts), so this file is a test binary of its own.

use nrese_exec::measure;
use nrese_rdf::{MAX_TRIPLE_TERM_DEPTH, Quad, TermTooDeep, triple_depth};
use nrese_rdf_io::{RdfFormat, RdfParseError, RdfParser};

#[global_allocator]
static ALLOCATOR: measure::Measured<std::alloc::System> = measure::Measured(std::alloc::System);

/// A version 2 header in UTF-8, then `records`.
fn document(records: &[u8]) -> Vec<u8> {
    let mut bytes = b"BRDF".to_vec();
    bytes.extend_from_slice(&2i32.to_be_bytes());
    bytes.push(5);
    bytes.extend_from_slice(b"UTF-8");
    bytes.extend_from_slice(records);
    bytes
}

fn varint(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

#[test]
fn declared_sizes_allocate_only_what_arrives() {
    if !measure::alone() {
        return;
    }
    // A plain literal declared 256 MiB long, with 16 bytes of it present.
    let mut long_string = vec![3, 0, 3];
    varint(1 << 28, &mut long_string);
    long_string.extend_from_slice(&[b'x'; 16]);
    // A value declared at id 2^20 (null), then the end: a valid, empty document.
    let mut high_id = vec![3];
    varint(1 << 20, &mut high_id);
    high_id.extend_from_slice(&[0, 127]);
    for (name, records, ok) in [
        ("long string", long_string, false),
        ("high id", high_id, true),
    ] {
        let bytes = document(&records);
        for reader in [false, true] {
            let parser = RdfParser::from_format(RdfFormat::BinaryRdf);
            let (outcome, peak) = measure::measure(|| {
                let quads: Result<Vec<_>, _> = match reader {
                    false => parser.for_slice(&bytes).collect(),
                    true => parser.for_reader(bytes.as_slice()).collect(),
                };
                quads.map(|quads| quads.len())
            });
            assert_eq!(outcome.is_ok(), ok, "{name} (reader {reader}): {outcome:?}");
            assert!(
                peak < 1 << 20,
                "{name} (reader {reader}): {peak} bytes held"
            );
        }
    }
}

/// An IRI value, `http://example.com/{local}`.
fn iri(local: &str, out: &mut Vec<u8>) {
    let text = format!("http://example.com/{local}");
    out.push(1);
    varint(text.len() as u32, out);
    out.extend_from_slice(text.as_bytes());
}

/// A reference to the value declared as `id`.
fn reference(id: u32, out: &mut Vec<u8>) {
    out.push(6);
    varint(id, out);
}

/// `count` declarations, each a triple term whose object is the value declared before it
/// (the first's an IRI), then a statement whose object is the last of them.
fn declared_chain(count: u32) -> Vec<u8> {
    let mut records = Vec::new();
    for id in 0..count {
        records.push(3);
        varint(id, &mut records);
        records.push(7);
        iri("s", &mut records);
        iri("p", &mut records);
        match id {
            0 => iri("o", &mut records),
            _ => reference(id - 1, &mut records),
        }
    }
    records.push(1);
    iri("r", &mut records);
    iri("p", &mut records);
    reference(count - 1, &mut records);
    records.extend_from_slice(&[0, 127]);
    document(&records)
}

/// A statement whose object is a triple term `levels` deep, written inline.
fn inline(levels: usize) -> Vec<u8> {
    let mut records = vec![1];
    iri("r", &mut records);
    iri("p", &mut records);
    for _ in 0..levels {
        records.push(7);
        iri("s", &mut records);
        iri("p", &mut records);
    }
    iri("o", &mut records);
    records.extend_from_slice(&[0, 127]);
    document(&records)
}

/// The statements `bytes` reads as, through a slice or a reader.
fn read(bytes: &[u8], reader: bool) -> Result<Vec<Quad>, RdfParseError> {
    let parser = RdfParser::from_format(RdfFormat::BinaryRdf);
    match reader {
        false => parser.for_slice(bytes).collect(),
        true => parser.for_reader(bytes).collect(),
    }
}

/// The depth refusal `outcome` failed with, if it is one.
fn refusal<T: std::fmt::Debug>(outcome: Result<T, RdfParseError>) -> Option<TermTooDeep> {
    match outcome {
        Err(RdfParseError::Syntax(error)) => error.term_too_deep(),
        other => panic!("not refused as a syntax error: {other:?}"),
    }
}

/// The depth of the one statement's object `bytes` reads as.
fn depth(bytes: &[u8], reader: bool) -> usize {
    let quads = read(bytes, reader).expect("read");
    assert_eq!(quads.len(), 1, "reader {reader}");
    triple_depth(quads[0].object.as_ref())
}

/// The refusal of a triple term nested one level past the ceiling.
const PAST: TermTooDeep = TermTooDeep {
    depth: MAX_TRIPLE_TERM_DEPTH + 1,
    limit: MAX_TRIPLE_TERM_DEPTH,
};

/// `check` run on a thread with a small stack, as a server's may be.
fn on_a_small_stack(check: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(check)
        .expect("a thread")
        .join()
        .expect("checked");
}

/// A triple term nests through declarations to the ceiling and no deeper: a chain of them is
/// refused at the first past it, however long, holding no more than the declarations read.
#[test]
fn declarations_nest_triple_terms_no_deeper_than_the_ceiling() {
    if !measure::alone() {
        return;
    }
    on_a_small_stack(|| {
        for reader in [false, true] {
            let ceiling = MAX_TRIPLE_TERM_DEPTH as u32;
            assert_eq!(
                depth(&declared_chain(ceiling), reader),
                MAX_TRIPLE_TERM_DEPTH
            );
            for count in [ceiling + 1, 5_000] {
                let bytes = declared_chain(count);
                let (outcome, peak) = measure::measure(|| read(&bytes, reader));
                assert_eq!(refusal(outcome), Some(PAST), "{count}, reader {reader}");
                assert!(
                    peak < 1 << 20,
                    "{count}, reader {reader}: {peak} bytes held"
                );
            }
        }
    });
}

/// Values declared once and referred to by many declarations are held once: what the reader
/// holds stays in proportion to the document.
#[test]
fn declarations_referring_to_one_value_hold_it_once() {
    if !measure::alone() {
        return;
    }
    // A long plain literal, then many triple terms with it as their object.
    let mut records = vec![3, 0, 3];
    varint(256 << 10, &mut records);
    records.extend(std::iter::repeat_n(b'x', 256 << 10));
    for id in 1..=256 {
        records.push(3);
        varint(id, &mut records);
        records.push(7);
        iri("s", &mut records);
        iri("p", &mut records);
        reference(0, &mut records);
    }
    records.push(127);
    let bytes = document(&records);
    for reader in [false, true] {
        let (outcome, peak) = measure::measure(|| read(&bytes, reader).map(|quads| quads.len()));
        assert_eq!(outcome.expect("read"), 0, "reader {reader}");
        // A long value is read into a buffer that grows, so it may be held a few times while
        // it is read; a copy for each reference would be as many as the references.
        assert!(
            peak < 4 * bytes.len(),
            "reader {reader}: {peak} bytes held for a document of {}",
            bytes.len()
        );
    }
}

/// A triple term written inline reads back to the ceiling, and one level past it is refused.
#[test]
fn inline_triple_terms_read_to_the_ceiling_and_no_deeper() {
    on_a_small_stack(|| {
        for reader in [false, true] {
            assert_eq!(
                depth(&inline(MAX_TRIPLE_TERM_DEPTH), reader),
                MAX_TRIPLE_TERM_DEPTH
            );
            assert_eq!(
                refusal(read(&inline(MAX_TRIPLE_TERM_DEPTH + 1), reader)),
                Some(PAST),
                "reader {reader}"
            );
        }
    });
}

/// RDF/XML's `rdf:parseType="Triple"` describes exactly one statement: an element describing
/// many is refused, and the reader holds no more than the document while it reads it.
#[test]
fn a_triple_element_describing_many_statements_is_refused() {
    if !measure::alone() {
        return;
    }
    let subject = format!("http://example.com/{}", "s".repeat(1 << 10));
    let document = format!(
        "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
         xmlns:e=\"http://example.com/\"><rdf:Description rdf:about=\"http://example.com/r\">\
         <e:p rdf:version=\"1.2\" rdf:parseType=\"Triple\">\
         <rdf:Description rdf:about=\"{subject}\">{}</rdf:Description>\
         </e:p></rdf:Description></rdf:RDF>",
        "<e:q rdf:resource=\"http://example.com/o\"/>".repeat(10_000)
    );
    let parser = RdfParser::from_format(RdfFormat::RdfXml);
    let (outcome, peak) = measure::measure(|| {
        let quads: Result<Vec<_>, _> = parser.for_slice(document.as_bytes()).collect();
        quads.map(|quads| quads.len())
    });
    assert!(
        matches!(outcome, Err(RdfParseError::Syntax(_))),
        "{outcome:?}"
    );
    assert!(
        peak < document.len(),
        "{peak} bytes held for a document of {}",
        document.len()
    );
}
