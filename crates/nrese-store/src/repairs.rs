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
    /// The first of them as the input has them, at most five, each cut to 500 characters, with
    /// the line or the byte its statement ends at where the format's reader knows it.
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
    count: u64,
    files: u64,
    /// The first five by file and place.
    first: Vec<((u64, u64), String)>,
}

impl Repairs {
    /// `parser` of the next file, repairing where it may be an earlier version's: a `backup`,
    /// or one of the formats whose readers took such a literal. The others' never did. `name`
    /// says which file it is, where there may be several.
    pub(crate) fn of(&self, parser: RdfParser, backup: bool, name: &str) -> RdfParser {
        use RdfFormat::{BinaryRdf, JsonLd, RdfXml};
        if !backup && !matches!(parser.format(), RdfXml | JsonLd | BinaryRdf) {
            return parser;
        }
        let (kept, name) = (Arc::clone(&self.0), name.to_owned());
        kept.lock().files += 1;
        let file = kept.lock().files;
        parser.repairing(move |was, place| {
            let mut kept = kept.lock();
            kept.count += 1;
            let key = (file, place.map_or(kept.count, |(_, at)| at));
            let at = kept.first.partition_point(|(other, _)| *other <= key);
            if at < 5 {
                let place = place.map_or(String::new(), |(unit, at)| format!("{unit} {at}: "));
                let mut text = format!("{name}{place}{was}");
                if let Some((end, _)) = text.char_indices().nth(500) {
                    text.replace_range(end.., "…");
                }
                kept.first.insert(at, (key, text));
                kept.first.truncate(5);
            }
        })
    }

    /// What was repaired of the `input`, with a warning if anything was.
    pub(crate) fn finish(&self, input: &str) -> Repaired {
        let kept = std::mem::take(&mut *self.0.lock());
        let mut repaired = Repaired {
            count: kept.count,
            examples: kept.first.into_iter().map(|(_, text)| text).collect(),
            note: "",
        };
        if repaired.count > 0 {
            repaired.note = "The originals are in the file that was sent.";
            tracing::warn!(
                count = repaired.count,
                examples = ?repaired.examples,
                "{input} has language strings without a language tag; they were read as plain strings. {}",
                repaired.note
            );
        }
        repaired
    }
}
