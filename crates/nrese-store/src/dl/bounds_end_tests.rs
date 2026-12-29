//! What stops a read's build of the bounds, and what doesn't: the store's end does, the end of
//! the request that began it doesn't.

use std::sync::mpsc;

use super::*;
use crate::catalog::{Catalog, DEFAULT_REPOSITORY, RepositorySettings};

const WAIT: Duration = Duration::from_secs(20);

/// Holds the next build of `store`'s bounds at `point`: told there, and let go by the sender.
fn held(store: &StoreService, point: Point) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (reached, holding) = mpsc::channel();
    let (go, release) = mpsc::channel::<()>();
    seam::set(&store.dl().bounds, point, move || {
        reached.send(()).unwrap();
        let _ = release.recv_timeout(WAIT);
    });
    (holding, go)
}

/// A catalogue on disk in `dir` under `owl2-dl`, with a repository `other`.
fn catalogue(dir: &std::path::Path) -> Catalog {
    let config = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl);
    let store = StoreService::new(StoreConfig::on_disk(dir)).unwrap();
    let catalogue = Catalog::open(store, ReasonerService::new(config)).unwrap();
    let settings = RepositorySettings::default();
    catalogue.create("other", settings).unwrap();
    catalogue
}

/// The store of `id`, holding [`LOWERED`]'s data with no bounds built.
fn store_of(catalogue: &Catalog, id: &str) -> Arc<StoreService> {
    let store = Arc::clone(catalogue.get(id).unwrap().pipeline.read().store());
    written(&store, LOWERED);
    store
}

/// Spec (docs/limits.md, "Reasoning": a build outlives the read that began it because the store
/// keeps it for later reads): a store with no later reads, removed, unavailable until a start
/// (here: its settings written but not made durable) or its server stopping, ends a build
/// under way at its next poll, U1's or the taxonomy's. The read's view tells why, and nothing
/// stopped is kept: neither view, nor U1, nor taxonomy.
#[test]
fn a_build_under_way_ends_with_its_store_and_is_not_kept() {
    let cases = [
        ("removal", "other"),
        ("failed change", "other"),
        ("stop", "other"),
        ("stop", DEFAULT_REPOSITORY),
    ];
    for (what, id) in cases {
        for point in [Point::Build, Point::Taxonomy] {
            let case = format!("{what} of {id} at {point:?}");
            let dir = tempfile::tempdir().unwrap();
            let catalogue = catalogue(dir.path());
            let store = store_of(&catalogue, id);
            let (holding, go) = held(&store, point);
            let reader = {
                let store = Arc::clone(&store);
                std::thread::spawn(move || view(&store).1.unavailable.clone())
            };
            holding.recv_timeout(WAIT).expect("the read builds");
            match what {
                "removal" => assert!(catalogue.delete(id).is_ok(), "{case}"),
                "failed change" => {
                    let titled = RepositorySettings {
                        title: Some("titled".to_owned()),
                        ..RepositorySettings::default()
                    };
                    crate::metadata::tests::FAIL_DIR_SYNC.set(true);
                    let changed = catalogue.change(id, titled);
                    crate::metadata::tests::FAIL_DIR_SYNC.set(false);
                    assert!(changed.is_err(), "{case}: premise");
                    assert!(catalogue.unavailable(id).is_some(), "{case}: premise");
                }
                _ => catalogue.end_bounds(),
            }
            go.send(()).unwrap();
            let why = reader.join().unwrap();
            assert_eq!(why.as_deref(), Some(STORE_ENDED), "{case}");
            assert!(lock(&store.dl().bounds.view).is_none(), "{case}: a view");
            let upper = PublicationBasis::upper(&store.engine().snapshot());
            assert_eq!(upper.is_some(), point == Point::Taxonomy, "{case}: U1");
            let taxonomy = upper.is_some_and(|upper| lock(&upper.taxonomy).is_some());
            assert!(!taxonomy, "{case}: a taxonomy");
        }
    }
}

