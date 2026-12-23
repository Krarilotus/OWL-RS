//! What the store repairs as it reads a file an earlier version wrote: `"x"^^rdf:langString`
//! without its language tag, no literal, is the plain string `"x"` ([`RdfParser::repairing`]).

use std::sync::Arc;

use nrese_rdf_io::{RdfFormat, RdfParser};
use parking_lot::Mutex;
use serde::Serialize;

/// Statements of the input that were read repaired.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Repaired {
    /// Language strings without a language tag, which are no literals: read as plain strings.
    pub count: u64,
    /// The first of them in the files' order, at most five: the file, the byte the reader had
    /// reached after the statement (JSON-LD: none), then up to 100 characters each of its subject
    /// and its predicate as N-Triples writes them (a long IRI loses its `>`) and of the literal's
    /// text, and the datatype; not its graph nor the triple terms around the literal.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub note: &'static str,
}

/// Collects them while files are read, on any of their lanes.
#[derive(Default)]
pub(crate) struct Repairs(Arc<Mutex<Kept>>);

#[derive(Default)]
struct Kept {
    /// The files, each with its count.
    files: Vec<(String, u64)>,
    /// The first five by file and place.
    first: Vec<((usize, u64), Box<str>)>,
}

impl Repairs {
    /// `parser` of the next file, repairing where it may be an earlier version's: a `backup`,
    /// or one of the formats whose readers took such a literal. The others' never did. `name`
    /// says which file it is.
    pub(crate) fn of(&self, parser: RdfParser, backup: bool, name: &str) -> RdfParser {
        use RdfFormat::{BinaryRdf, JsonLd, RdfXml};
        if !backup && !matches!(parser.format(), RdfXml | JsonLd | BinaryRdf) {
            return parser;
        }
        let kept = Arc::clone(&self.0);
        let file = kept.lock().files.len();
        kept.lock().files.push((name.to_owned(), 0));
        parser.repairing(move |start, end| {
            let Kept { files, first } = &mut *kept.lock();
            let (name, count) = &mut files[file];
            *count += 1;
            let key = (file, end.unwrap_or(*count));
            let at = first.partition_point(|(other, _)| *other <= key);
            if at < 5 {
                let place = end.map_or(String::new(), |end| format!(", byte {end}"));
                first.insert(at, (key, format!("{name}{place}: {start}").into()));
                first.truncate(5);
            }
        })
    }

    /// What was repaired. The log gets each file's count, and nothing of its data.
    pub(crate) fn finish(&self) -> Repaired {
        let Kept { files, first } = std::mem::take(&mut *self.0.lock());
        for (file, count) in files.iter().filter(|(_, count)| *count > 0) {
            tracing::warn!(
                file,
                count,
                "language strings without a language tag were read as plain strings"
            );
        }
        let count = files.iter().map(|(_, count)| count).sum();
        Repaired {
            count,
            examples: first.into_iter().map(|(_, text)| text.into()).collect(),
            note: match count {
                0 => "",
                _ => "The originals are in the file that was sent.",
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec ([`Repaired::examples`]): the first five are the file's first five, whichever of its
    /// lanes is read first and however many statements a line has.
    #[test]
    fn the_first_five_are_the_files_whichever_lane_comes_first() {
        let untagged = |i| {
            let datatype = nrese_rdf::vocab::rdf::LANG_STRING;
            format!("<urn:s> <urn:p> \"{i}\"^^{datatype} .")
        };
        let document = (1..=6).map(untagged).collect::<Vec<_>>().join(" ");
        let repairs = Repairs::default();
        let parser = RdfParser::from_format(RdfFormat::Turtle);
        let lanes = (repairs.of(parser, true, "f"))
            .split_slice_for_parallel_parsing(document.as_bytes(), 2)
            .unwrap();
        assert_eq!(lanes.len(), 2);
        let read: usize = lanes.into_iter().rev().map(Iterator::count).sum();
        let repaired = repairs.finish();
        assert_eq!((read, repaired.count), (6, 6));
        let expected = [1, 2, 3, 4, 5].map(|i| {
            let end = i * (untagged(i).len() + 1) - 1;
            format!("f, byte {end}: {}", untagged(i).trim_end_matches(" ."))
        });
        assert_eq!(repaired.examples, expected);
    }
}
