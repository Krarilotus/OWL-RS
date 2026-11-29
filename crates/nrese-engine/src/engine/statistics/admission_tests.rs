//! Package 3.1's guards: the planner's statistics admit only from published snapshots
//! (published-only admission).
//! An unpublished snapshot (a writer's
//! pending one, `Engine::speculative()`'s, a private one, any view of them) reads what published
//! snapshots kept and computes the rest for itself: no kept set, claim, rebuild thread, load, save,
//! distinct entry, node count or heavy group of the engine's statistics comes from it. And a closed
//! store's statistics neither write nor read the directory a later open owns.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nrese_rdf::{GraphName, Literal, NamedNode, Quad};

use super::*;
use crate::engine::{InferredMask, InferredSubset};
use crate::{EncodedQuad, EncodedTriple, Engine, EngineConfig};

const MODEL: ReadModel = ReadModel::Materialised;

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{local}"))
}

fn config() -> EngineConfig {
    EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    }
}

/// Subjects `s{i}` with predicates `p0` up to `p{i % 3}`, each to the literal `"{i}"`: subject `i`
/// has `1 + i % 3` quads in the default graph, so 300 subjects have 600.
fn add(engine: &Engine, subjects: std::ops::Range<u32>) {
    let mut tx = engine.transaction();
    for i in subjects {
        for p in 0..1 + i % 3 {
            let quad = Quad::new(
                iri(&format!("s{i}")),
                iri(&format!("p{p}")),
                Literal::new_simple_literal(format!("{i}")),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
}

/// The `p0` quad of subject `i`, encoded by `snapshot`.
fn p0_of(snapshot: &Snapshot, i: u32) -> EncodedQuad {
    let subject = iri(&format!("s{i}"));
    let p0 = iri("p0");
    let object = Literal::new_simple_literal(format!("{i}"));
    EncodedQuad::new(
        snapshot.lookup(subject.as_ref().into()).expect("interned"),
        snapshot.lookup(p0.as_ref().into()).expect("interned"),
        snapshot.lookup(object.as_ref().into()).expect("interned"),
        TermId::DEFAULT_GRAPH,
    )
}

fn statistics(engine: &Engine) -> Arc<Statistics> {
    Arc::clone(&engine.inner.shared.statistics)
}

/// Where a durable engine at `dir` saves `MODEL`'s sets.
fn sets_file(dir: &Path) -> PathBuf {
    dir.join("derived")
        .join(format!("{}.index", Statistics::sets_name(MODEL)))
}

/// Nothing of the sets kept, claimed, scanned or being rebuilt.
fn no_sets_admitted(statistics: &Statistics, what: &str) {
    assert!(
        statistics.sets.lock().is_empty(),
        "{what}: no sets kept or loaded"
    );
    assert!(statistics.building.is_idle(), "{what}: no build claimed");
    assert_eq!(statistics.scans(), 0, "{what}: no scan");
}

/// Waits (30 s at most) until `done` holds of `statistics`.
fn until(statistics: &Statistics, what: &str, done: impl Fn(&Statistics) -> bool) {
    let started = Instant::now();
    while !done(statistics) {
        assert!(started.elapsed().as_secs() < 30, "{what}: never happened");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The size `MODEL`'s sets are kept at, if any are.
fn kept_at(statistics: &Statistics) -> Option<u64> {
    statistics.sets.lock().get(&MODEL).map(|sets| sets.at)
}

/// Holds the next build of `statistics` at its first scan: `entered` hears when it got there, and
/// it goes on once `release` sends (or is dropped).
fn hold_next_build(statistics: &Statistics) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    *statistics.hook.lock() = Some(Box::new(move |_: &Build<CharacteristicSets>| {
        let _ = entered_tx.send(());
        let _ = release_rx.recv();
    }));
    (entered, release)
}

/// The unpublished snapshots of `engine`, each made only of existing
/// ids: a writer's `pending_snapshot` and `pending_over` after an insert and a delete, with no
/// change, and after an INSERT–DELETE of one statement; `Engine::speculative()`'s; a private
/// transaction's, from both builders.
fn unpublished(engine: &Engine) -> Vec<(&'static str, Snapshot)> {
    let published = engine.snapshot();
    let (a, b) = (p0_of(&published, 0), p0_of(&published, 1));
    let moved = EncodedQuad::new(a.subject, a.predicate, b.object, a.graph);
    let view = published.with_inferred_subset(InferredSubset::Without(Vec::new()));
    let mut out = Vec::new();

    let mut changed = engine.transaction();
    assert!(changed.insert_encoded(moved), "existing ids only");
    assert!(changed.remove_encoded(b));
    out.push(("writer, changed", changed.pending_snapshot()));
    out.push((
        "writer, changed, over a view",
        changed.pending_over(&view, &[]),
    ));
    drop(changed);

    let unchanged = engine.transaction();
    out.push(("writer, no change", unchanged.pending_snapshot()));
    out.push((
        "writer, no change, over",
        unchanged.pending_over(&view, &[]),
    ));
    drop(unchanged);

    let mut undone = engine.transaction();
    assert!(undone.insert_encoded(moved));
    assert!(undone.remove_encoded(moved));
    out.push(("writer, INSERT then DELETE", undone.pending_snapshot()));
    drop(undone);

    let mut speculative = engine.speculative(Arc::new(Budget::unlimited()));
    assert!(speculative.try_remove_encoded(b).unwrap());
    out.push(("speculative", speculative.pending_snapshot().unwrap()));
    drop(speculative);

    let mut private = engine
        .speculative_over(&published, Arc::new(Budget::unlimited()))
        .unwrap();
    assert!(private.try_remove_encoded(b).unwrap());
    out.push(("private", private.pending_snapshot().unwrap()));
    out.push(("private, over", private.pending_over(&view, &[]).unwrap()));
    for (name, snapshot) in &out {
        assert!(
            snapshot.shared_state().is_none(),
            "{name}: the fixture is unpublished"
        );
    }
    out
}

/// T1: an unpublished snapshot never loads the saved sets into the kept map.
///
/// - Spec: published-only admission; without a token, "no claim, no wait, no load, no scan";
///   with none kept, the planner plans without sets.
/// - Input: a durable store loaded with 300 subjects, its sets prepared and saved, reopened (the
///   file there, nothing kept); every unpublished snapshot of [`unpublished`] asks for the sets.
/// - Expected: each gets none, the engine's statistics keep, claim and scan nothing, the file is
///   unchanged. A published snapshot afterwards gets the saved sets (300 subjects) with no scan.
#[test]
fn an_unpublished_snapshot_loads_no_saved_sets() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = Engine::open(dir.path(), config()).unwrap();
        add(&engine, 0..300);
        engine.prepare_statistics();
    }
    let saved = std::fs::read(sets_file(dir.path())).expect("the sets were saved");
    let engine = Engine::open(dir.path(), config()).unwrap();
    let statistics = statistics(&engine);
    for (name, snapshot) in unpublished(&engine) {
        assert!(
            snapshot.characteristic_sets_in(MODEL).is_none(),
            "{name}: none kept, so none"
        );
        no_sets_admitted(&statistics, name);
    }
    assert_eq!(std::fs::read(sets_file(dir.path())).unwrap(), saved);
    let sets = engine
        .snapshot()
        .characteristic_sets_in(MODEL)
        .expect("a published snapshot reads the saved sets");
    assert_eq!(sets.subjects(), 300);
    assert_eq!(statistics.scans(), 0, "read, not scanned");
}

/// T2: an unpublished snapshot never claims or builds the sets.
///
/// - Spec: as T1.
/// - Input: an in-memory engine with 300 subjects and no sets kept; every unpublished snapshot of
///   [`unpublished`] asks for them.
/// - Expected: none for each, nothing claimed or scanned; a published snapshot then builds them
///   once (300 subjects).
#[test]
fn an_unpublished_snapshot_builds_no_sets() {
    let engine = Engine::new(config()).unwrap();
    add(&engine, 0..300);
    let statistics = statistics(&engine);
    for (name, snapshot) in unpublished(&engine) {
        assert!(
            snapshot.characteristic_sets_in(MODEL).is_none(),
            "{name}: none kept, so none"
        );
        no_sets_admitted(&statistics, name);
    }
    let sets = engine
        .snapshot()
        .characteristic_sets_in(MODEL)
        .expect("built");
    assert_eq!(sets.subjects(), 300);
    assert_eq!(statistics.scans(), 1);
}

/// T3: an unpublished snapshot reads drifted kept sets and starts no rebuild.
///
/// - Spec: without a token, kept sets are read "whether they fit the size or
///   drifted, with no rebuild start".
/// - Input: sets kept at 600 quads (300 subjects); a writer's pending state without 200 of them
///   (a drift by a third); a build claim held, so a rebuild thread, if one starts, waits.
/// - Expected: the pending snapshot gets the kept sets themselves; no rebuild is asked for and
///   nothing is scanned again. Committed, the same drift on a published snapshot does ask for one.
#[test]
fn an_unpublished_snapshot_starts_no_rebuild() {
    let engine = Engine::new(config()).unwrap();
    add(&engine, 0..300);
    let statistics = statistics(&engine);
    let published = engine.snapshot();
    let kept = published.characteristic_sets_in(MODEL).expect("built");
    assert_eq!(kept_at(&statistics), Some(600));
    let held = statistics.claim_anyway(MODEL);
    let mut tx = engine.transaction();
    for i in 0..200 {
        assert!(tx.remove_encoded(p0_of(&published, i)));
    }
    let pending = tx.pending_snapshot();
    let read = pending
        .characteristic_sets_in(MODEL)
        .expect("the kept sets");
    assert!(Arc::ptr_eq(&read, &kept));
    {
        let kept_sets = statistics.sets.lock();
        let sets = kept_sets.get(&MODEL).unwrap();
        assert!(!sets.rebuilding, "no rebuild asked for by a pending read");
        assert_eq!(sets.at, 600);
    }
    assert_eq!(statistics.scans(), 1);
    drop(pending);
    tx.commit().unwrap();
    let drifted = engine
        .snapshot()
        .characteristic_sets_in(MODEL)
        .expect("kept");
    assert!(Arc::ptr_eq(&drifted, &kept));
    assert!(
        statistics.sets.lock().get(&MODEL).unwrap().rebuilding,
        "a published drift asks for one"
    );
    drop(held);
    until(&statistics, "the published rebuild", |s| {
        kept_at(s) == Some(400)
    });
}

/// T4: an unpublished snapshot's distinct count is its own, and a published read
/// afterwards gets the published one.
///
/// - Spec: published-only admission; without a token, distinct is computed "with no insert and no
///   clear"; a kept entry within its quarter answers later published reads.
/// - Input: 300 subjects in 600 quads; a writer's pending state with 100 quads of 100 new
///   subjects `t{k} p0 "0"` (700 quads: within the quarter that keeps an entry, and fewer
///   distinct subjects than quads published). The distinct subjects of every quad, first
///   pending, then published. Insertions, because a pending deletion's values still count in
///   `distinct_in`'s runs (an estimate's slack that predates the slice).
/// - Expected: 400 pending, 300 published (counted by construction); no entry from the pending
///   read.
#[test]
fn an_unpublished_distinct_count_answers_no_published_read() {
    let engine = Engine::new(config()).unwrap();
    add(&engine, 0..300);
    let statistics = statistics(&engine);
    let published = engine.snapshot();
    let pattern = QuadPattern::all();
    let mut tx = engine.transaction();
    for k in 0..100 {
        let quad = Quad::new(
            iri(&format!("t{k}")),
            iri("p0"),
            Literal::new_simple_literal("0"),
            GraphName::DefaultGraph,
        );
        assert!(tx.insert(quad.as_ref()));
    }
    let pending = tx.pending_snapshot();
    assert_eq!(
        pending.distinct_estimate_in(MODEL, &pattern, Permutation::Spog, &|_| true),
        Ok(Some(400))
    );
    assert_eq!(
        published.distinct_estimate_in(MODEL, &pattern, Permutation::Spog, &|_| true),
        Ok(Some(300)),
        "the published read gets its own count"
    );
    assert_eq!(
        statistics.distinct_entries(),
        1,
        "the published entry alone"
    );
}

/// T5: an unpublished snapshot's node counts and heavy groups are computed for it and
/// kept for no one.
///
/// - Spec: published-only admission; without a token, node counts and heavy groups are computed and
///   returned with no push.
/// - Input: a writer's pending state, 30 subjects of one quad each removed. Its node count over
///   every graph, twice; its subjects with more than two quads, twice; then the published ones.
/// - Expected: pending 540 nodes (270 subjects, 270 literals) and 100 heavy subjects (`i % 3 ==
///   2`), each walk its own, nothing kept; published 600 and 100, kept.
#[test]
fn unpublished_node_counts_and_heavy_groups_are_kept_for_no_one() {
    let engine = Engine::new(config()).unwrap();
    add(&engine, 0..300);
    let statistics = statistics(&engine);
    let published = engine.snapshot();
    let mut tx = engine.transaction();
    for i in (0..90).step_by(3) {
        assert!(tx.remove_encoded(p0_of(&published, i)));
    }
    let pending = tx.pending_snapshot();
    let heavy = |snapshot: &Snapshot| {
        snapshot
            .heavy_groups_in(MODEL, &QuadPattern::all(), Permutation::Spog, 2)
            .expect("walkable")
            .len()
    };
    let unlimited = Budget::unlimited();
    for _ in 0..2 {
        assert_eq!(
            pending.node_count_in(MODEL, GraphSelector::Any, &unlimited),
            Ok(Some(540))
        );
        assert_eq!(heavy(&pending), 100);
    }
    assert!(statistics.nodes.lock().is_empty(), "no node count kept");
    assert!(statistics.heavy.lock().is_empty(), "no heavy groups kept");
    assert_eq!(statistics.heavy_walks(), 2, "each pending read walks");
    assert_eq!(
        published.node_count_in(MODEL, GraphSelector::Any, &unlimited),
        Ok(Some(600))
    );
    assert_eq!(heavy(&published), 100);
    assert_eq!(statistics.nodes.lock().len(), 1);
    assert_eq!(statistics.heavy.lock().len(), 1);
    assert_eq!(statistics.heavy_walks(), 3);
    assert_eq!(heavy(&published), 100);
    assert_eq!(statistics.heavy_walks(), 3, "the published walk is kept");
}

/// T6: no view launders an unpublished snapshot into an admission.
///
/// - Spec: published-only admission; 3.0's matrix (no view of an ineligible input has a token).
/// - Input: 300 subjects and two inferred statements of `ex:c`; a writer's pending state, and each
///   view of it: stored, equality, canonical, a reader's budget, the two subsets, kept-only, a
///   mask, an addition, and a chain. Each asks for the sets; the pending state and the views that
///   share its statistics also for a distinct count, a node count and heavy groups.
/// - Expected: no sets for any (none are kept); the engine's statistics keep, claim, scan and
///   count nothing.
#[test]
fn no_view_of_an_unpublished_snapshot_admits() {
    let engine = Engine::new(config()).unwrap();
    add(&engine, 0..300);
    let published = engine.snapshot();
    let mut tx = engine.transaction();
    let c = tx.intern(iri("c").as_ref().into());
    let p0 = p0_of(&published, 0).predicate;
    for object in ["c1", "c2"] {
        let object = tx.intern(Literal::new_simple_literal(object).as_ref().into());
        assert!(tx.insert_inferred(EncodedTriple::new(c, p0, object)));
    }
    tx.commit().unwrap();
    let statistics = statistics(&engine);
    let published = engine.snapshot();
    let mut tx = engine.transaction();
    assert!(tx.remove_encoded(p0_of(&published, 1)));
    let pending = tx.pending_snapshot();
    let all: Vec<EncodedQuad> = pending
        .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
        .collect();
    assert_eq!(all.len(), 2);
    let budget = || Arc::new(Budget::unlimited());
    let mask = InferredMask::hiding(&pending, &all[..1], &budget()).unwrap();
    let shared: Vec<(&str, Snapshot)> = vec![
        ("pending", pending.clone()),
        ("stored", pending.stored()),
        ("equality", pending.with_equality(Some(p0))),
        ("canonical", pending.with_canonical_equality()),
        ("reading within", pending.reading_within(budget()).unwrap()),
    ];
    let own: Vec<(&str, Snapshot)> = vec![
        (
            "subset without",
            pending.with_inferred_subset(InferredSubset::Without(all[..1].to_vec())),
        ),
        (
            "subset only",
            pending.with_inferred_subset(InferredSubset::Only(all[1..].to_vec())),
        ),
        (
            "inferred only",
            pending
                .with_inferred_only(&all[1..], true, &budget())
                .unwrap(),
        ),
        (
            "mask",
            pending
                .with_inferred_mask(&mask, true, &budget())
                .unwrap()
                .unwrap(),
        ),
        (
            "added",
            pending.with_inferred_added(&[p0_of(&published, 1)]),
        ),
        (
            "a chain",
            pending
                .with_inferred_subset(InferredSubset::Without(all[..1].to_vec()))
                .stored()
                .reading_within(budget())
                .unwrap(),
        ),
    ];
    let pattern = QuadPattern {
        predicate: Some(p0),
        ..QuadPattern::all()
    };
    for (name, view) in shared.iter().chain(&own) {
        assert!(
            view.shared_state().is_none(),
            "{name}: the fixture is unpublished"
        );
        assert!(
            view.characteristic_sets_in(MODEL).is_none(),
            "{name}: none kept, so none"
        );
        no_sets_admitted(&statistics, name);
    }
    for (name, view) in &shared {
        let _ = view.distinct_estimate_in(MODEL, &pattern, Permutation::Posg, &|_| true);
        let _ = view.node_count_in(
            ReadModel::Asserted,
            GraphSelector::Any,
            &Budget::unlimited(),
        );
        let _ = view.heavy_groups_in(
            ReadModel::Asserted,
            &QuadPattern::all(),
            Permutation::Spog,
            2,
        );
        assert!(
            statistics.distinct_entries() == 0,
            "{name}: no distinct entry"
        );
        assert!(statistics.nodes.lock().is_empty(), "{name}: no node count");
        assert!(
            statistics.heavy.lock().is_empty(),
            "{name}: no heavy groups"
        );
    }
}

/// T7: a published restriction admits into
/// its own statistics, which have no directory: it neither loads nor saves the engine's file.
///
/// - Spec: "A restricted view's fresh statistics has no derived directory, so
///   it neither saves nor loads the engine's sets files."
/// - Input: a durable store with 300 asserted subjects and one subject `ex:c` with only an
///   inferred statement, its sets prepared and saved (301 subjects), reopened; a published mask
///   that hides `ex:c`'s statement asks for the sets.
/// - Expected: the view has its own: 300 subjects (scanned, not the file's 301). The engine's
///   statistics keep and scan nothing; the file is unchanged; a published snapshot then reads the
///   file's 301.
#[test]
fn a_published_restriction_keeps_its_own_sets_and_no_file() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = Engine::open(dir.path(), config()).unwrap();
        add(&engine, 0..300);
        let mut tx = engine.transaction();
        let c = tx.intern(iri("c").as_ref().into());
        let p = tx.intern(iri("p0").as_ref().into());
        let o = tx.intern(Literal::new_simple_literal("c").as_ref().into());
        assert!(tx.insert_inferred(EncodedTriple::new(c, p, o)));
        tx.commit().unwrap();
        engine.prepare_statistics();
    }
    let saved = std::fs::read(sets_file(dir.path())).expect("the sets were saved");
    let engine = Engine::open(dir.path(), config()).unwrap();
    let statistics = statistics(&engine);
    let published = engine.snapshot();
    let inferred: Vec<EncodedQuad> = published
        .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
        .collect();
    assert_eq!(inferred.len(), 1);
    let budget = Arc::new(Budget::unlimited());
    let mask = InferredMask::hiding(&published, &inferred, &budget).unwrap();
    let view = published
        .with_inferred_mask(&mask, true, &budget)
        .unwrap()
        .unwrap();
    assert!(view.shared_state().is_some(), "a published restriction");
    let own = view.characteristic_sets_in(MODEL).expect("its own, built");
    assert_eq!(
        own.subjects(),
        300,
        "scanned from the view, not read from the file"
    );
    no_sets_admitted(&statistics, "the engine's, beside the view");
    assert_eq!(std::fs::read(sets_file(dir.path())).unwrap(), saved);
    let sets = published.characteristic_sets_in(MODEL).expect("the file's");
    assert_eq!(sets.subjects(), 301);
    assert_eq!(statistics.scans(), 0);
}