/// Spec (as above): the taxonomy's run itself looks for the store's end, not only what comes
/// before and after it.
#[test]
fn a_taxonomys_run_ends_with_its_store() {
    let store = lowered();
    let snapshot = store.engine().snapshot();
    let ontology = crate::dl::query::ontology_at(&store, &snapshot, &|| false);
    let ontology = ontology.expect("the ontology");
    let run = || crate::dl::lower::tbox_taxonomy(&store, ontology.value()).stopped;
    assert!(!run(), "premise: it runs to its end");
    store.dl().bounds.end();
    assert!(run());
}

/// Spec (as above): a taxonomy whose store ended before its run handed it back isn't kept, though
/// it looks finished: incomplete for an axiom left out (an irregular role hierarchy), and not
/// stopped.
#[test]
fn a_taxonomy_handed_back_after_its_stores_end_is_not_kept() {
    let store = lowered();
    let irregular = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { :r3 owl:propertyChainAxiom ( :r1 :r2 ) . :r3 rdfs:subPropertyOf :r1 .
           :r1 a owl:ObjectProperty . :r2 a owl:ObjectProperty . :r3 a owl:ObjectProperty . }";
    written(&store, irregular);
    let snapshot = store.engine().snapshot();
    let ontology = crate::dl::query::ontology_at(&store, &snapshot, &|| false);
    let run = crate::dl::lower::tbox_taxonomy(&store, ontology.expect("it").value());
    assert!(!run.complete() && !run.stopped, "premise");
    let (holding, go) = held(&store, Point::TaxonomyCharge);
    let reader = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || view(&store).1.unavailable.clone())
    };
    holding.recv_timeout(WAIT).expect("the run ends");
    store.dl().bounds.end();
    go.send(()).unwrap();
    assert_eq!(reader.join().unwrap().as_deref(), Some(STORE_ENDED));
    let upper = PublicationBasis::upper(&snapshot).expect("premise: U1 is built");
    assert!(lock(&upper.taxonomy).is_none(), "kept");
}

/// Spec ([`Catalog::change`]: the new reasoning takes effect at once): a change of rules retires
/// the write path and keeps the store, whose later reads get their bounds.
#[test]
fn bounds_are_built_after_a_change_of_rules() {
    let dir = tempfile::tempdir().unwrap();
    let catalogue = catalogue(dir.path());
    let store = store_of(&catalogue, "other");
    for reasoning in ["owl2-rl", "owl2-dl"] {
        let settings = RepositorySettings {
            reasoning: Some(reasoning.to_owned()),
            ..RepositorySettings::default()
        };
        catalogue.change("other", settings).unwrap();
    }
    assert_eq!(view(&store).1.unavailable, None);
}

/// Spec (docs/limits.md, "Reasoning": the bounds run on past the query timeout and are kept
/// for later reads): a read whose request ends while it builds goes on building, U1 and
/// taxonomy, and the next read finds the view and builds none.
#[test]
fn a_build_goes_on_past_its_request_for_the_next_read() {
    for point in [Point::Build, Point::Taxonomy] {
        let store = lowered();
        let (holding, go) = held(&store, point);
        let ended = Arc::new(AtomicBool::new(false));
        let reader = {
            let (store, ended) = (Arc::clone(&store), Arc::clone(&ended));
            std::thread::spawn(move || {
                let snapshot = store.engine().snapshot();
                let stop = || ended.load(Ordering::SeqCst);
                drop(view_until(&store, &snapshot, None, Some(&stop)));
            })
        };
        holding.recv_timeout(WAIT).expect("the read builds");
        ended.store(true, Ordering::SeqCst);
        go.send(()).unwrap();
        reader.join().unwrap();
        let again = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&again);
        seam::set(&store.dl().bounds, Point::View, move || {
            seen.store(true, Ordering::SeqCst);
        });
        assert_eq!(view(&store).1.unavailable, None, "{point:?}");
        assert!(!again.load(Ordering::SeqCst), "{point:?}: built again");
        seam::at(&store.dl().bounds, Point::View); // the hook, unused, goes
    }
}
