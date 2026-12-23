//! What an open does where another program writes the store between its two halves.
#![allow(clippy::disallowed_methods)] // literals an earlier version stored

use nrese_engine::{EncodedQuad, Engine, EngineConfig, StoreFormat, TermId};
use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, Literal, NamedNode, Term};

use crate::service::hooks;
use crate::{StoreConfig, StoreService};

/// Spec: an open converts a store once. One that holds such a value again when it is opened the
/// second time, as another program can write it meanwhile, isn't opened a third time: it stays in
/// the earlier format, works, and the next open converts it.
#[test]
fn an_open_converts_a_store_once() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().to_owned();
    let write = move |value: &str| {
        let engine = Engine::open(&path, EngineConfig::default()).expect("the engine opens");
        let mut tx = engine.transaction();
        let node = |name: &str| Term::from(NamedNode::new_unchecked(format!("urn:{name}")));
        let datatype = Datatype::stored(rdf::LANG_STRING.into_owned());
        let old = Term::from(Literal::new_typed_literal(value, datatype));
        let quad = EncodedQuad {
            subject: tx.intern(node("s").as_ref()),
            predicate: tx.intern(node("p").as_ref()),
            object: tx.intern(old.as_ref()),
            graph: TermId::DEFAULT_GRAPH,
        };
        assert!(tx.insert_encoded(quad));
        tx.commit().expect("committed");
    };
    write("x");
    let opens = std::rc::Rc::new(std::cell::Cell::new(0));
    let (between, count) = (write.clone(), std::rc::Rc::clone(&opens));
    hooks::BETWEEN_OPENS.set(Some(Box::new(move || {
        count.set(count.get() + 1);
        between("y");
    })));
    {
        let store = StoreService::new(StoreConfig::on_disk(dir.path())).expect("the store opens");
        assert_eq!(opens.get(), 1);
        assert!(store.engine().needs_conversion());
        assert_eq!(store.untagged_language_strings(), 1);
    }
    let store = StoreService::new(StoreConfig::on_disk(dir.path())).expect("the store opens");
    assert!(!store.engine().needs_conversion());
    assert_eq!(store.untagged_language_strings(), 0);
    assert_eq!(store.config().format, StoreFormat::Raised);
}