/// T8: a rebuild finishes for the snapshot that started it, whatever was
/// published meanwhile.
///
/// - Spec: deferred work "completes for the original authorised
///   snapshot/destination or is discarded", never rekeyed as latest.
/// - Input: sets kept at 600 quads; 300 more subjects committed and a published read of that
///   version (1,200 quads, a drift) starts the rebuild, held at its first scan; that snapshot
///   dropped; 300 more committed; the rebuild released.
/// - Expected: the sets kept are the starting snapshot's: at 1,200 quads, 600 subjects.
#[test]
fn a_rebuild_finishes_for_the_snapshot_that_started_it() {
    let engine = Engine::new(config()).unwrap();
    add(&engine, 0..300);
    let statistics = statistics(&engine);
    engine
        .snapshot()
        .characteristic_sets_in(MODEL)
        .expect("built");
    add(&engine, 300..600);
    let (entered, release) = hold_next_build(&statistics);
    let started = engine.snapshot();
    assert!(
        started.characteristic_sets_in(MODEL).is_some(),
        "the old ones meanwhile"
    );
    entered
        .recv_timeout(Duration::from_secs(30))
        .expect("the rebuild began");
    drop(started);
    add(&engine, 600..900);
    drop(release);
    until(&statistics, "the rebuild", |s| kept_at(s) != Some(600));
    assert_eq!(kept_at(&statistics), Some(1_200));
    let sets = statistics.sets.lock().get(&MODEL).unwrap().sets().unwrap();
    assert_eq!(sets.subjects(), 600);
}

