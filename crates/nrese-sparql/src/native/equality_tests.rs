//! Package 3.4's guards for the static equality representatives.
//! Only a published snapshot's classes enter the process-wide entry.
//! An unpublished snapshot's classes are built for its request
//! and kept nowhere else.
//!
//! The oracle for every answer is the same query evaluated as written (`as_written`), which
//! reads no representatives: the representatives only let a join run on one identity per
//! class where its aggregates can't tell, so the answers are equal. The entry is process-wide
//! and tests run in parallel: each guard checks that it holds nothing of the guard's own
//! unpublished snapshots and only published state at all, which no other test can make false
//! once the admission is right.

use std::sync::Arc;

use nrese_engine::{
    EncodedQuad, EncodedTriple, Engine, EngineConfig, InferredMask, InferredSubset, Snapshot,
    TermId,
};
use nrese_exec::{Budget, Envelope};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql_syntax::Query;

use super::equality::{
    Representatives, admit, builds, kept_for, kept_is_published, on_build, refused, representative,
};
use crate::{QueryOptions, QueryResults, ReadView};

const EX: &str = "http://example.com/";
const SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";

/// Per key, the distinct values its partners have: the detached OPTIONAL joins on `?y`, which
/// feeds no aggregate, so it runs over representatives (`sets`).
const QUERY: &str = "SELECT ?k (COUNT(DISTINCT ?x) AS ?n) WHERE { \
     ?k <http://example.com/p0> ?y . OPTIONAL { ?y <http://example.com/p1> ?x } } GROUP BY ?k";

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

fn literal(text: &str) -> Term {
    Literal::new_simple_literal(text).into()
}

fn config() -> EngineConfig {
    EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    }
}

fn closed() -> QueryOptions {
    QueryOptions {
        equality_closed: true,
        ..QueryOptions::default()
    }
}

/// A count's number (its literal's value), `-` where unbound.
fn count(term: Option<&Term>) -> String {
    match term {
        Some(Term::Literal(literal)) => literal.value().to_owned(),
        Some(other) => other.to_string(),
        None => "-".to_owned(),
    }
}

/// `view`'s answers to [`QUERY`] under `options`, one `key count` line each, sorted.
fn answers<V: ReadView>(view: &V, options: &QueryOptions) -> Vec<String> {
    let query = Query::parse(QUERY, None).unwrap();
    let QueryResults::Solutions(rows) = crate::evaluate_query(view, &query, options).unwrap()
    else {
        panic!("solutions")
    };
    let mut out: Vec<String> = rows
        .map(|row| {
            let row = row.unwrap();
            format!("{} {}", row.get("k").unwrap(), count(row.get("n")))
        })
        .collect();
    out.sort();
    out
}

/// `view`'s answers under `options` and as written, which must agree.
fn agreed<V: ReadView>(view: &V, options: &QueryOptions, what: &str) -> Vec<String> {
    let got = answers(view, options);
    let written = QueryOptions {
        as_written: true,
        ..options.clone()
    };
    assert_eq!(got, answers(view, &written), "{what}: answers as written");
    got
}

/// An unpublished view's query: answered as written, the classes built for it (the guard
/// reaches them), and nothing kept for it or for any unpublished state.
fn unpublished<V: ReadView>(view: &V, evaluated: Option<&Snapshot>, what: &str) {
    let before = builds();
    let got = answers(view, &closed());
    if let Some(snapshot) = evaluated {
        assert!(!kept_for(snapshot), "{what}: nothing kept for its version");
    }
    assert!(kept_is_published(), "{what}: only published state kept");
    assert!(builds() > before, "{what}: the classes were built for it");
    let written = QueryOptions {
        as_written: true,
        ..closed()
    };
    assert_eq!(got, answers(view, &written), "{what}: answers as written");
}

/// The terms of [`ordinary`] and [`colliding`], interned in this order in both, so that both
/// engines give them the same ids.
struct Ids {
    a: TermId,
    link: TermId,
    b: TermId,
    k1: TermId,
    k2: TermId,
    k3: TermId,
    c: TermId,
    p0: TermId,
    p1: TermId,
    p2: TermId,
    one: TermId,
    two: TermId,
    three: TermId,
    nine: TermId,
}

