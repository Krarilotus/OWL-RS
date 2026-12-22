//! Differential tests of `with_views_and_components` against `components`:
//! shared and private views, ids below and at/past the bound, private own ids colliding with
//! numbers the shared dictionary assigned later, an FSST-compressed base, a text-keyed triple
//! term, and non-triple ids, all with zero acquisitions of [`Dictionary::components`].

use std::sync::Arc;

use nrese_exec::Budget;
use nrese_rdf::vocab::xsd;
use nrese_rdf::{BlankNode, GraphName, Literal, NamedNode, Quad, Term, TermRef, Triple};

use super::dictionary::{Dictionary, encode_key, triple_key};
use super::overlay::Overlay;
use super::resolve::Vocabulary;
use super::{TermId, TermKind};
use crate::durability::checkpoint::mapped_base;
use crate::witness::{self, Site};
use crate::{Engine, EngineConfig};

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.org/mc/{local}"))
}

fn triple(s: &str, p: &str, o: &str) -> Triple {
    Triple::new(iri(s), iri(p), Term::from(iri(o)))
}

/// Checks `Vocabulary::with_views_and_components` against `Vocabulary::components` for every
/// probe id, asserting exact equality and zero acquisitions of `Dictionary::components`.
fn assert_vocab_agrees(vocab: &Vocabulary, bound: u64, probes: &[(&str, TermId)], label: &str) {
    let expected: Vec<Option<[TermId; 3]>> = probes
        .iter()
        .map(|&(_, id)| vocab.components(id, bound))
        .collect();
    let before = witness::get(Site::DictionaryComponents);
    let actual: Vec<Option<[TermId; 3]>> = vocab.with_views_and_components(bound, |_, comps| {
        probes.iter().map(|&(_, id)| comps(id)).collect()
    });
    let acquisitions = witness::get(Site::DictionaryComponents) - before;
    assert_eq!(
        acquisitions, 0,
        "{label}: with_views_and_components must not acquire Dictionary::components"
    );
    for ((probe_name, id), (got, want)) in probes.iter().zip(actual.iter().zip(expected.iter())) {
        assert_eq!(got, want, "{label} / {probe_name} ({id:?})");
    }
}