/// T9: a rebuild that outlives its store saves nothing into the directory a later
/// open owns.
///
/// - Spec: "A delayed old save cannot write into a new
///   destination generation".
/// - Input: a durable store with sets saved at 600 quads; 300 more subjects committed and a
///   published read starts a rebuild, held at its first scan; the engine dropped (its `LOCK`
///   released); the store reopened, 100 more subjects committed and its sets prepared (the file
///   now the reopened store's, at 1,399 quads); the old rebuild released and finished (at 1,200).
/// - Expected: the file is still the reopened store's, byte for byte; the old rebuild's sets are
///   kept in its own statistics only.
#[test]
fn a_rebuild_that_outlives_its_store_saves_nothing_into_a_later_open() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    add(&engine, 0..300);
    engine.prepare_statistics();
    add(&engine, 300..600);
    let old = statistics(&engine);
    let (entered, release) = hold_next_build(&old);
    let snapshot = engine.snapshot();
    assert!(snapshot.characteristic_sets_in(MODEL).is_some());
    entered
        .recv_timeout(Duration::from_secs(30))
        .expect("the rebuild began");
    drop(snapshot);
    drop(engine);

    let reopened = Engine::open(dir.path(), config()).unwrap();
    add(&reopened, 600..700);
    reopened.prepare_statistics();
    let theirs = std::fs::read(sets_file(dir.path())).expect("the reopened store's sets");
    drop(release);
    until(&old, "the old rebuild", |s| kept_at(s) == Some(1_200));
    assert_eq!(
        std::fs::read(sets_file(dir.path())).unwrap(),
        theirs,
        "the later open's file, untouched"
    );
}

