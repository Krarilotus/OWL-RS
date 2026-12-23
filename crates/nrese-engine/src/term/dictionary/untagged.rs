//! The literals RDF doesn't have that an earlier version stored: `"x"^^rdf:langString` and
//! `"x"^^rdf:dirLangString`, whose datatypes need a language tag
//! ([`nrese_rdf::Datatype::new`] makes no new one).

use nrese_rdf::vocab::rdf;
use nrese_rdf::{Term, TermRef};

use super::{Dictionary, SEP, TAG_TRIPLE, TAG_TRIPLE_IDS, TAG_TYPED, stored_triple_ids};
use crate::error::EngineResult;
use crate::term::pieces::Inner;
use crate::term::{TermId, TermKind, text_triple};

impl Dictionary {
    /// Judges an entry by its key: whether it is such a literal, or a triple term whose innermost
    /// object is one, however deep. Over the entries as they are now, with no lock held.
    pub(crate) fn untagged_judge(&self) -> impl FnMut(TermId) -> bool + use<> {
        let (view, mut decoded) = (self.view(), Vec::new());
        move |id| untagged(view.pieces(), id.payload(), &mut decoded)
    }

    /// [`Self::decode`] of an entry [`Self::untagged_judge`] found. A triple term keyed by its
    /// text comes back as that text writes it, where its decode gives the text; no triple term
    /// keyed by ids holds one keyed so, since its components are interned with it. One nested
    /// past the fixed ceiling is refused before it is built.
    pub(crate) fn decode_as_written(&self, id: TermId) -> EngineResult<Option<Term>> {
        if id.kind() == TermKind::Triple {
            let written = {
                let inner = self.inner.read();
                let key = (id.payload() < inner.len()).then(|| inner.key(id.payload()));
                key.as_deref()
                    .and_then(|key| key.strip_prefix(&[TAG_TRIPLE]))
                    .and_then(|text| text_triple::as_written(std::str::from_utf8(text).ok()?))
            };
            if let Some(term) = written {
                return Ok(Some(term?));
            }
            self.triple_depth_within(id, nrese_rdf::MAX_TRIPLE_TERM_DEPTH)?;
        }
        Ok(self.decode(id))
    }

    /// [`Self::intern`] of a term for one the store holds already: within the fixed ceiling,
    /// whatever [`Self::triple_depth_limit`] is.
    pub(crate) fn intern_in_place(&self, term: TermRef<'_>) -> TermId {
        debug_assert!(nrese_rdf::triple_depth(term) <= nrese_rdf::MAX_TRIPLE_TERM_DEPTH);
        self.intern_locked(&mut self.inner.write(), &mut Vec::new(), term)
    }
}

/// Entry `index`'s key as it is stored: a compressed one's tag is its first byte too.
fn stored(inner: &Inner, index: u64) -> &[u8] {
    match &inner.base {
        Some(base) if index < inner.base_len() => base.key(index),
        _ => inner.added_key(index),
    }
}

/// Whether entry `index` is such a literal, or a triple term whose innermost object is one: keyed
/// by its components' ids, or by its text ([`text_triple`]).
fn untagged(inner: &Inner, index: u64, decoded: &mut Vec<u8>) -> bool {
    let mut at = index;
    let mut key = stored(inner, at);
    while key.first() == Some(&TAG_TRIPLE_IDS) {
        // An object is an earlier entry: a damaged key ends the walk.
        let object = stored_triple_ids(inner, at).map(|ids| ids[2]);
        let Some(object) = object.filter(|id| id.kind().is_dictionary() && id.payload() < at)
        else {
            return false;
        };
        at = object.payload();
        key = stored(inner, at);
    }
    let Some(&tag @ (TAG_TYPED | TAG_TRIPLE)) = key.first() else {
        return false;
    };
    if at < inner.base_len()
        && let Some(codec) = inner.base.as_ref().and_then(|base| base.codec.as_ref())
    {
        decoded.clear();
        codec.decompress(key, decoded);
        key = decoded;
    }
    if tag == TAG_TRIPLE {
        let text = std::str::from_utf8(&key[1..]);
        return text.is_ok_and(|text| text_triple::as_written(text).is_some());
    }
    [rdf::LANG_STRING, rdf::DIR_LANG_STRING].iter().any(|of| {
        let rest = key[1..].strip_prefix(of.as_str().as_bytes());
        rest.is_some_and(|rest| rest.first() == Some(&SEP))
    })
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
        let found: Vec<TermId> = (0..dictionary.len())
            .map(|index| TermId::new(TermKind::Triple, index))
            .filter(|&id| dictionary.untagged_judge()(id))
            .collect();
        assert_eq!(found, expected);
    }

    /// Spec (the module's): a triple term 5,000 deep that holds such a literal is found and then
    /// refused, in both forms a store may hold it, on a thread with a small stack; one at the
    /// ceiling comes back as it was written.
    #[test]
    #[allow(clippy::disallowed_methods)] // what an earlier version stored
    fn a_triple_term_past_the_ceiling_is_found_and_refused_on_a_small_stack() {
        let checked = || {
            let ceiling = nrese_rdf::MAX_TRIPLE_TERM_DEPTH;
            let literal = "\"x\"^^<http://www.w3.org/1999/02/22-rdf-syntax-ns#langString>";
            let text = |depth: usize| {
                let (open, close) = ("<<( <urn:s> <urn:p> ".repeat(depth), " )>>".repeat(depth));
                format!("{open}{literal}{close}")
            };
            let dictionary = Dictionary::default();
            let node =
                |name| dictionary.intern(nrese_rdf::NamedNodeRef::new_unchecked(name).into());
            let (subject, predicate) = (node("urn:s"), node("urn:p"));
            let datatype = nrese_rdf::Datatype::stored(rdf::LANG_STRING.into_owned());
            let mut object =
                dictionary.intern(Term::from(Literal::new_typed_literal("x", datatype)).as_ref());
            let mut by_ids = Vec::new();
            for _ in 0..5_000 {
                let mut key = Vec::new();
                super::super::triple_key([subject, predicate, object], &mut key);
                let index = dictionary.len();
                dictionary.restore_key(index, &key).unwrap();
                object = TermId::new(TermKind::Triple, index);
                by_ids.push(object);
            }
            let by_text = [ceiling, ceiling + 1, 5_000].map(|depth| {
                let index = dictionary.len();
                let key = [&[TAG_TRIPLE][..], text(depth).as_bytes()].concat();
                dictionary.restore_key(index, &key).unwrap();
                TermId::new(TermKind::Triple, index)
            });
            let mut judge = dictionary.untagged_judge();
            for (id, depth) in [
                (by_ids[ceiling - 1], ceiling),
                (by_ids[ceiling], ceiling + 1),
                (by_ids[4_999], 5_000),
                (by_text[0], ceiling),
                (by_text[1], ceiling + 1),
                (by_text[2], 5_000),
            ] {
                assert!(judge(id), "{depth} deep is found");
                match dictionary.decode_as_written(id) {
                    Ok(term) => {
                        assert!(depth <= ceiling, "{depth} deep is refused");
                        assert_eq!(term.expect("a term").to_string(), text(depth));
                    }
                    Err(refused) => assert!(depth > ceiling, "{depth}: {refused}"),
                }
            }
        };
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(checked)
            .unwrap()
            .join()
            .unwrap();
    }
}