/// Direct differential test across shared and private vocabularies, compressed and heap
/// storage, text-keyed triple terms, colliding ids, bounds, and non-triple ids.
#[test]
fn with_views_and_components_matches_components_across_all_cases() {
    let dir = tempfile::tempdir().unwrap();
    let dictionary = Arc::new(Dictionary::default());

    // Restore a text-keyed triple term (the first RDF 1.2 version's `TAG_TRIPLE`) alongside
    // regular IRIs and an id-keyed triple term before compressing into an FSST base.
    let legacy_triple = triple("legacy_s", "rel", "legacy_o");
    let mut legacy_key = Vec::new();
    encode_key(TermRef::Triple(&legacy_triple), &mut legacy_key);
    let mut s_key = Vec::new();
    encode_key(TermRef::NamedNode(iri("s0").as_ref()), &mut s_key);
    let mut p_key = Vec::new();
    encode_key(TermRef::NamedNode(iri("rel").as_ref()), &mut p_key);
    let mut o_key = Vec::new();
    encode_key(TermRef::NamedNode(iri("o0").as_ref()), &mut o_key);
    let mut id_triple_key = Vec::new();
    triple_key(
        [
            TermId::new(TermKind::Iri, 1),
            TermId::new(TermKind::Iri, 2),
            TermId::new(TermKind::Iri, 3),
        ],
        &mut id_triple_key,
    );
    dictionary
        .restore_keys(&[&legacy_key, &s_key, &p_key, &o_key, &id_triple_key])
        .unwrap();

    let text_triple_id = TermId::new(TermKind::Triple, 0);
    let base_triple_id = TermId::new(TermKind::Triple, 4);
    assert_eq!(
        dictionary.decode(text_triple_id),
        Some(Term::Triple(Box::new(legacy_triple)))
    );
    assert_eq!(dictionary.components(text_triple_id), None);
    assert_eq!(
        dictionary.components(base_triple_id),
        Some([
            TermId::new(TermKind::Iri, 1),
            TermId::new(TermKind::Iri, 2),
            TermId::new(TermKind::Iri, 3),
        ])
    );

    // Intern enough entries so FSST trains well, plus shared components for colliding ids.
    for name in ["s_a", "s_b", "s_c", "o_a", "o_b", "o_c"] {
        dictionary.intern(TermRef::NamedNode(iri(name).as_ref()));
    }
    let string_id = dictionary.intern(Literal::new_simple_literal("plain").as_ref().into());
    let bnode_id = dictionary.intern(BlankNode::new_unchecked("bn1").as_ref().into());
    let int_id = dictionary.intern(
        Literal::new_typed_literal("7", xsd::INTEGER)
            .as_ref()
            .into(),
    );
    for i in 0..400u64 {
        let t = triple(&format!("seed_s_{i}"), "rel", &format!("seed_o_{i}"));
        dictionary.intern(TermRef::Triple(&t));
    }

    // Rebase onto an FSST-compressed mapped base.
    let base_len = dictionary.len();
    let base = mapped_base(&dictionary, base_len, dir.path());
    assert!(base.codec.is_some(), "mapped base must be FSST-compressed");
    assert!(dictionary.rebase(base).unwrap());

    // Add a post-rebase heap triple term so both compressed base and heap entries are probed.
    let heap_triple = triple("heap_s", "rel", "heap_o");
    let heap_triple_id = dictionary.intern(TermRef::Triple(&heap_triple));
    let bound_before = dictionary.len();

    // Open a private overlay at `bound_before` and intern an own triple whose components are
    // already shared (so it lands at `start == bound_before`), plus an own nested triple.
    let budget = Arc::new(Budget::unlimited());
    let overlay = Overlay::over(Arc::clone(&dictionary), bound_before, budget);
    let own_triple = triple("s_a", "rel", "o_a");
    let own_triple_id = overlay.intern(TermRef::Triple(&own_triple)).unwrap();
    let own_nested = Triple::new(
        iri("own_nested_s"),
        iri("rel"),
        Term::Triple(Box::new(own_triple)),
    );
    let own_nested_id = overlay.intern(TermRef::Triple(&own_nested)).unwrap();
    let private_vocab = Vocabulary::Private(overlay.freeze().unwrap());

    // Now intern a DIFFERENT triple in the shared dictionary with already-shared components:
    // it lands at `bound_before`, colliding with `own_triple_id`!
    let colliding_triple = triple("s_b", "rel", "o_b");
    let colliding_shared_id = dictionary.intern(TermRef::Triple(&colliding_triple));
    assert_eq!(
        own_triple_id, colliding_shared_id,
        "private own id must collide with the later shared id"
    );

    // Advance the shared dictionary past the private view's frozen end and intern another
    // triple term there so `past_private_id` is valid in shared_after but past private's end.
    for i in 0..4u64 {
        dictionary.intern(TermRef::NamedNode(iri(&format!("pad_{i}")).as_ref()));
    }
    let past_private_triple = triple("s_c", "rel", "o_c");
    let past_private_id = dictionary.intern(TermRef::Triple(&past_private_triple));
    assert!(past_private_id.payload() > own_nested_id.payload());
    let bound_after = dictionary.len();

    let far_past = TermId::new(TermKind::Triple, bound_after + 50);
    let forged_triple_over_iri = TermId::new(TermKind::Triple, 1);
    let probes = [
        ("text-keyed triple in compressed base", text_triple_id),
        ("id-keyed triple in compressed base", base_triple_id),
        ("heap triple below bound", heap_triple_id),
        ("at bound / colliding own id", own_triple_id),
        ("private nested own triple", own_nested_id),
        ("past private frozen end", past_private_id),
        ("far past dictionary len", far_past),
        ("forged triple over iri payload", forged_triple_over_iri),
        ("iri", TermId::new(TermKind::Iri, 1)),
        ("string literal", string_id),
        ("blank node", bnode_id),
        ("inline integer", int_id),
        ("default graph", TermId::DEFAULT_GRAPH),
    ];

    let shared_vocab = Vocabulary::Shared(Arc::clone(&dictionary));
    assert_vocab_agrees(&shared_vocab, bound_before, &probes, "shared_before");
    assert_vocab_agrees(&shared_vocab, bound_after, &probes, "shared_after");
    assert_vocab_agrees(&private_vocab, 0, &probes, "private");

    // Another kind at the payload of a real triple term has no parts: the payload alone
    // names an entry that holds a triple, so only the kind tells them apart (shared and own).
    let other_kinds = [
        (
            "iri at an id-keyed triple's payload",
            TermId::new(TermKind::Iri, base_triple_id.payload()),
        ),
        (
            "inline integer at an id-keyed triple's payload",
            TermId::new(TermKind::Integer, base_triple_id.payload()),
        ),
        (
            "iri at a private own triple's payload",
            TermId::new(TermKind::Iri, own_nested_id.payload()),
        ),
    ];
    for (vocab, bound, label) in [
        (&shared_vocab, bound_before, "shared_before"),
        (&private_vocab, 0, "private"),
    ] {
        assert_vocab_agrees(vocab, bound, &other_kinds, label);
        let parts: Vec<Option<[TermId; 3]>> = vocab.with_views_and_components(bound, |_, comps| {
            other_kinds.iter().map(|&(_, id)| comps(id)).collect()
        });
        for ((name, id), got) in other_kinds.iter().zip(&parts) {
            assert_eq!(*got, None, "{label} / {name} ({id:?}) has no parts");
        }
    }

    // Verify `Snapshot::with_views_and_components` directly against `Snapshot::components`
    // on both shared snapshots and a private transaction's pending snapshot.
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let shared_t = Term::Triple(Box::new(triple("s0", "rel", "o0")));
    let colliding_t = Term::Triple(Box::new(triple("s_b", "rel", "o_b")));
    let own_t = Term::Triple(Box::new(triple("s_a", "rel", "o_a")));
    {
        let mut tx = engine.transaction();
        for name in ["s0", "o0", "s_a", "o_a", "s_b", "o_b", "rel"] {
            let q = Quad::new(
                iri(name),
                iri("m"),
                Term::from(iri(name)),
                GraphName::DefaultGraph,
            );
            tx.insert(q.as_ref());
        }
        let q = Quad::new(
            iri("s0"),
            iri("rel"),
            shared_t.clone(),
            GraphName::DefaultGraph,
        );
        tx.insert(q.as_ref());
        tx.commit().unwrap();
    }
    let snap_before = engine.snapshot();
    let snap_shared_id = snap_before.lookup(shared_t.as_ref()).unwrap();
    let ptx = engine.speculative(Arc::new(Budget::unlimited()));
    let snap_own_id = ptx.try_intern(own_t.as_ref()).unwrap();
    let snap_private = ptx.pending_snapshot().unwrap();
    {
        let mut tx = engine.transaction();
        let q = Quad::new(
            iri("s_b"),
            iri("rel"),
            colliding_t.clone(),
            GraphName::DefaultGraph,
        );
        tx.insert(q.as_ref());
        tx.commit().unwrap();
    }
    let snap_after = engine.snapshot();
    let snap_colliding_id = snap_after.lookup(colliding_t.as_ref()).unwrap();
    assert_eq!(snap_own_id, snap_colliding_id);

    let snap_probes = [
        snap_shared_id,
        snap_own_id,
        TermId::new(TermKind::Triple, snap_own_id.payload() + 1),
        snap_before.lookup(iri("s0").as_ref().into()).unwrap(),
        TermId::DEFAULT_GRAPH,
    ];
    for (name, snap) in [
        ("snap_before", &snap_before),
        ("snap_after", &snap_after),
        ("snap_private", &snap_private),
    ] {
        let expected: Vec<_> = snap_probes.iter().map(|&id| snap.components(id)).collect();
        let before = witness::get(Site::DictionaryComponents);
        let actual: Vec<_> = snap.with_views_and_components(|_, comps| {
            snap_probes.iter().map(|&id| comps(id)).collect()
        });
        assert_eq!(
            witness::get(Site::DictionaryComponents) - before,
            0,
            "{name}: Snapshot::with_views_and_components must not acquire Dictionary::components"
        );
        assert_eq!(actual, expected, "{name}");
    }
}
