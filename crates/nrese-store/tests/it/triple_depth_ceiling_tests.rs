//! The ceiling of triple-term nesting ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`]): a term that deep
//! goes through every walker that takes a term level by level on a thread of 2 MiB of stack,
//! the default of a thread and of the server's request threads. A walker that overflows
//! there aborts the process, so the test fails; the ceiling is then lower than claimed.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::rdfc::Rdfc10;
use nrese_rdf::{
    BlankNode, Dataset, GraphName, MAX_TRIPLE_TERM_DEPTH, NamedNode, NamedOrBlankNode, Quad, Term,
    Triple,
};
use nrese_rdf_io::{RdfFormat, RdfSerializer};
use nrese_sparql_results::{QueryResultsFormat, write_term};

const STACK: usize = 2 << 20;

/// A term `depth` levels deep, built without recursion: each level wraps the one below as its
/// object; the innermost subject is a blank node, so canonical forms reach every level.
fn deep(depth: usize) -> Term {
    let p = NamedNode::new_unchecked("http://example.com/p");
    let mut term: Term = NamedNode::new_unchecked("http://example.com/o").into();
    for level in 0..depth {
        let subject: NamedOrBlankNode = if level == 0 {
            BlankNode::new_unchecked("b").into()
        } else {
            NamedNode::new_unchecked("http://example.com/s").into()
        };
        term = Triple::new(subject, p.clone(), term).into();
    }
    term
}

fn quad(object: Term) -> Quad {
    Quad::new(
        NamedNode::new_unchecked("http://example.com/r"),
        NamedNode::new_unchecked("http://example.com/q"),
        object,
        GraphName::DefaultGraph,
    )
}

/// Runs `walk` on a thread of [`STACK`] bytes.
fn on_a_small_stack(walk: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(walk)
        .expect("a thread")
        .join()
        .expect("the walk ends");
}

#[test]
fn a_term_at_the_ceiling_is_cloned_compared_hashed_printed_and_dropped() {
    on_a_small_stack(|| {
        let term = deep(MAX_TRIPLE_TERM_DEPTH);
        let copy = term.clone();
        assert!(term == copy);
        assert_eq!(term.cmp(&copy), std::cmp::Ordering::Equal);
        let hash = |t: &Term| {
            let mut hasher = DefaultHasher::new();
            t.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(hash(&term), hash(&copy));
        let shallower = deep(MAX_TRIPLE_TERM_DEPTH - 1);
        assert!(term != shallower);
        assert!(format!("{term:?}").len() > MAX_TRIPLE_TERM_DEPTH);
        assert_eq!(
            term.to_string().matches("<<(").count(),
            MAX_TRIPLE_TERM_DEPTH
        );
        drop((term, copy, shallower));
    });
}

#[test]
fn a_term_at_the_ceiling_is_stored_found_and_decoded() {
    on_a_small_stack(|| {
        let term = deep(MAX_TRIPLE_TERM_DEPTH);
        let engine = Engine::new(EngineConfig::default()).expect("engine");
        let mut tx = engine.transaction();
        tx.insert(quad(term.clone()).as_ref());
        tx.commit().expect("commit");
        let snapshot = engine.snapshot();
        let id = snapshot.lookup(term.as_ref()).expect("the term is stored");
        assert_eq!(snapshot.decode(id), Some(term));
    });
}

#[test]
fn a_term_at_the_ceiling_is_written_as_n_quads_turtle_and_json() {
    on_a_small_stack(|| {
        let quad = quad(deep(MAX_TRIPLE_TERM_DEPTH));
        for format in [RdfFormat::NQuads, RdfFormat::Turtle] {
            let mut writer = RdfSerializer::from_format(format).for_writer(Vec::new());
            writer.serialize_quad(&quad).expect("written");
            let text = String::from_utf8(writer.finish().expect("finished")).expect("text");
            assert_eq!(
                text.matches("<<(").count(),
                MAX_TRIPLE_TERM_DEPTH,
                "{format:?}"
            );
        }
        let mut json = Vec::new();
        write_term(QueryResultsFormat::Json, quad.object.as_ref(), &mut json);
        let json = String::from_utf8(json).expect("text");
        assert_eq!(
            json.matches("\"type\":\"triple\"").count(),
            MAX_TRIPLE_TERM_DEPTH
        );
    });
}

#[test]
fn a_term_at_the_ceiling_is_canonicalised() {
    on_a_small_stack(|| {
        let quad = quad(deep(MAX_TRIPLE_TERM_DEPTH));
        let canonical = Rdfc10::new()
            .canonicalize([quad.as_ref()])
            .expect("canonical");
        assert_eq!(
            canonical.to_nquads().matches("<<(").count(),
            MAX_TRIPLE_TERM_DEPTH
        );
        let mut dataset = Dataset::new();
        dataset.insert(&quad);
        dataset.canonicalize();
        assert_eq!(dataset.len(), 1);
        let object = dataset.iter().next().expect("the quad").object.into_owned();
        assert_eq!(
            object.to_string().matches("<<(").count(),
            MAX_TRIPLE_TERM_DEPTH
        );
    });
}