impl Ids {
    fn interned(tx: &nrese_engine::Transaction<'_>, link: &str) -> Self {
        let named = |local: &str| tx.intern(iri(local).as_ref().into());
        let a = named("a");
        let link = tx.intern(NamedNode::new_unchecked(link).as_ref().into());
        let b = named("b");
        let (k1, k2, k3, c) = (named("k1"), named("k2"), named("k3"), named("c"));
        let (p0, p1, p2) = (named("p0"), named("p1"), named("p2"));
        let text = |text: &str| tx.intern(literal(text).as_ref());
        Ids {
            a,
            link,
            b,
            k1,
            k2,
            k3,
            c,
            p0,
            p1,
            p2,
            one: text("1"),
            two: text("2"),
            three: text("3"),
            nine: text("9"),
        }
    }
}

fn asserted(s: TermId, p: TermId, o: TermId) -> EncodedQuad {
    EncodedQuad::new(s, p, o, TermId::DEFAULT_GRAPH)
}

/// Ordinary equality, closed: `a` and `b` one identity (`sameAs` both ways, inferred), `c`
/// alone. Asserted: `k1 p0 a`, `k2 p0 b`, `k3 p0 c`, `a p1 "1"`, `b p1 "2"`, `c p1 "3"`; the
/// rest of the closure inferred, and `c p2 "9"`, an inferred statement no answer reads.
/// Answers: `k1` and `k2` 2 each, `k3` 1.
fn ordinary() -> Engine {
    let engine = Engine::new(config()).unwrap();
    let mut tx = engine.transaction();
    let i = Ids::interned(&tx, SAME_AS);
    for (s, p, o) in [
        (i.k1, i.p0, i.a),
        (i.k2, i.p0, i.b),
        (i.k3, i.p0, i.c),
        (i.a, i.p1, i.one),
        (i.b, i.p1, i.two),
        (i.c, i.p1, i.three),
    ] {
        assert!(tx.insert_encoded(asserted(s, p, o)));
    }
    for (s, p, o) in [
        (i.a, i.link, i.b),
        (i.b, i.link, i.a),
        (i.k1, i.p0, i.b),
        (i.k2, i.p0, i.a),
        (i.a, i.p1, i.two),
        (i.b, i.p1, i.one),
        (i.c, i.p2, i.nine),
    ] {
        assert!(tx.insert_inferred(EncodedTriple::new(s, p, o)));
    }
    tx.commit().unwrap();
    engine
}

fn ids(engine: &Engine) -> Ids {
    Ids::interned(&engine.transaction(), SAME_AS)
}

const ORDINARY: [&str; 3] = [
    "<http://example.com/k1> 2",
    "<http://example.com/k2> 2",
    "<http://example.com/k3> 1",
];

/// A writer's change of existing ids only, keeping the closure: `k3` gains the class of `a`
/// (`k3 p0 a`, and `k3 p0 b` inferred) and `c` loses its value. Answers: every key 2.
fn change(tx: &mut nrese_engine::Transaction<'_>, i: &Ids) {
    assert!(
        tx.insert_encoded(asserted(i.k3, i.p0, i.a)),
        "existing ids only"
    );
    assert!(tx.insert_inferred(EncodedTriple::new(i.k3, i.p0, i.b)));
    assert!(tx.remove_encoded(asserted(i.c, i.p1, i.three)));
}

fn budget() -> Arc<Budget> {
    Arc::new(Budget::unlimited())
}

