//! A caller of the library can give a view whose reads end early: a [`StoredRead`] with a
//! callback of its own, or a snapshot that reads within a budget. What such a view didn't read
//! is unknown, so nothing is reported of it: the end is the outcome, in either state.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nrese_engine::{
    EncodedQuad, EncodedTriple, Engine, EngineConfig, QuadPattern, ReadModel, Snapshot,
};
use nrese_exec::Budget;
use nrese_rdf::NamedNodeRef;
use nrese_shacl::{
    SparqlFreeShapes, StoredRead, ValidationReport, compile, compile_change_shapes_within,
    validate, validate_changes, validate_shapes_change,
};
use nrese_sparql::{QueryEvaluationError, Resources};

use super::fixture::{DEFAULT, compiled, engine, id, insert, shapes_selection};

const SHAPES: &str = "ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .
    ex:T sh:targetSubjectsOf ex:p ; sh:property [ sh:path ( ex:p ex:q ) ; sh:maxCount 0 ] .";

type Outcome = Result<ValidationReport, QueryEvaluationError>;

/// A change that leaves an old finding and brings a new one.
struct Change {
    states: [Snapshot; 2],
    changed: Vec<EncodedQuad>,
    shapes: SparqlFreeShapes,
}

impl Change {
    fn new() -> Self {
        let engine = engine("ex:a ex:p ex:b .", SHAPES);
        let before = engine.snapshot();
        let shapes = SparqlFreeShapes::new(compiled(&before)).expect("no query");
        insert(&engine, "ex:b ex:q 1 .", None);
        let after = engine.snapshot();
        let changed: Vec<_> = after
            .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
            .filter(|quad| !before.contains_in(ReadModel::Asserted, quad))
            .collect();
        assert_eq!(changed.len(), 1);
        Self {
            states: [before, after],
            changed,
            shapes,
        }
    }

    /// Its report, taken as a change of the shapes or of the data, both states read as stored:
    /// `stops` are the callbacks of the state before and of the state after.
    fn report(&self, by_shapes: bool, stops: [&(dyn Fn() -> bool + Sync); 2]) -> Outcome {
        let before = StoredRead::new(&self.states[0], &|_| true, stops[0]);
        let after = StoredRead::new(&self.states[1], &|_| true, stops[1]);
        let (shapes, resources) = (&self.shapes, Resources::default());
        match by_shapes {
            true => {
                validate_shapes_change(&before, Some(shapes), &after, shapes, DEFAULT, &resources)
            }
            false => validate_changes(&before, &after, shapes, DEFAULT, &self.changed, &resources),
        }
    }
}

fn never() -> bool {
    false
}

/// A stored read that its caller ends, once and wherever in the validation, gives no report,
/// by a change of the data and of the shapes, in the state before and in the one after. Read to
/// its end, it gives the one new finding, and the state isn't clean.
#[test]
fn a_stored_read_its_caller_ends_gives_no_report() {
    let change = Change::new();
    for by_shapes in [false, true] {
        let whole = change.report(by_shapes, [&never, &never]);
        let whole = whole.expect("read to its end");
        assert_eq!((whole.results.len(), whole.clean), (1, false), "{whole:?}");
        for side in [0, 1] {
            let mut ended = 0;
            loop {
                let asked = AtomicUsize::new(0);
                let once = || asked.fetch_add(1, Ordering::Relaxed) == ended;
                let mut stops: [&(dyn Fn() -> bool + Sync); 2] = [&never, &never];
                stops[side] = &once;
                let outcome = change.report(by_shapes, stops);
                let at = format!("shapes {by_shapes}, state {side}, question {ended}");
                if asked.load(Ordering::Relaxed) <= ended {
                    assert_eq!(outcome.expect(&at), whole, "{at}: never ended");
                    break;
                }
                assert!(
                    matches!(outcome, Err(QueryEvaluationError::Cancelled)),
                    "{at}: {outcome:?}"
                );
                ended += 1;
            }
            assert!(
                ended > 2,
                "shapes {by_shapes}, state {side}: read {ended} times"
            );
        }
    }
}

/// Shapes aren't compiled from a stored read that its caller ends, wherever: some of them, or
/// none, would pass for all.
#[test]
fn a_stored_read_its_caller_ends_gives_no_shapes() {
    let snapshot = engine(
        "ex:a ex:p ex:b .",
        "ex:S sh:targetNode ex:a ; sh:sparql [ sh:select 'SELECT $this { FILTER(NOW() != ?x) }' ] .",
    )
    .snapshot();
    let graph = shapes_selection(&snapshot);
    let mut ended = 0;
    loop {
        let asked = AtomicUsize::new(0);
        let once = || asked.fetch_add(1, Ordering::Relaxed) == ended;
        let view = StoredRead::new(&snapshot, &|_| true, &once);
        let outcome = compile_change_shapes_within(&view, graph, &Resources::default());
        if asked.load(Ordering::Relaxed) <= ended {
            let shapes = outcome.expect("never ended").expect("well-formed");
            assert_eq!((shapes.len(), shapes.repeatable()), (1, false));
            break;
        }
        assert!(
            matches!(outcome, Err(QueryEvaluationError::Cancelled)),
            "question {ended}"
        );
        ended += 1;
    }
    assert!(ended > 2, "read {ended} times");
}

