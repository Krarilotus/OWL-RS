//! The literals RDF doesn't have that an earlier version stored: `"x"^^rdf:langString` and
//! `"x"^^rdf:dirLangString`, whose datatypes need a language tag
//! ([`nrese_rdf::Datatype::new`] makes no new one).

use nrese_rdf::Term;
use nrese_rdf::vocab::rdf;
use rayon::prelude::*;

use super::{Dictionary, SEP, TAG_TRIPLE, TAG_TRIPLE_IDS, TAG_TYPED, stored_triple_ids};
use crate::term::pieces::Inner;
use crate::term::{TermId, TermKind, strings, text_triple};

impl Dictionary {
    /// The entries below `limit` that are such a literal or a triple term that holds one, at
    /// any depth, sorted. Whether a statement uses an entry is the caller's to check: the terms
    /// of deleted statements and of aborted transactions stay. One parallel pass over the keys,
    /// which decodes a compressed key only where its tag says it may be one.
    pub(crate) fn untagged_language_strings(&self, limit: u64) -> Vec<TermId> {
        let view = self.view();
        let inner = view.pieces();
        let slices: Vec<(usize, usize)> =
            strings::slices(limit.min(inner.len()) as usize).collect();
        let mut found: Vec<TermId> = slices
            .into_par_iter()
            .flat_map_iter(|(first, last)| {
                let mut decoded = Vec::new();
                (first as u64..last as u64)
                    .filter_map(move |index| untagged(inner, index, &mut decoded))
            })
            .collect();
        found.sort_unstable();
        found
    }

    /// [`Self::decode`], but a triple term keyed by its text as that text writes it, where it
    /// holds such a literal: its decode gives the text. No triple term keyed by ids holds one
    /// keyed by its text, since its components are interned with it.
    pub(crate) fn decode_as_written(&self, id: TermId) -> Option<Term> {
        let written = (id.kind() == TermKind::Triple).then(|| {
            let inner = self.inner.read();
            let key = (id.payload() < inner.len()).then(|| inner.key(id.payload()))?;
            let text = key.strip_prefix(&[TAG_TRIPLE])?;
            text_triple::as_written(std::str::from_utf8(text).ok()?)
        });
        written.flatten().or_else(|| self.decode(id))
    }
}

/// Entry `index`'s key as it is stored: a compressed one's tag is its first byte too.
fn stored(inner: &Inner, index: u64) -> &[u8] {
    match &inner.base {
        Some(base) if index < inner.base_len() => base.key(index),
        _ => inner.added_key(index),
    }
}

/// Entry `index`'s id if it is such a literal, or a triple term whose innermost object is one:
/// keyed by its components' ids, or by its text ([`text_triple`]).
fn untagged(inner: &Inner, index: u64, decoded: &mut Vec<u8>) -> Option<TermId> {
    let mut at = index;
    let mut key = stored(inner, at);
    while key.first() == Some(&TAG_TRIPLE_IDS) {
        let object = stored_triple_ids(inner, at)?[2];
        // An object is an earlier entry: a damaged key ends the walk.
        if !object.kind().is_dictionary() || object.payload() >= at {
            return None;
        }
        at = object.payload();
        key = stored(inner, at);
    }
    let tag = *key.first()?;
    if !matches!(tag, TAG_TYPED | TAG_TRIPLE) {
        return None;
    }
    if at < inner.base_len()
        && let Some(codec) = inner.base.as_ref().and_then(|base| base.codec.as_ref())
    {
        decoded.clear();
        codec.decompress(key, decoded);
        key = decoded;
    }
    let is = if tag == TAG_TYPED {
        [rdf::LANG_STRING, rdf::DIR_LANG_STRING].iter().any(|of| {
            let rest = key[1..].strip_prefix(of.as_str().as_bytes());
            rest.is_some_and(|rest| rest.first() == Some(&SEP))
        })
    } else {
        std::str::from_utf8(&key[1..]).is_ok_and(|text| text_triple::as_written(text).is_some())
    };
    let kind = match at == index && tag == TAG_TYPED {
        true => TermKind::TypedLiteral,
        false => TermKind::Triple,
    };
    is.then(|| TermId::new(kind, index))
}

#[cfg(test)]
mod tests {
    use nrese_rdf::{Literal, NamedNode, Triple};

    use super::*;

    /// The dictionary key the first RDF 1.2 version gave a triple term: its text.
    fn text_key(term: &Term) -> Vec<u8> {
        let mut key = vec![TAG_TRIPLE];
        key.extend_from_slice(term.to_string().as_bytes());
        key
    }

    /// Spec (the module's): of triple terms keyed by their text, the scan finds the ones whose
    /// innermost object is a literal of a language datatype without its tag, at any depth, and
    /// not the ones where that is only a string's text, a longer datatype or a tagged string.
    #[test]
    #[allow(clippy::disallowed_methods)] // what an earlier version stored
    fn a_triple_term_keyed_by_its_text_is_found_by_its_innermost_object() {
        let node = |name: &str| NamedNode::new_unchecked(format!("urn:{name}"));
        let typed = |value: &str, datatype: &str| -> Term {
            let datatype = nrese_rdf::Datatype::stored(NamedNode::new_unchecked(datatype));
            Literal::new_typed_literal(value, datatype).into()
        };
        let (tagged, directed) = (rdf::LANG_STRING.as_str(), rdf::DIR_LANG_STRING.as_str());
        let as_text = Literal::new_simple_literal(format!("a\"^^<{tagged}>"));
        let objects = [
            (typed("x", tagged), true),
            (typed("ends in \\", directed), true),
            (typed("x", &format!("{tagged}s")), false),
            (as_text.into(), false),
            (
                Literal::new_language_tagged_literal_unchecked("x", "en").into(),
                false,
            ),
            (NamedNode::new_unchecked(tagged).into(), false),
        ];
        let dictionary = Dictionary::default();
        let mut expected = Vec::new();
        for (object, is) in objects {
            let flat: Term = Triple::new(node("s"), node("p"), object).into();
            let deep: Term = Triple::new(node("s"), node("p"), flat.clone()).into();
            for term in [flat, deep] {
                let index = dictionary.len();
                dictionary.restore_key(index, &text_key(&term)).unwrap();
                if is {
                    expected.push(TermId::new(TermKind::Triple, index));
                }
            }
        }
        let found = dictionary.untagged_language_strings(dictionary.len());
        assert_eq!(found, expected);
    }
}