/// Pending state of both kinds, no private ids, through explicit
/// snapshots (route A) and transactions read as views (route B).
///
/// - Input: closed ordinary data, its published answer warmed; a writer's change of existing
///   ids (an insert and a delete) read through `pending_snapshot`, `pending_over` and the
///   transaction itself; an INSERT then DELETE of the same statement; `Engine::speculative`'s
///   private transaction changed the same way, also read as a view (`PendingRead`); a private
///   transaction's change, from both builders.
/// - Expected: each pending query is answered as written, builds its classes, and leaves
///   nothing in the process-wide entry for its version, nor any unpublished state; the
///   published snapshot is answered as before.
#[test]
fn pending_state_of_both_kinds_keeps_no_classes() {
    let engine = ordinary();
    let published = engine.snapshot();
    assert_eq!(agreed(&published, &closed(), "published"), ORDINARY);
    let i = ids(&engine);

    let mut writer = engine.transaction();
    change(&mut writer, &i);
    let pending = writer.pending_snapshot();
    assert_eq!(
        answers(
            &pending,
            &QueryOptions {
                as_written: true,
                ..closed()
            }
        ),
        [
            "<http://example.com/k1> 2",
            "<http://example.com/k2> 2",
            "<http://example.com/k3> 2",
        ],
        "the fixture's pending answer"
    );
    unpublished(&pending, Some(&pending), "writer, pending_snapshot");
    let over = writer.pending_over(&published, &[]);
    unpublished(&over, Some(&over), "writer, pending_over");
    unpublished(&writer, None, "writer, as a view");
    drop(writer);

    let mut undone = engine.transaction();
    let moved = asserted(i.k3, i.p0, i.a);
    assert!(undone.insert_encoded(moved));
    assert!(undone.remove_encoded(moved));
    let undone_pending = undone.pending_snapshot();
    unpublished(&undone_pending, Some(&undone_pending), "INSERT then DELETE");
    drop(undone);

    // `change` on the private kind, whose removal is the fallible one.
    let charged = budget();
    let mut speculative = engine.speculative(Arc::clone(&charged));
    assert!(
        speculative.try_insert_encoded(moved).unwrap(),
        "existing ids only"
    );
    assert!(speculative.insert_inferred(EncodedTriple::new(i.k3, i.p0, i.b)));
    assert!(
        speculative
            .try_remove_encoded(asserted(i.c, i.p1, i.three))
            .unwrap()
    );
    let speculative_pending = speculative.pending_snapshot().unwrap();
    unpublished(
        &speculative_pending,
        Some(&speculative_pending),
        "speculative, pending_snapshot",
    );
    let as_view = crate::view::PendingRead::new(&speculative, &charged);
    unpublished(&as_view, None, "speculative, as a view");
    drop(speculative);

    let mut private = engine.speculative_over(&published, budget()).unwrap();
    for (s, o) in [("k3", "a"), ("k3", "b")] {
        let quad = Quad::new(iri(s), iri("p0"), iri(o), GraphName::DefaultGraph);
        assert!(
            private.try_insert(quad.as_ref()).unwrap(),
            "existing terms only"
        );
    }
    let private_pending = private.pending_snapshot().unwrap();
    unpublished(&private_pending, Some(&private_pending), "private");
    let private_over = private.pending_over(&published, &[]).unwrap();
    unpublished(&private_over, Some(&private_over), "private, over");
    drop(private);

    assert_eq!(
        agreed(&engine.snapshot(), &closed(), "published, after"),
        ORDINARY
    );
}

/// No laundering through views.
///
/// - Input: a writer's pending snapshot through every derived view (stored, equality,
///   canonical, a reader's budget, an inferred subset, a mask, a chain of them); the published
///   snapshot with statements added, as the OWL 2 DL bounds make them (`with_inferred_added`,
///   `with_inferred_added_within`, then equality). Each hides or adds only what keeps the data
///   closed.
/// - Expected: none of them keeps classes in the process-wide entry, each is answered as
///   written; a published restriction is answered as written, and so is the published
///   snapshot after it.
#[test]
fn views_of_unpublished_state_keep_no_classes() {
    let engine = ordinary();
    let published = engine.snapshot();
    let i = ids(&engine);
    let unread = asserted(i.c, i.p2, i.nine);
    let same_as = Some(i.link);

    let mut writer = engine.transaction();
    change(&mut writer, &i);
    let pending = writer.pending_snapshot();
    let mask = InferredMask::hiding(&pending, &[unread], &budget()).unwrap();
    let views: Vec<(&str, Snapshot)> = vec![
        ("stored", pending.stored()),
        ("equality", pending.with_equality(same_as)),
        ("canonical", pending.with_canonical_equality()),
        ("reading within", pending.reading_within(budget()).unwrap()),
        (
            "subset without",
            pending.with_inferred_subset(InferredSubset::Without(vec![unread])),
        ),
        (
            "mask",
            pending
                .with_inferred_mask(&mask, true, &budget())
                .unwrap()
                .expect("a mask over the pending state"),
        ),
        (
            "a chain",
            pending
                .with_inferred_subset(InferredSubset::Without(vec![unread]))
                .stored()
                .with_equality(same_as)
                .reading_within(budget())
                .unwrap(),
        ),
    ];
    for (what, view) in &views {
        unpublished(view, Some(view), &format!("pending, {what}"));
    }
    drop(writer);

    // The DL bounds' construction: statements the published state doesn't have, added.
    let added = [
        EncodedTriple::new(i.k3, i.p0, i.a),
        EncodedTriple::new(i.k3, i.p0, i.b),
    ];
    let added_quads: Vec<EncodedQuad> = added
        .iter()
        .map(|t| asserted(t.subject, t.predicate, t.object))
        .collect();
    let additions: Vec<(&str, Snapshot)> = vec![
        ("added", published.with_inferred_added(&added_quads)),
        (
            "added, equality",
            published
                .with_inferred_added(&added_quads)
                .with_equality(same_as),
        ),
        (
            "added within",
            published
                .with_inferred_added_within(&added, &budget())
                .unwrap(),
        ),
    ];
    for (what, view) in &additions {
        unpublished(view, Some(view), &format!("published, {what}"));
    }

    let restriction = published.with_inferred_subset(InferredSubset::Without(vec![unread]));
    assert_eq!(
        agreed(&restriction, &closed(), "a published restriction"),
        ORDINARY
    );
    assert_eq!(agreed(&published, &closed(), "published, after"), ORDINARY);
}