/// T10: a snapshot that outlives its store neither loads from nor saves into the
/// directory a later open owns.
///
/// - Spec: as T9; no save or load starts after the close.
/// - Input: a durable store with 300 subjects and nothing kept; a published snapshot kept while
///   the engine drops; the store reopened, 100 more subjects committed and its sets prepared (the
///   file the reopened store's, 400 subjects); the kept snapshot asks for the sets.
/// - Expected: it gets its own, built from its 300 subjects; the file is unchanged.
#[test]
fn a_snapshot_that_outlives_its_store_touches_no_later_file() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    add(&engine, 0..300);
    let kept = engine.snapshot();
    drop(engine);

    let reopened = Engine::open(dir.path(), config()).unwrap();
    add(&reopened, 300..400);
    reopened.prepare_statistics();
    let theirs = std::fs::read(sets_file(dir.path())).expect("the reopened store's sets");
    let sets = kept.characteristic_sets_in(MODEL).expect("its own, built");
    assert_eq!(sets.subjects(), 300);
    assert_eq!(
        std::fs::read(sets_file(dir.path())).unwrap(),
        theirs,
        "the later open's file, untouched"
    );
}

/// `s0 owl:sameAs s{i}` for `i` in `identities`, inserted or (`remove`) deleted.
fn equate(engine: &Engine, identities: std::ops::Range<u32>, remove: bool) {
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let mut tx = engine.transaction();
    for i in identities {
        let quad = Quad::new(
            iri("s0"),
            same_as.clone(),
            iri(&format!("s{i}")),
            GraphName::DefaultGraph,
        );
        match remove {
            true => tx.remove(quad.as_ref()),
            false => tx.insert(quad.as_ref()),
        };
    }
    tx.commit().unwrap();
}

