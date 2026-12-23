//! `Snapshot::untagged_language_strings`: the objects of a store's statements that are
//! `"x"^^rdf:langString` or `"x"^^rdf:dirLangString`, literals RDF doesn't have (RDF 1.2
//! Concepts §3.3: those datatypes need a language tag), or a triple term that holds one.

use nrese_engine::{
    DurabilityConfig, Engine, EngineConfig, VocabularyEncoding, set_vocabulary_encoding,
};
use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term, Triple};

fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("urn:{name}"))
}

/// `value` of `datatype`, unchecked: as an earlier version stored it.
#[allow(clippy::disallowed_methods)]
fn typed(value: &str, datatype: &str) -> Term {
    let datatype = Datatype::stored(NamedNode::new_unchecked(datatype));
    Literal::new_typed_literal(value, datatype).into()
}

fn holding(object: Term) -> Term {
    Triple::new(iri("a"), iri("b"), object).into()
}

fn quad(object: Term, graph: GraphName) -> Quad {
    Quad::new(iri("s"), iri("p"), object, graph)
}

/// Asserts `quad` by its terms' ids, unchecked: how a store comes to hold what no way of writing
/// takes any more.
fn assert_by_id(tx: &mut nrese_engine::Transaction<'_>, quad: &Quad) -> bool {
    let encoded = nrese_engine::EncodedQuad {
        subject: tx.intern(quad.subject.as_ref().into()),
        predicate: tx.intern(quad.predicate.as_ref().into()),
        object: tx.intern(quad.object.as_ref()),
        graph: match &quad.graph_name {
            GraphName::NamedNode(graph) => tx.intern(graph.as_ref().into()),
            _ => nrese_engine::TermId::DEFAULT_GRAPH,
        },
    };
    tx.insert_encoded(encoded)
}

fn found(engine: &Engine) -> Vec<String> {
    let snapshot = engine.snapshot();
    let mut terms: Vec<String> = snapshot
        .untagged_language_strings()
        .map(|id| snapshot.decode_as_written(id).expect("no deeper than any"))
        .map(|term| term.expect("a term").to_string())
        .collect();
    terms.sort_unstable();
    terms
}

/// Spec: found are the literal, the directional one in a named graph and the triple term with
/// one two levels down; not the triple term inside that one (no statement's object), nor the
/// object of a deleted statement or of an aborted transaction, a tagged string, a string with
/// the datatype in its text or a datatype whose name goes on. The same from the entries in
/// memory, from a checkpoint and from a compressed one; and in a store that has no other typed
/// object, none.
#[test]
fn the_stored_literals_without_their_tag_are_found_where_a_statement_has_them() {
    let (tagged, directed) = (rdf::LANG_STRING.as_str(), rdf::DIR_LANG_STRING.as_str());
    let config = || EngineConfig {
        background_maintenance: false,
        durability: DurabilityConfig::default(),
        ..EngineConfig::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    let default = || GraphName::DefaultGraph;
    let commit = |engine: &Engine, objects: Vec<(Term, GraphName)>| {
        let mut tx = engine.transaction();
        for (object, graph) in objects {
            assert!(assert_by_id(&mut tx, &quad(object, graph)));
        }
        tx.commit().unwrap();
    };
    let english = Literal::new_language_tagged_literal_unchecked("x", "en");
    commit(&engine, vec![(english.into(), default())]);
    assert_eq!(found(&engine), Vec::<String>::new());

    let nested = holding(holding(typed("in", tagged)));
    let in_text = Literal::new_simple_literal(format!("T{tagged}\0x"));
    commit(
        &engine,
        vec![
            (typed("x", tagged), default()),
            (typed("x", directed), iri("g").into()),
            (nested.clone(), default()),
            (typed("deleted", tagged), default()),
            (typed("x", &format!("{tagged}s")), default()),
            (in_text.into(), default()),
            (holding(iri("o").into()), default()),
        ],
    );
    let mut tx = engine.transaction();
    assert!(tx.remove(quad(typed("deleted", tagged), default()).as_ref()));
    tx.commit().unwrap();
    let mut aborted = engine.transaction();
    assert_by_id(&mut aborted, &quad(typed("aborted", tagged), default()));
    drop(aborted);

    let mut expected = vec![
        format!("\"x\"^^<{tagged}>"),
        format!("\"x\"^^<{directed}>"),
        format!("<<( <urn:a> <urn:b> <<( <urn:a> <urn:b> \"in\"^^<{tagged}> )>> )>>"),
    ];
    expected.sort_unstable();
    assert_eq!(found(&engine), expected, "in memory");
    engine.checkpoint().unwrap();
    drop(engine);
    let engine = Engine::open(dir.path(), config()).unwrap();
    assert_eq!(found(&engine), expected, "from a checkpoint");

    set_vocabulary_encoding(VocabularyEncoding::Fsst);
    commit(&engine, vec![(typed("later", directed), default())]);
    engine.checkpoint().unwrap();
    drop(engine);
    expected.push(format!("\"later\"^^<{directed}>"));
    expected.sort_unstable();
    let engine = Engine::open(dir.path(), config()).unwrap();
    assert_eq!(found(&engine), expected, "from a compressed checkpoint");
}