/// Compact equality: facts over each class's smallest id, `b sameAs a` inferred. Answers
/// expanded: `k1` and `k2` 2 each, `k3` 1.
fn compact() -> Engine {
    let engine = Engine::new(config()).unwrap();
    let mut tx = engine.transaction();
    let i = Ids::interned(&tx, SAME_AS);
    for (s, p, o) in [
        (i.k1, i.p0, i.a),
        (i.k2, i.p0, i.a),
        (i.k3, i.p0, i.c),
        (i.a, i.p1, i.one),
        (i.a, i.p1, i.two),
        (i.c, i.p1, i.three),
    ] {
        assert!(tx.insert_encoded(asserted(s, p, o)));
    }
    assert!(tx.insert_inferred(EncodedTriple::new(i.b, i.link, i.a)));
    tx.commit().unwrap();
    engine.transaction().install(Some(i.link), None);
    engine
}

/// One version read in each interpretation, each first on a
/// version of its own, and a restriction against its source, warmed in both orders.
///
/// - Input: [`compact`] read with equality (the classes), stored (a scan of `sameAs`) and with
///   canonical answers, each read first on a fresh engine's version, then the others; ordinary
///   closed data and its restriction hiding every inferred statement, in which `a` and `b` are
///   two identities.
/// - Expected: in every order each is answered as written: the restriction `k1` and `k2` 1
///   each (another identity's map would join `b`'s value to `k1`), its source as
///   [`ORDINARY`].
#[test]
fn interpretations_and_restrictions_answer_in_either_order() {
    let plain = closed();
    let canonical = QueryOptions {
        equality_canonical: true,
        ..closed()
    };
    let expanded = [
        "<http://example.com/k1> 2",
        "<http://example.com/k2> 2",
        "<http://example.com/k3> 1",
    ];
    for first in 0..3 {
        let engine = compact();
        let snapshot = engine.snapshot();
        let mut reads: Vec<(&str, Snapshot, &QueryOptions)> = vec![
            ("compact, equality", snapshot.clone(), &plain),
            ("compact, stored", snapshot.stored(), &plain),
            ("compact, canonical", snapshot.clone(), &canonical),
        ];
        reads.rotate_left(first);
        for (what, view, options) in &reads {
            let got = agreed(view, options, what);
            if *what == "compact, equality" {
                assert_eq!(got, expanded, "{what}");
            }
        }
    }

    let engine = ordinary();
    let source = engine.snapshot();
    let hidden: Vec<EncodedQuad> = source
        .quads_for_pattern_in(
            nrese_engine::ReadModel::Inferred,
            &nrese_engine::QuadPattern::all(),
        )
        .collect();
    let restriction = source.with_inferred_subset(InferredSubset::Without(hidden));
    let alone = [
        "<http://example.com/k1> 1",
        "<http://example.com/k2> 1",
        "<http://example.com/k3> 1",
    ];
    for restricted_first in [false, true] {
        for step in 0..2 {
            if (step == 0) == restricted_first {
                assert_eq!(agreed(&restriction, &closed(), "the restriction"), alone);
            } else {
                assert_eq!(agreed(&source, &closed(), "its source"), ORDINARY);
            }
        }
    }
}

/// Two identities at the same ids and revision: `a` and `b` one class in the first engine
/// ([`ordinary`]'s order of terms), two in this one (`link` is no `sameAs`). Asserted:
/// `k1 p0 a`, `k2 p0 b`, `a p1 "1"`, `b p1 "2"`, `a link b`. Answers: each key 1.
fn colliding() -> Engine {
    let engine = Engine::new(config()).unwrap();
    let mut tx = engine.transaction();
    let i = Ids::interned(&tx, &format!("{EX}link"));
    for (s, p, o) in [
        (i.k1, i.p0, i.a),
        (i.k2, i.p0, i.b),
        (i.a, i.p1, i.one),
        (i.b, i.p1, i.two),
        (i.a, i.link, i.b),
    ] {
        assert!(tx.insert_encoded(asserted(s, p, o)));
    }
    tx.commit().unwrap();
    engine
}

