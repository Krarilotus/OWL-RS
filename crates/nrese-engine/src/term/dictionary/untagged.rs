//! The literals RDF doesn't have that an earlier version stored: `"x"^^rdf:langString` and
//! `"x"^^rdf:dirLangString`, whose datatypes need a language tag
//! ([`nrese_rdf::Datatype::new`] makes no new one).

use nrese_rdf::vocab::rdf;
use rayon::prelude::*;

use super::{Dictionary, SEP, TAG_TRIPLE, TAG_TRIPLE_IDS, TAG_TYPED, stored_triple_ids};
use crate::term::pieces::Inner;
use crate::term::{TermId, TermKind, strings, text_triple};

impl Dictionary {
    /// The entries below `limit` that are such a literal or a triple term that holds one, at
    /// any depth, sorted. Whether a statement uses an entry is the caller's to check: the terms
    /// of deleted statements and of aborted transactions stay.
    ///
    /// One parallel pass over the keys, which decodes a compressed key only where its tag says
    /// it may be one; where it finds any, a second pass, over the triple terms after the first.
    pub(crate) fn untagged_language_strings(&self, limit: u64) -> Vec<TermId> {
        let view = self.view();
        let inner = view.pieces();
        let len = limit.min(inner.len());
        let slices: Vec<(usize, usize)> = strings::slices(len as usize).collect();
        let mut found: Vec<TermId> = slices
            .into_par_iter()
            .flat_map_iter(|(first, last)| {
                let mut decoded = Vec::new();
                (first as u64..last as u64)
                    .filter_map(move |index| untagged(inner, index, &mut decoded))
            })
            .collect();
        let Some(first) = found.first() else {
            return found;
        };
        // A triple term's object is an earlier entry, so in id order each one's is decided.
        let mut holding: hashbrown::HashSet<TermId> = found.iter().copied().collect();
        for index in first.payload()..len {
            if tag(inner, index) == Some(TAG_TRIPLE_IDS)
                && stored_triple_ids(inner, index).is_some_and(|ids| holding.contains(&ids[2]))
            {
                let id = TermId::new(TermKind::Triple, index);
                holding.insert(id);
                found.push(id);
            }
        }
        found.sort_unstable();
        found
    }
}

/// Entry `index`'s key as it is stored: a compressed one's tag is its first byte too.
fn stored(inner: &Inner, index: u64) -> &[u8] {
    match &inner.base {
        Some(base) if index < inner.base_len() => base.key(index),
        _ => inner.added_key(index),
    }
}

fn tag(inner: &Inner, index: u64) -> Option<u8> {
    stored(inner, index).first().copied()
}

/// Entry `index`'s id if its own key writes such a literal: a typed literal, or a triple term
/// keyed by its text ([`text_triple`]).
fn untagged(inner: &Inner, index: u64, decoded: &mut Vec<u8>) -> Option<TermId> {
    let mut key = stored(inner, index);
    let tag = *key.first()?;
    if !matches!(tag, TAG_TYPED | TAG_TRIPLE) {
        return None;
    }
    if index < inner.base_len()
        && let Some(codec) = inner.base.as_ref().and_then(|base| base.codec.as_ref())
    {
        decoded.clear();
        codec.decompress(key, decoded);
        key = decoded;
    }
    let (kind, is) = match tag {
        TAG_TYPED => {
            let of = |datatype: &str| {
                key[1..]
                    .strip_prefix(datatype.as_bytes())
                    .is_some_and(|rest| rest.first() == Some(&SEP))
            };
            let is = of(rdf::LANG_STRING.as_str()) || of(rdf::DIR_LANG_STRING.as_str());
            (TermKind::TypedLiteral, is)
        }
        _ => {
            let is = std::str::from_utf8(&key[1..]).is_ok_and(text_triple::holds_untagged);
            (TermKind::Triple, is)
        }
    };
    is.then(|| TermId::new(kind, index))
}

#[cfg(test)]
mod tests {
    use nrese_rdf::{Literal, NamedNode, Term, Triple};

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