/// The sets measure the stored statements they are built over.
///
/// - Spec: a drift rebuild fires once the default graph's stored size moves by more than a
///   quarter; a view read expanded (a class exists) is neither counted nor scanned and has no
///   sets, whatever its copies number; once its last class goes, its first lookup rebuilds,
///   though the stored size fits the size kept before.
/// - Input: 300 subjects (600 quads) and their sets; 20 more subjects (639, a fit); `s0
///   owl:sameAs s{i}` for 49 identities with equality installed (the subjects' copies past a
///   quarter more); the equalities deleted; 160 more subjects (960 quads).
/// - Expected: one scan through the fit; no sets and no scan while the class stands; a second
///   scan once it goes, kept at 639; a third past the quarter.
#[test]
fn the_sets_drift_with_the_stored_size_never_with_a_class() {
    let engine = Engine::new(config()).unwrap();
    let statistics = statistics(&engine);
    add(&engine, 0..300);
    assert!(engine.snapshot().characteristic_sets_in(MODEL).is_some());
    assert_eq!(statistics.scans(), 1);
    add(&engine, 300..320);
    assert!(engine.snapshot().characteristic_sets_in(MODEL).is_some());
    assert_eq!(
        statistics.scans(),
        1,
        "639 quads fit the 600 the sets were built at"
    );
    equate(&engine, 1..50, false);
    let same_as = engine.snapshot().lookup(
        NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs")
            .as_ref()
            .into(),
    );
    engine.transaction().install(same_as, None);
    assert!(
        engine.snapshot().characteristic_sets_in(MODEL).is_none(),
        "a view read expanded has no sets"
    );
    assert_eq!(statistics.scans(), 1, "nor is it scanned");
    equate(&engine, 1..50, true);
    let _ = engine.snapshot().characteristic_sets_in(MODEL);
    until(&statistics, "the rebuild once the class goes", |s| {
        s.scans() == 2 && kept_at(s) == Some(639)
    });
    add(&engine, 320..480);
    let _ = engine.snapshot().characteristic_sets_in(MODEL);
    until(&statistics, "the rebuild past a quarter", |s| {
        s.scans() == 3
    });
}