/// Classes kept for one engine's version are never another's.
///
/// - Input: the first engine's classes kept (`a` and `b` one identity), the engine then
///   dropped, its snapshot living on in the entry alone; a second engine at the same revision,
///   with `a` and `b` at the same ids, two identities; then both engines live at once.
/// - Expected: the second engine's query builds its own classes and answers each key 1, as
///   written (the first engine's classes would join `b`'s value to `k1`).
#[test]
fn classes_kept_for_one_engine_are_not_anothers() {
    let separate = ["<http://example.com/k1> 1", "<http://example.com/k2> 1"];
    for both_live in [false, true] {
        let first = ordinary();
        let warmed = first.snapshot();
        assert_eq!(agreed(&warmed, &closed(), "the first engine"), ORDINARY);
        let first_ids = (ids(&first).a, ids(&first).b, warmed.revision());
        let kept = both_live.then_some((first, warmed));

        let second = colliding();
        let snapshot = second.snapshot();
        let tx = second.transaction();
        let second_ids = Ids::interned(&tx, &format!("{EX}link"));
        drop(tx);
        assert_eq!(
            first_ids,
            (second_ids.a, second_ids.b, snapshot.revision()),
            "the fixture: the same ids and revision in both engines"
        );
        let before = builds();
        assert_eq!(
            agreed(&snapshot, &closed(), "the second engine"),
            separate,
            "both live: {both_live}"
        );
        assert!(builds() > before, "the second engine built its own classes");
        drop(kept);
    }
}

/// Compact equality, one class of 20,000 identities: `k1 p0 a`, `a p1 "1"`, each alias
/// `sameAs a` (inferred). Read canonically, the query reads a row per class, the classes a
/// pair per identity.
fn one_large_class() -> (Engine, Ids) {
    let engine = Engine::new(config()).unwrap();
    let mut tx = engine.transaction();
    let i = Ids::interned(&tx, SAME_AS);
    for (s, p, o) in [(i.k1, i.p0, i.a), (i.a, i.p1, i.one)] {
        assert!(tx.insert_encoded(asserted(s, p, o)));
    }
    for n in 0..20_000 {
        let alias = tx.intern(iri(&format!("alias{n}")).as_ref().into());
        assert!(tx.insert_inferred(EncodedTriple::new(alias, i.link, i.a)));
    }
    tx.commit().unwrap();
    engine.transaction().install(Some(i.link), None);
    (engine, i)
}

/// A budget no query here comes near.
const AMPLE: usize = 1 << 30;

/// `view`'s answers to [`QUERY`] under `options` within `limit` bytes, as [`answers`] gives
/// them; `None` where the budget refuses the query.
fn within<V: ReadView>(view: &V, options: &QueryOptions, limit: usize) -> Option<Vec<String>> {
    let query = Query::parse(QUERY, None).unwrap();
    let mut options = options.clone();
    options.resources.memory = Envelope::new(Some(limit), None);
    let Ok(QueryResults::Solutions(rows)) = crate::evaluate_query(view, &query, &options) else {
        return None;
    };
    let rows = rows.collect::<Result<Vec<_>, _>>().ok()?;
    let mut got: Vec<String> = rows
        .iter()
        .map(|row| format!("{} {}", row.get("k").unwrap(), count(row.get("n"))))
        .collect();
    got.sort();
    Some(got)
}

/// The least budget up to [`AMPLE`] under which `answers` holds (a search: answering is
/// monotone in the budget).
fn least(mut answers: impl FnMut(usize) -> bool) -> usize {
    let (mut low, mut high) = (0, AMPLE);
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if answers(middle) {
            high = middle;
        } else {
            low = middle;
        }
    }
    high
}

