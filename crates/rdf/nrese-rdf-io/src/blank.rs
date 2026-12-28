//! Blank node labels: as written, or fresh for each document; and the names of the nodes that
//! have no label to keep.

use std::collections::hash_map::RandomState;
use std::fmt::Write;
use std::hash::BuildHasher;

/// How a parser names the blank nodes of a document.
#[derive(Debug, Clone, Default)]
pub(crate) enum BlankNodes {
    /// The labels as written.
    #[default]
    AsWritten,
    /// A fresh name per label, the same for the label throughout the document: a 128-bit
    /// keyed hash of the label, under a key random per document. Deterministic for every
    /// part of the document (the chunks of a parallel parse share the key), so it needs
    /// no table of the labels seen.
    Fresh(RandomState),
}

impl BlankNodes {
    pub(crate) fn fresh() -> Self {
        Self::Fresh(RandomState::new())
    }

    /// The name for blank node `label`: the label, or its fresh name written into `out`.
    pub(crate) fn name<'a>(&self, label: &'a str, out: &'a mut String) -> &'a str {
        match self {
            Self::AsWritten => label,
            Self::Fresh(key) => {
                out.clear();
                let high = key.hash_one((0_u8, label));
                let low = key.hash_one((1_u8, label));
                // Starts with a letter: also an RDF/XML nodeID.
                let _ = write!(out, "b{high:016x}{low:016x}");
                out
            }
        }
    }
}

/// Where the names a reader makes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameKey {
    /// A key random for the document.
    Random,
    /// The caller's ([`crate::RdfParser::with_unnamed_key`]).
    Given(u128),
    /// As random, but for what [`crate::RdfParser::with_preload_names`] says.
    Preload,
}

/// Names a document's blank nodes: a label stays, unless it could be mistaken, and a node
/// without one (`[]`, a list's cells, a node object without an `@id`) gets the prefix and a count.
#[derive(Debug)]
pub(crate) struct Unnamed {
    /// What every name made here begins with, and no label that stays: the reader's letter and a
    /// key, never hashed. The key is random for the document (16 digits), so no two documents
    /// share a name, or the caller's (32, [`crate::RdfParser::with_unnamed_key`]).
    prefix: String,
    count: u64,
    /// A label N-Triples can write stays, whatever it begins with ([`NameKey::Preload`]).
    pub(crate) preload: bool,
}

impl Unnamed {
    pub(crate) fn new(letter: char, key: NameKey) -> Self {
        let prefix = match key {
            NameKey::Given(key) => format!("{letter}{key:032x}"),
            NameKey::Random | NameKey::Preload => {
                format!("{letter}{:016x}", RandomState::new().hash_one(0_u8))
            }
        };
        Self {
            prefix,
            count: 0,
            preload: key == NameKey::Preload,
        }
    }

    /// The name of the next node without a label, appended to `out`.
    pub(crate) fn name(&mut self, out: &mut String) {
        self.count += 1;
        let _ = write!(out, "{}x{}", self.prefix, self.count);
    }

    /// Whether `label` stays as written: N-Triples can write it (`writable`), and it doesn't begin
    /// as the names made here do.
    pub(crate) fn stays(&self, label: &str, writable: bool) -> bool {
        writable && (self.preload || !label.starts_with(&self.prefix))
    }

    /// The name of the node the document labels `label`, as `labels` says: the label where it
    /// [`Self::stays`]; any other is the prefix and its bytes in hexadecimal, so no two labels,
    /// and no label and [`Self::name`], meet.
    pub(crate) fn label<'a>(
        &self,
        label: &'a str,
        writable: bool,
        labels: &BlankNodes,
        out: &'a mut String,
    ) -> &'a str {
        if self.stays(label, writable) {
            return labels.name(label, out);
        }
        let mut name = format!("{}n", self.prefix);
        for b in label.bytes() {
            let _ = write!(name, "{b:02x}");
        }
        if let BlankNodes::Fresh(_) = labels {
            labels.name(&name, out);
        } else {
            *out = name;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_names_are_stable_within_a_document_and_differ_between_documents() {
        let (one, other) = (BlankNodes::fresh(), BlankNodes::fresh());
        let (mut a, mut b, mut c) = (String::new(), String::new(), String::new());
        let first = one.name("x", &mut a).to_owned();
        assert_eq!(one.clone().name("x", &mut b), first);
        assert_ne!(other.name("x", &mut c), first);
        assert_ne!(one.name("y", &mut a), first);
        assert_eq!(BlankNodes::AsWritten.name("x", &mut a), "x");
    }

    /// Spec (`RdfParser::with_preload_names`): the preload renames no label N-Triples can write at
    /// any start, not one that begins as this start's names do either; every other reading does.
    #[test]
    fn only_the_preload_keeps_a_label_that_begins_as_its_names_do() {
        for (key, stays) in [
            (NameKey::Preload, true),
            (NameKey::Random, false),
            (NameKey::Given(7), false),
        ] {
            let unnamed = Unnamed::new('g', key);
            let label = format!("{}x1", unnamed.prefix);
            let mut out = String::new();
            let name = unnamed.label(&label, true, &BlankNodes::AsWritten, &mut out);
            assert_eq!(name == label, stays, "{key:?}: {label} is named {name}");
        }
    }
}