/// A file a store without classes saved is read and used.
///
/// - Spec: wherever sets exist the saved size is the stored size (without classes the
///   default graph's expanded and stored sizes are one number, and a view read expanded builds
///   and loads none), so the file keeps the layout it was saved in before: its size, then its
///   sets.
/// - Input: a durable store of 300 subjects (600 quads), its sets prepared and saved; the
///   store reopened and its sets asked for.
/// - Expected: the file holds the size 600 first, then its sets; the reopened store reads
///   them (300 subjects) and scans nothing.
#[test]
fn a_file_saved_without_classes_is_read_and_used() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    add(&engine, 0..300);
    engine.prepare_statistics();
    drop(engine);
    let reopened = Engine::open(dir.path(), config()).unwrap();
    let statistics = statistics(&reopened);
    let snapshot = reopened.snapshot();
    let dictionary = snapshot.shared_dictionary().expect("published");
    let derived = dir.path().join("derived");
    let (_, saved) = crate::term::derived::load(&derived, &Statistics::sets_name(MODEL), |n| {
        dictionary.fingerprint(n)
    })
    .expect("the saved file");
    let mut reader = saved.reader();
    assert_eq!(reader.u64(), Some(600), "its size first");
    assert_eq!(reader.u32(), Some(1), "then its sets");
    let sets = snapshot
        .characteristic_sets_in(MODEL)
        .expect("the saved sets");
    assert_eq!(sets.subjects(), 300);
    assert_eq!(statistics.scans(), 0, "read from the file, not built");
}