/// An unpublished request's classes are charged to its query's budget,
/// and where it has no room for them, the query is answered without them.
///
/// - Input: compact equality, one class of 20,000 identities read canonically (the query reads
///   a row per class, the classes a pair per identity), a writer's pending change; the least
///   budget that answers the query (a search: answering is monotone in the budget), and an
///   ample one.
/// - Expected: under the least budget the classes are refused, being an entry per identity
///   beyond what the query holds, and the query answers as written without them; under the
///   ample one they are built and none is refused. Nothing is kept for the pending version.
#[test]
fn a_refused_request_build_answers_without_classes() {
    let (engine, i) = one_large_class();
    let mut writer = engine.transaction();
    assert!(writer.insert_encoded(asserted(i.k2, i.p0, i.a)));
    let pending = writer.pending_snapshot();
    let canonical = QueryOptions {
        equality_canonical: true,
        ..closed()
    };
    let expected = answers(
        &pending,
        &QueryOptions {
            as_written: true,
            ..canonical.clone()
        },
    );
    assert_eq!(
        expected,
        ["<http://example.com/k1> 1", "<http://example.com/k2> 1"],
        "the fixture's answer"
    );
    let under = |limit: usize| within(&pending, &canonical, limit);
    let (before, built) = (refused(), builds());
    assert_eq!(under(AMPLE).as_deref(), Some(&expected[..]), "ample");
    assert_eq!(refused(), before, "ample: nothing refused");
    assert!(builds() > built, "ample: the classes were built");
    let high = least(|limit| under(limit).is_some());
    let before = refused();
    assert_eq!(
        under(high).as_deref(),
        Some(&expected[..]),
        "under {high} bytes"
    );
    assert!(
        refused() > before,
        "under the least budget ({high} bytes) the classes were refused"
    );
    assert!(!kept_for(&pending), "nothing kept for the pending version");
    assert!(kept_is_published(), "only published state kept");
}

/// A published build doesn't stop another repository's query.
///
/// - Input: one engine's published query held inside the build of its classes; while it is
///   held, a query on another engine's published snapshot (another repository).
/// - Expected: the second query answers, with classes it built itself, before the first is
///   let go ([`ORDINARY`], as written); then the first answers [`ORDINARY`] too.
#[test]
fn a_held_published_build_does_not_stop_another_repositorys_query() {
    use std::sync::mpsc::channel;
    use std::time::Duration;

    let first = ordinary();
    let held = first.snapshot();
    let (entered, began) = channel();
    let (release, released) = channel::<()>();
    let holder = std::thread::spawn(move || {
        on_build(move || {
            entered.send(()).unwrap();
            // Bounded: a guard that fails drops its sender and ends the hold at once.
            let _ = released.recv_timeout(Duration::from_secs(60));
        });
        answers(&held, &closed())
    });
    began
        .recv_timeout(Duration::from_secs(30))
        .expect("the first query's build began");

    let second = ordinary();
    let other = second.snapshot();
    let (sent, answered) = channel();
    let reader = std::thread::spawn(move || {
        let before = builds();
        let got = answers(&other, &closed());
        sent.send((got, builds() - before)).unwrap();
    });
    let during = answered.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    let first_answer = holder.join().unwrap();
    reader.join().unwrap();

    let (got, built) = during.expect("another repository's query answered during the build");
    assert_eq!(got, ORDINARY, "another repository's answers");
    assert_eq!(
        built, 1,
        "another repository's classes, built for its own version"
    );
    assert_eq!(first_answer, ORDINARY, "the held query's answers");
}

/// A late build of an older version leaves a newer version's entry in place.
///
/// - Input: an engine's version, then a commit's later one, whose entry the slot holds; the
///   older version's classes admitted after it (a build that began before the commit and
///   ended after the newer entry was made).
/// - Expected: the slot still holds the newer version's entry, the same one; the older
///   version's query still gets its own classes (`a` and `b` one identity, `a` the least).
#[test]
fn a_late_build_of_an_older_version_leaves_the_newer_entry() {
    let engine = ordinary();
    let older = engine.snapshot();
    let i = ids(&engine);
    let mut writer = engine.transaction();
    change(&mut writer, &i);
    writer.commit().unwrap();
    let newer = engine.snapshot();
    assert!(
        newer.revision() > older.revision(),
        "the fixture: a later revision"
    );
    assert!(
        i.a.raw() < i.b.raw(),
        "the fixture: `a` the least of its class"
    );

    // The newer version's entry: a stand-in, told apart by its pointer.
    let entry = Arc::new(Representatives::new());
    let slot = std::sync::Mutex::new(Some((newer.clone(), Arc::clone(&entry))));
    let state = older.shared_state().expect("a published snapshot");
    let got = admit(&slot, &state, &budget()).expect("room for them").0;

    let kept = slot.lock().unwrap();
    let (at, held) = kept.as_ref().expect("an entry");
    assert!(at.same_version(&newer), "the newer version's entry is kept");
    assert!(Arc::ptr_eq(held, &entry), "the same entry");
    assert_eq!(
        representative(&got, i.b.raw()),
        i.a.raw(),
        "the older query's classes"
    );
    assert_eq!(
        representative(&got, i.a.raw()),
        i.a.raw(),
        "the older query's classes"
    );
}