/// A store whose `ex:a` has a thousand other names, and the statement that is a finding there.
fn many_names() -> (Snapshot, EncodedQuad) {
    let engine = Engine::new(EngineConfig::default()).expect("engine");
    let ex = |local: &str| format!("http://example.com/{local}");
    let mut tx = engine.transaction();
    let a = tx.intern(NamedNodeRef::new_unchecked(&ex("a")).into());
    let same_as = NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let same_as = tx.intern(same_as.into());
    tx.read_equality_as(Some(same_as));
    for i in 1..1000 {
        let name = tx.intern(NamedNodeRef::new_unchecked(&ex(&format!("name{i}"))).into());
        tx.insert_inferred(EncodedTriple::new(name, same_as, a));
    }
    tx.commit().expect("commit");
    insert(&engine, "ex:a ex:p ex:b . ex:b ex:q 1 .", None);
    insert(&engine, SHAPES, Some(super::SHAPES_GRAPH));
    let snapshot = engine.snapshot();
    let pattern = QuadPattern {
        predicate: Some(id(&snapshot, &ex("p"))),
        ..QuadPattern::all()
    };
    let mut found = snapshot.quads_for_pattern_in(ReadModel::Asserted, &pattern);
    let finding = found.next().expect("the statement");
    drop(found);
    (snapshot, finding)
}

fn within(snapshot: &Snapshot, bytes: usize) -> Snapshot {
    let budget = Arc::new(Budget::new(bytes));
    snapshot.reading_within(budget).expect("room for a reader")
}

/// A snapshot whose budget refused a read gives neither a report nor shapes: by each way in, in
/// the state before and in the one after. With room for its reads it gives both.
#[test]
fn a_snapshot_that_refused_a_read_gives_no_report_and_no_shapes() {
    let (snapshot, finding) = many_names();
    let shapes = compiled(&snapshot);
    let graph = shapes_selection(&snapshot);
    let resources = Resources::default();
    let refused = within(&snapshot, 1024);
    let read = refused.quads_for_pattern_in(ReadModel::Materialised, &QuadPattern::all());
    let read = read.count();
    assert!(refused.read_refused().is_some(), "{read} statements read");
    let roomy = within(&snapshot, usize::MAX);

    let change = |before: &Snapshot, after: &Snapshot| {
        validate_changes(before, after, &shapes, DEFAULT, &[finding], &resources)
    };
    let shapes_change = |before: &Snapshot, after: &Snapshot| {
        validate_shapes_change(before, Some(&shapes), after, &shapes, DEFAULT, &resources)
    };
    let full = |view: &Snapshot| validate(view, &shapes, DEFAULT, &resources);
    let compiling = |view: &Snapshot| {
        compile_change_shapes_within(view, graph, &resources).map(|shapes| shapes.expect("shapes"))
    };
    for (way, outcome) in [
        ("a change, before", change(&refused, &roomy)),
        ("a change, after", change(&roomy, &refused)),
        ("a shapes change, before", shapes_change(&refused, &roomy)),
        ("a shapes change, after", shapes_change(&roomy, &refused)),
        ("in full", full(&refused)),
    ] {
        assert!(
            matches!(outcome, Err(QueryEvaluationError::MemoryLimit(_))),
            "{way}: {outcome:?}"
        );
    }
    assert!(matches!(
        compiling(&refused),
        Err(QueryEvaluationError::MemoryLimit(_))
    ));
    let errors = compile(&refused, graph).expect_err("not read to its end");
    assert!(errors[0].message.contains("read to its end"), "{errors:?}");

    for (way, outcome) in [
        ("a change", change(&roomy, &roomy)),
        ("a shapes change", shapes_change(&roomy, &roomy)),
    ] {
        let report = outcome.expect(way);
        assert!(report.conforms() && !report.clean, "{way}: {report:?}");
    }
    assert!(!full(&roomy).expect("in full").conforms());
    assert_eq!(compiling(&roomy).expect("compiled").len(), shapes.len());
    assert!(roomy.read_refused().is_none());
}

/// The same where it is the validation's own read that the budget refuses.
#[test]
fn a_validation_whose_own_read_is_refused_gives_no_report() {
    let (snapshot, _) = many_names();
    let shapes = compiled(&snapshot);
    let view = within(&snapshot, 1024);
    let outcome = validate(&view, &shapes, DEFAULT, &Resources::default());
    assert!(view.read_refused().is_some(), "{outcome:?}");
    assert!(
        matches!(outcome, Err(QueryEvaluationError::MemoryLimit(_))),
        "{outcome:?}"
    );
}