/// A record of no sets at a stored size, as a file from before the ineligible mark saved one,
/// is built again.
///
/// - Spec: B4: once a view's last class goes, its first lookup rebuilds, though the size kept
///   from before would fit; a record of no sets names the ineligible mark alone, so one at any
///   other size was saved where the view was read expanded.
/// - Input: a durable store of 300 subjects (600 quads), nothing kept; its file written, before
///   any lookup, as a record of size 600 with no sets.
/// - Expected: the lookup scans once and gets sets of 300 subjects.
#[test]
fn a_record_of_no_sets_at_a_size_is_built_again() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    add(&engine, 0..300);
    let statistics = statistics(&engine);
    no_sets_admitted(&statistics, "before the lookup");
    let snapshot = engine.snapshot();
    let covered = snapshot.dictionary_len();
    let fingerprint = snapshot
        .shared_dictionary()
        .and_then(|dictionary| dictionary.fingerprint(covered))
        .expect("published");
    let derived = dir.path().join("derived");
    crate::term::derived::save(
        &derived,
        &Statistics::sets_name(MODEL),
        covered,
        fingerprint,
        |w| {
            w.u64(600)?;
            w.u32(0)
        },
    )
    .unwrap();
    let sets = snapshot.characteristic_sets_in(MODEL).expect("built again");
    assert_eq!(sets.subjects(), 300);
    assert_eq!(statistics.scans(), 1);
}