/// The first build of a version to publish wins: a build that ends after it gets the
/// published entry, and its own is dropped.
///
/// - Input: a slot holding an entry for a published version (a stand-in, told apart by its
///   pointer); that version's classes admitted again.
/// - Expected: the reader gets the published entry, holding no charge: its own build was
///   charged to its budget and dropped with the charge, which is back where it was. The slot
///   still holds the entry.
#[test]
fn a_build_that_ends_second_gets_the_published_entry() {
    let engine = ordinary();
    let snapshot = engine.snapshot();
    let entry = Arc::new(Representatives::new());
    let slot = std::sync::Mutex::new(Some((snapshot.clone(), Arc::clone(&entry))));
    let state = snapshot.shared_state().expect("a published snapshot");
    let charged = budget();
    let before = charged.used();
    let (got, held) = admit(&slot, &state, &charged).expect("room for them");

    assert!(
        Arc::ptr_eq(&got, &entry),
        "the reader gets the published entry"
    );
    assert!(held.is_none(), "the reader holds no charge");
    assert!(charged.peak() > before, "its own build was charged");
    assert_eq!(charged.used(), before, "and its charge released");
    let kept = slot.lock().unwrap();
    let (_, held) = kept.as_ref().expect("an entry");
    assert!(Arc::ptr_eq(held, &entry), "the slot still holds it");
}

/// A published snapshot's classes are charged to the query that builds them; where it has no
/// room for them, the query is answered without them and nothing is published.
///
/// - Input: [`one_large_class`]'s published snapshot read canonically, each budget on a fresh
///   engine (an entry one query published would serve the next); the least budget that
///   answers the query.
/// - Expected: under it the query answers as written (`k1` 1), no entry is kept for its
///   version, and the classes were refused, being an entry per identity beyond what the query
///   holds.
#[test]
fn a_refused_published_build_answers_without_classes_and_publishes_nothing() {
    let canonical = QueryOptions {
        equality_canonical: true,
        ..closed()
    };
    // A fresh engine's published snapshot, and its answers within `limit` bytes.
    let under = |limit: usize| {
        let snapshot = one_large_class().0.snapshot();
        let got = within(&snapshot, &canonical, limit);
        (snapshot, got)
    };
    let high = least(|limit| under(limit).1.is_some());
    let before = refused();
    let (snapshot, got) = under(high);

    let written = answers(
        &snapshot,
        &QueryOptions {
            as_written: true,
            ..canonical.clone()
        },
    );
    assert_eq!(
        written,
        ["<http://example.com/k1> 1"],
        "the fixture's answer"
    );
    assert_eq!(got.as_deref(), Some(&written[..]), "under {high} bytes");
    assert!(!kept_for(&snapshot), "nothing published for its version");
    assert!(
        refused() > before,
        "under the least budget ({high} bytes) the classes were refused"
    );
}

/// The ASK the result cache guard below asks: `ASK { <k1> <p0> ?o }`.
fn ask() -> Query {
    Query::parse(&format!("ASK {{ <{EX}k1> <{EX}p0> ?o }}"), None).unwrap()
}

/// Default options within `limit` bytes with `cache` (none: no result cache).
fn asking(cache: Option<&Arc<crate::ResultCache>>, limit: usize) -> QueryOptions {
    QueryOptions {
        result_cache: cache.cloned(),
        resources: crate::Resources {
            memory: Envelope::new(Some(limit), None),
            ..crate::Resources::default()
        },
        ..QueryOptions::default()
    }
}

/// [`ask`] evaluated on `snapshot` within `limit` bytes with `cache`: its answer, or the
/// refusal's error.
fn ask_within(
    snapshot: &Snapshot,
    cache: Option<&Arc<crate::ResultCache>>,
    limit: usize,
) -> Result<bool, crate::QueryEvaluationError> {
    match crate::evaluate_query(snapshot, &ask(), &asking(cache, limit)) {
        Ok(QueryResults::Boolean(answer)) => Ok(answer),
        Ok(_) => panic!("an ASK answers a boolean"),
        Err(refused) => Err(refused),
    }
}

/// The media type the output cache keys [`ask`]'s written answer by here.
const JSON: &str = "application/sparql-results+json";

/// [`ask`] answered on `snapshot` within `limit` bytes as a store answers it: from the
/// output cache's bytes where it holds them, else written as JSON and, once written whole,
/// offered to it. The bytes, or the write's error.
fn ask_written(
    snapshot: &Snapshot,
    cache: &Arc<crate::ResultCache>,
    limit: usize,
) -> Result<String, crate::WriteResultsError> {
    let (query, options) = (ask(), asking(Some(cache), limit));
    let slot = match crate::cached_output(snapshot, &query, &options, JSON, b"") {
        crate::CachedOutput::Hit(bytes, _) => return Ok(String::from_utf8_lossy(&bytes).into()),
        crate::CachedOutput::Miss(slot) => slot,
        crate::CachedOutput::Off => panic!("a published snapshot's ASK is cached"),
    };
    let mut out = Vec::new();
    let started = std::time::Instant::now();
    match crate::write_results(
        snapshot,
        &query,
        &options,
        crate::ResultsFormat::Json,
        None,
        &mut out,
    ) {
        Some(Ok(())) => {
            slot.offer(out.clone(), None, started.elapsed());
            Ok(String::from_utf8_lossy(&out).into())
        }
        Some(Err(error)) => Err(error),
        None => panic!("an ASK is written as JSON"),
    }
}

/// What the output cache holds of [`ask`]'s answer written as JSON, under the options of a
/// request within `limit` bytes: its bytes, if any.
fn output_held(
    snapshot: &Snapshot,
    cache: &Arc<crate::ResultCache>,
    limit: usize,
) -> Option<String> {
    match crate::cached_output(snapshot, &ask(), &asking(Some(cache), limit), JSON, b"") {
        crate::CachedOutput::Hit(bytes, _) => Some(String::from_utf8_lossy(&bytes).into()),
        _ => None,
    }
}

fn cache() -> Arc<crate::ResultCache> {
    Arc::new(crate::ResultCache::new(1 << 24).admitting_all())
}

/// Spec: a result cache gives a query the answer it would compute; a request its budget
/// refused leaves nothing in it that a later request reads as an answer, neither a part
/// nor an answer's written bytes. (Today the projection's check over the ASK's limited scan
/// catches the refused read before the part is kept: this test holds that, whatever the
/// plan's shape.)
///
/// - Input: [`one_large_class`] (`k1 p0 a` asserted, `a` a class of 20,001 identities), read
///   expanded; [`ask`] with a result cache admitting every part; the least budget under
///   which it answers with a fresh cache (a search), and half that: the expansion's waiting
///   copies don't fit. Asked by evaluation, then as a store answers it (the output cache
///   first); then with ample memory on the same cache, both ways.
/// - Expected: `true` with ample memory and no cache (and plainly: `k1 p0 a` is asserted);
///   under half the least budget both requests are refused for memory, and the output cache
///   holds no answer for the ASK; then with ample memory on that cache the ASK answers
///   `true`, its written answer says `true`, and the output cache holds that answer under the
///   refused request's options too (the budget is no part of its key).
#[test]
fn an_ask_refused_for_memory_leaves_no_false_in_the_result_cache() {
    let (engine, _) = one_large_class();
    let snapshot = engine.snapshot();
    let answer = ask_within(&snapshot, None, AMPLE);
    assert!(
        matches!(answer, Ok(true)),
        "the answer, with ample memory and no cache: {answer:?}"
    );
    let high = least(|limit| matches!(ask_within(&snapshot, Some(&cache()), limit), Ok(true)));
    let low = high / 2;
    let shared = cache();
    let refused = ask_within(&snapshot, Some(&shared), low);
    assert!(
        matches!(refused, Err(crate::QueryEvaluationError::MemoryLimit(_))),
        "under {low} bytes (the least budget is {high}): {refused:?}"
    );
    let written = ask_written(&snapshot, &shared, low);
    assert!(
        matches!(
            written,
            Err(crate::WriteResultsError::Evaluation(
                crate::QueryEvaluationError::MemoryLimit(_)
            ))
        ),
        "written under {low} bytes: {written:?}"
    );
    assert_eq!(
        output_held(&snapshot, &shared, AMPLE),
        None,
        "the output cache after the refused requests"
    );
    let parts = shared.stats();
    let after = ask_within(&snapshot, Some(&shared), AMPLE);
    assert!(
        matches!(after, Ok(true)),
        "the same ASK with ample memory on the cache the refused requests used: {after:?} \
         (its counts after them: {parts:?})"
    );
    let answer = ask_written(&snapshot, &shared, AMPLE).expect("written with ample memory");
    assert!(answer.contains("\"boolean\":true"), "{answer}");
    let held = output_held(&snapshot, &shared, low);
    assert!(
        held.as_deref()
            .is_some_and(|bytes| bytes.contains("\"boolean\":true")),
        "the output cache under the refused request's options: {held:?}"
    );
}