/// A build decided before an ineligible mark neither installs nor saves its sets over it.
///
/// - Spec: B4, as above: an older snapshot's sets never replace the mark a newer one made.
/// - Input: a durable store with sets saved at 600 quads; 300 more subjects committed and a
///   published read (1,200 quads, a drift) starts the rebuild, held at its first scan; `s0
///   owl:sameAs s{i}` for 49 identities, equality installed and a lookup (the mark); the
///   rebuild released and finished.
/// - Expected: the mark is kept, and the file holds it.
#[test]
fn a_build_from_before_the_mark_leaves_it() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    add(&engine, 0..300);
    engine.prepare_statistics();
    add(&engine, 300..600);
    let statistics = statistics(&engine);
    let (entered, release) = hold_next_build(&statistics);
    assert!(
        engine.snapshot().characteristic_sets_in(MODEL).is_some(),
        "the old ones meanwhile"
    );
    entered
        .recv_timeout(Duration::from_secs(30))
        .expect("the rebuild began");
    equate(&engine, 1..50, false);
    let same_as = engine.snapshot().lookup(
        NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs")
            .as_ref()
            .into(),
    );
    engine.transaction().install(same_as, None);
    assert!(engine.snapshot().characteristic_sets_in(MODEL).is_none());
    assert_eq!(kept_at(&statistics), Some(INELIGIBLE), "the mark");
    drop(release);
    until(&statistics, "the held rebuild", |s| s.building.is_idle());
    assert_eq!(kept_at(&statistics), Some(INELIGIBLE), "the mark stays");
    let snapshot = engine.snapshot();
    let dictionary = snapshot.shared_dictionary().expect("published");
    let (_, saved) = crate::term::derived::load(
        &dir.path().join("derived"),
        &Statistics::sets_name(MODEL),
        |n| dictionary.fingerprint(n),
    )
    .expect("the saved file");
    assert_eq!(saved.reader().u64(), Some(INELIGIBLE), "and its file");
}
