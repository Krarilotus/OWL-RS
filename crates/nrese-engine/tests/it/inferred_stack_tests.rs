//! E6 gate: the inferred stack. Read models, the disjointness rule, and a differential test
//! of both stacks against a two-set model (in memory with compaction, and durable across
//! checkpoints and reopening).

use std::collections::BTreeSet;
use std::sync::OnceLock;

use nrese_engine::{
    Count, EncodedQuad, EncodedTriple, Engine, EngineConfig, GraphSelector, QuadPattern, ReadModel,
    Snapshot, TermId, Transaction, quad::Permutation,
};
use nrese_rdf::NamedNode;

const MODELS: [ReadModel; 3] = [
    ReadModel::Materialised,
    ReadModel::Asserted,
    ReadModel::Inferred,
];

const TERM_COUNT: u64 = 32;

/// Interns `http://example.com/0..32` in order. A fresh dictionary assigns ids
/// deterministically, so every engine prepared this way agrees with [`id`].
fn intern_terms(engine: &Engine) -> Vec<TermId> {
    let tx = engine.transaction();
    (0..TERM_COUNT)
        .map(|n| {
            let iri = NamedNode::new_unchecked(format!("http://example.com/{n}"));
            tx.intern(iri.as_ref().into())
        })
        .collect()
}

fn id(n: u64) -> TermId {
    static IDS: OnceLock<Vec<TermId>> = OnceLock::new();
    IDS.get_or_init(|| intern_terms(&new_engine()))[n as usize]
}

fn new_engine() -> Engine {
    Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .expect("engine")
}

/// An in-memory engine whose dictionary knows the test terms.
fn engine() -> Engine {
    let engine = new_engine();
    assert_eq!(
        intern_terms(&engine),
        (0..TERM_COUNT).map(id).collect::<Vec<_>>()
    );
    engine
}

fn triple(s: u64, p: u64, o: u64) -> EncodedTriple {
    EncodedTriple::new(id(s), id(p), id(o))
}

fn scan(snapshot: &Snapshot, model: ReadModel) -> BTreeSet<EncodedQuad> {
    snapshot
        .quads_for_pattern_in(model, &QuadPattern::all())
        .collect()
}

#[test]
fn equality_reenabled_after_a_disabled_commit_matches_reopening() {
    // Spec: a version's reading expands the current version's classes. Removing
    // a sameAs edge while disabled must split the class after re-enabling, just as
    // reopening does; an older snapshot must retain its original answers.
    let dir = tempfile::tempdir().unwrap();
    let config = EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    };
    let engine = Engine::open(dir.path(), config.clone()).unwrap();
    intern_terms(&engine);
    let (a, b, same_as, p, o) = (id(1), id(2), id(3), id(4), id(5));
    let edge = EncodedTriple::new(a, same_as, b).in_default_graph();
    let fact = EncodedTriple::new(a, p, o).in_default_graph();
    engine.transaction().install(Some(same_as), None);
    let mut tx = engine.transaction();
    tx.insert_encoded(edge);
    tx.insert_encoded(fact);
    tx.commit().unwrap();
    let held = engine.snapshot();
    let before = scan(&held, ReadModel::Materialised);
    assert!(before.contains(&EncodedTriple::new(b, p, o).in_default_graph()));
    engine.transaction().install(None, None);
    let mut tx = engine.transaction();
    tx.remove_encoded(edge);
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    let after = scan(&engine.snapshot(), ReadModel::Materialised);
    assert_eq!(
        after,
        BTreeSet::from([fact]),
        "the removed edge no longer equates a and b"
    );
    assert_eq!(
        scan(&held, ReadModel::Materialised),
        before,
        "held snapshot"
    );
    drop(held);
    drop(engine);
    let reopened = Engine::open(dir.path(), config).unwrap();
    reopened.transaction().install(Some(same_as), None);
    assert_eq!(after, scan(&reopened.snapshot(), ReadModel::Materialised));
}

#[test]
fn a_commit_after_its_own_install_publishes_the_installed_reading() {
    // Spec: a commit given no reading publishes the installed version's, one its own
    // transaction installed under the writer slot included: never its base's older one.
    let engine = engine();
    let same_as = id(3);
    let mut tx = engine.transaction();
    tx.install(Some(same_as), None);
    tx.insert_encoded(triple(1, 4, 5).in_default_graph());
    tx.commit().unwrap();
    assert_eq!(engine.equality(), Some(same_as), "the published reading");
}

#[test]
fn a_rematerialisation_that_changes_no_statement_installs_its_reading() {
    // Spec: a rematerialisation installs its rows with the reading it is given. Rows that
    // differ from the stored ones go in with a new revision, even where the old stack reads
    // as them; the same rows take the reading alone, without one (a store whose reasoning
    // changes only how its stack is read). Over the class `a sameAs b`, `a` representing it:
    // stored compactly and read by `sameAs`, `a p o` stands for `b p o` too.
    let engine = engine();
    let (a, b, same_as, p, o) = (1, 2, 3, 4, 5);
    let compact = [
        triple(a, p, o),
        triple(a, same_as, a),
        triple(b, same_as, a),
    ];
    let expanded = [
        triple(a, p, o),
        triple(b, p, o),
        triple(a, same_as, a),
        triple(a, same_as, b),
        triple(b, same_as, a),
        triple(b, same_as, b),
    ];
    let by_same_as = Some(id(same_as));
    // (the rows, their reading, what a reader reads, whether the rows change)
    let steps: [(&[EncodedTriple], _, &[EncodedTriple], bool); 4] = [
        (&compact, by_same_as, &expanded, true),
        (&expanded, None, &expanded, true),
        (&compact, None, &compact, true),
        (&compact, by_same_as, &expanded, false),
    ];
    let mut revision = engine.snapshot().revision();
    for (step, (rows, reading, reads, changes)) in steps.into_iter().enumerate() {
        let finished = engine
            .rematerialisation()
            .finish_held(rows.to_vec(), reading, None);
        let summary = finished.unwrap().summary();
        let answer = scan(&engine.snapshot(), ReadModel::Materialised);
        let entailed: BTreeSet<_> = reads.iter().map(|t| t.in_default_graph()).collect();
        assert_eq!(answer, entailed, "step {step}: the answer");
        revision += u64::from(changes);
        assert_eq!(summary.revision, revision, "step {step}: the revision");
        assert_eq!(engine.equality(), reading, "step {step}: the reading");
    }
}

#[test]
fn read_models_select_the_stacks() {
    let engine = engine();
    let asserted = triple(1, 2, 3).in_default_graph();
    let inferred = triple(1, 2, 4);
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(asserted));
    assert!(tx.insert_inferred(inferred));
    assert!(!tx.insert_inferred(inferred), "already inferred");
    let summary = tx.commit().expect("commit");
    assert_eq!(
        (summary.inserted, summary.inferred_inserted),
        (1, 1),
        "{summary:?}"
    );

    let snapshot = engine.snapshot();
    let inferred = inferred.in_default_graph();
    assert_eq!(
        scan(&snapshot, ReadModel::Materialised),
        BTreeSet::from([asserted, inferred])
    );
    assert_eq!(
        scan(&snapshot, ReadModel::Asserted),
        BTreeSet::from([asserted])
    );
    assert_eq!(
        scan(&snapshot, ReadModel::Inferred),
        BTreeSet::from([inferred])
    );
    assert_eq!(
        MODELS.map(|model| snapshot.len_in(model)),
        [2, 1, 1],
        "materialised, asserted, inferred"
    );
    assert!(snapshot.contains(&inferred));
    assert!(!snapshot.contains_in(ReadModel::Asserted, &inferred));
    let stats = engine.stats();
    assert_eq!((stats.quads, stats.inferred), (1, 1));
}

#[test]
fn inferred_statements_live_in_the_default_graph_only() {
    let engine = engine();
    let mut tx = engine.transaction();
    tx.insert_inferred(triple(1, 2, 3));
    tx.commit().expect("commit");
    let snapshot = engine.snapshot();
    let in_graph = |graph| QuadPattern {
        graph,
        ..QuadPattern::all()
    };
    let count = |pattern: QuadPattern| snapshot.quads_for_pattern(&pattern).count();
    assert_eq!(
        count(in_graph(GraphSelector::Exact(TermId::DEFAULT_GRAPH))),
        1
    );
    assert_eq!(count(in_graph(GraphSelector::AnyNamed)), 0);
    assert_eq!(count(in_graph(GraphSelector::Exact(id(9)))), 0);
    assert_eq!(snapshot.named_graphs().count(), 0);
}

#[test]
fn asserting_an_inferred_statement_makes_it_explicit() {
    let engine = engine();
    let statement = triple(1, 2, 3);
    let quad = statement.in_default_graph();
    let mut tx = engine.transaction();
    tx.insert_inferred(statement);
    tx.commit().expect("commit");

    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(quad), "newly asserted");
    // Visible once, as asserted, already inside the transaction.
    assert_eq!(tx.quads_for_pattern(&QuadPattern::all()).count(), 1);
    assert_eq!(tx.len_in(ReadModel::Inferred), 0);
    assert!(
        !tx.insert_inferred(statement),
        "asserted statements are never inferred"
    );
    let summary = tx.commit().expect("commit");
    assert_eq!((summary.inserted, summary.inferred_deleted), (1, 1));
    let snapshot = engine.snapshot();
    assert_eq!(
        MODELS.map(|model| snapshot.len_in(model)),
        [1, 1, 0],
        "materialised, asserted, inferred"
    );
}

#[test]
fn asserting_in_a_named_graph_keeps_the_inferred_default_graph_statement() {
    let engine = engine();
    let mut tx = engine.transaction();
    tx.insert_inferred(triple(1, 2, 3));
    let named = EncodedQuad::new(id(1), id(2), id(3), id(9));
    tx.insert_encoded(named);
    tx.commit().expect("commit");
    let snapshot = engine.snapshot();
    assert_eq!(MODELS.map(|model| snapshot.len_in(model)), [2, 1, 1]);
}

#[test]
fn retracting_leaves_inferred_statements_to_the_reasoner() {
    let engine = engine();
    let statement = triple(1, 2, 3);
    let quad = statement.in_default_graph();
    let mut tx = engine.transaction();
    tx.insert_inferred(statement);
    tx.commit().expect("commit");

    // Assert and retract within one transaction: the net change is nothing, so the
    // inferred statement survives.
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(quad));
    assert!(tx.remove_encoded(quad));
    assert!(tx.contains_in(ReadModel::Inferred, &quad));
    let summary = tx.commit().expect("commit");
    assert_eq!(summary.revision, 1, "no net change: {summary:?}");
    assert!(engine.snapshot().contains_in(ReadModel::Inferred, &quad));

    // Retract, infer, then assert again: it ends up asserted and not inferred.
    let mut tx = engine.transaction();
    tx.insert_encoded(triple(5, 5, 5).in_default_graph());
    tx.commit().expect("commit");
    let other = triple(5, 5, 5);
    let mut tx = engine.transaction();
    assert!(tx.remove_encoded(other.in_default_graph()));
    assert!(tx.insert_inferred(other));
    assert!(tx.insert_encoded(other.in_default_graph()));
    assert!(!tx.contains_in(ReadModel::Inferred, &other.in_default_graph()));
    assert_eq!(tx.len_in(ReadModel::Inferred), 1);
    tx.commit().expect("commit");
    let snapshot = engine.snapshot();
    assert!(snapshot.contains_in(ReadModel::Asserted, &other.in_default_graph()));
    assert!(!snapshot.contains_in(ReadModel::Inferred, &other.in_default_graph()));
    assert_eq!(snapshot.len_in(ReadModel::Inferred), 1);
}

#[test]
fn remove_matching_retracts_asserted_statements_only() {
    let engine = engine();
    let mut tx = engine.transaction();
    tx.insert_encoded(triple(1, 2, 3).in_default_graph());
    tx.insert_inferred(triple(1, 2, 4));
    assert_eq!(tx.remove_matching(&QuadPattern::all()).unwrap(), 1);
    tx.commit().expect("commit");
    let snapshot = engine.snapshot();
    assert_eq!(MODELS.map(|model| snapshot.len_in(model)), [1, 0, 1]);
}

// --- Differential test against a two-set model ------------------------------------------

/// `seed` varied by `NRESE_FUZZ_SEED` (a number) for bug hunts over many seeds; without
/// it, the same cases on every run.
fn fuzz(seed: u64) -> u64 {
    let fuzz: u64 = std::env::var("NRESE_FUZZ_SEED")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    seed ^ fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}
/// SplitMix64: tiny, deterministic, good enough for test-case generation.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }
}

/// The reference semantics: two sets; inferred quads are visible while not asserted, and
/// a commit drops the ones that are.
#[derive(Clone, Default, PartialEq, Debug)]
struct Model {
    asserted: BTreeSet<EncodedQuad>,
    inferred: BTreeSet<EncodedQuad>,
}

impl Model {
    fn visible(&self, model: ReadModel) -> BTreeSet<EncodedQuad> {
        let inferred = self.inferred.difference(&self.asserted).copied();
        match model {
            ReadModel::Asserted => self.asserted.clone(),
            ReadModel::Inferred => inferred.collect(),
            ReadModel::Materialised => self.asserted.iter().copied().chain(inferred).collect(),
        }
    }

    fn committed(mut self) -> Self {
        self.inferred = self.visible(ReadModel::Inferred);
        self
    }
}

const TERMS: u64 = 3;
const OPERATIONS: usize = 4;

fn random_quad(rng: &mut Rng) -> EncodedQuad {
    let graph = match rng.below(3) {
        0 => id(20),
        _ => TermId::DEFAULT_GRAPH,
    };
    EncodedQuad::new(
        id(rng.below(TERMS)),
        id(rng.below(TERMS)),
        id(rng.below(TERMS)),
        graph,
    )
}

/// One random operation on both the transaction and the model; return values must agree.
fn random_operation(rng: &mut Rng, tx: &mut Transaction<'_>, model: &mut Model) -> (usize, bool) {
    let quad = random_quad(rng);
    let statement = EncodedTriple::from(quad);
    let inferred_quad = statement.in_default_graph();
    let operation = rng.below(OPERATIONS as u64) as usize;
    let (got, expected) = match operation {
        0 => (tx.insert_encoded(quad), model.asserted.insert(quad)),
        1 => (tx.remove_encoded(quad), model.asserted.remove(&quad)),
        2 => (
            tx.insert_inferred(statement),
            !model.asserted.contains(&inferred_quad)
                && !model.inferred.contains(&inferred_quad)
                && model.inferred.insert(inferred_quad),
        ),
        _ => (
            tx.remove_inferred(statement),
            model.visible(ReadModel::Inferred).contains(&inferred_quad)
                && model.inferred.remove(&inferred_quad),
        ),
    };
    assert_eq!(got, expected, "operation result for {quad:?}");
    (operation, expected)
}

fn patterns() -> Vec<QuadPattern> {
    let choices = |n: u64| [None, Some(id(n))];
    let graphs = [
        GraphSelector::Any,
        GraphSelector::AnyNamed,
        GraphSelector::Exact(TermId::DEFAULT_GRAPH),
        GraphSelector::Exact(id(20)),
    ];
    let mut patterns = Vec::new();
    for subject in choices(0) {
        for predicate in choices(1) {
            for object in choices(2) {
                for graph in graphs {
                    patterns.push(QuadPattern {
                        subject,
                        predicate,
                        object,
                        graph,
                    });
                }
            }
        }
    }
    patterns
}

/// Checks every read model, pattern shape, count and point lookup of a view.
fn assert_view(
    model: &Model,
    len_in: impl Fn(ReadModel) -> u64,
    contains_in: impl Fn(ReadModel, &EncodedQuad) -> bool,
    scan: impl Fn(ReadModel, &QuadPattern) -> Vec<EncodedQuad>,
    context: &str,
) {
    for read_model in MODELS {
        let expected = model.visible(read_model);
        assert_eq!(
            len_in(read_model),
            expected.len() as u64,
            "{context}: len {read_model:?}"
        );
        for pattern in patterns() {
            let mut got = scan(read_model, &pattern);
            let returned = got.len();
            got.sort();
            got.dedup();
            assert_eq!(
                returned,
                got.len(),
                "{context}: duplicates {read_model:?} {pattern:?}"
            );
            let want: Vec<_> = expected
                .iter()
                .filter(|q| pattern.matches(q))
                .copied()
                .collect();
            assert_eq!(got, want, "{context}: {read_model:?} {pattern:?}");
        }
        let mut rng = Rng(fuzz(expected.len() as u64));
        for _ in 0..8 {
            let probe = random_quad(&mut rng);
            assert_eq!(
                contains_in(read_model, &probe),
                expected.contains(&probe),
                "{context}: contains {read_model:?} {probe:?}"
            );
        }
    }
}

fn assert_snapshot(snapshot: &Snapshot, model: &Model, context: &str) {
    assert_view(
        model,
        |m| snapshot.len_in(m),
        |m, q| snapshot.contains_in(m, q),
        |m, p| snapshot.quads_for_pattern_in(m, p).collect(),
        context,
    );
    // XC1: exact counts, and sorted scans merging both stacks, in every permutation the
    // pattern binds a prefix of and every included stack supports.
    for read_model in MODELS {
        let visible = model.visible(read_model);
        for pattern in patterns() {
            let expected: Vec<_> = visible
                .iter()
                .filter(|q| pattern.matches(q))
                .copied()
                .collect();
            assert_eq!(
                snapshot.count_in(read_model, &pattern),
                Count::Exact(expected.len() as u64),
                "{context}: count {read_model:?} {pattern:?}"
            );
            for permutation in Permutation::ALL {
                let Some(scan) = snapshot.scan_sorted_in(read_model, &pattern, permutation) else {
                    continue;
                };
                let got: Vec<_> = scan.collect();
                let mut sorted = expected.clone();
                sorted.sort_by_key(|q| key(permutation, q));
                assert_eq!(
                    got, sorted,
                    "{context}: {read_model:?} {pattern:?} {permutation:?}"
                );
                // A range on the first unbound component keeps exactly the quads whose value
                // there lies in the range, in the same order; the count agrees.
                if pattern.graph == GraphSelector::AnyNamed {
                    continue;
                }
                let bound = |component: usize| match component {
                    0 => pattern.subject.is_some(),
                    1 => pattern.predicate.is_some(),
                    2 => pattern.object.is_some(),
                    _ => matches!(pattern.graph, GraphSelector::Exact(_)),
                };
                let position = permutation
                    .order()
                    .iter()
                    .take_while(|&&c| bound(c))
                    .count();
                if position == 4 {
                    continue;
                }
                // Inside the generated terms (`TERMS`): some quads match, `id(0)` is excluded.
                let (low, high) = (id(1), id(2));
                let in_range: Vec<_> = sorted
                    .iter()
                    .filter(|q| (low..=high).contains(&key(permutation, q)[position]))
                    .copied()
                    .collect();
                let ranged: Vec<_> = snapshot
                    .scan_range_in(read_model, &pattern, permutation, low, high)
                    .expect("same plan as the sorted scan")
                    .collect();
                assert_eq!(
                    ranged, in_range,
                    "{context}: range {read_model:?} {pattern:?} {permutation:?}"
                );
                assert_eq!(
                    snapshot.count_range_in(read_model, &pattern, permutation, low, high),
                    Some(in_range.len() as u64),
                    "{context}: range count {read_model:?} {pattern:?} {permutation:?}"
                );
            }
        }
    }
}

/// A quad's components in `permutation`'s key order, as the public order describes it.
fn key(permutation: Permutation, quad: &EncodedQuad) -> [TermId; 4] {
    let canonical = [quad.subject, quad.predicate, quad.object, quad.graph];
    permutation.order().map(|component| canonical[component])
}

fn assert_transaction(tx: &Transaction<'_>, model: &Model, context: &str) {
    assert_view(
        model,
        |m| tx.len_in(m),
        |m, q| tx.contains_in(m, q),
        |m, p| tx.quads_for_pattern_in(m, p).collect(),
        context,
    );
    // The pending snapshot reads the transaction's changes in its own stacks: its sorted
    // and range scans see the same quads, whichever stacks hold them now.
    assert_snapshot(&tx.pending_snapshot(), model, &format!("{context} pending"));
}

/// Runs `steps` random transactions against `engine`, committing most and aborting some.
fn run_random_transactions(
    engine: &Engine,
    rng: &mut Rng,
    committed: &mut Model,
    steps: u32,
) -> BTreeSet<(usize, bool, bool)> {
    let mut witnessed = BTreeSet::new();
    for step in 0..steps {
        let context = format!("step {step}");
        let mut tx = engine.transaction();
        let mut pending = committed.clone();
        let operations: Vec<_> = (0..=rng.below(6))
            .map(|_| random_operation(rng, &mut tx, &mut pending))
            .collect();
        assert_transaction(&tx, &pending, &context);
        let abort = rng.below(5) == 0;
        if abort {
            drop(tx); // abort
        } else {
            tx.commit().expect("commit");
            *committed = pending.committed();
        }
        assert_snapshot(&engine.snapshot(), committed, &context);
        witnessed.extend(
            operations
                .into_iter()
                .map(|(kind, changed)| (kind, changed, abort)),
        );
    }
    witnessed
}

/// By default (tier unset or `landing`, with no seed or count), this test replays committed and aborted edits of both stacks. With `NRESE_CHECK_TIER=nightly`, `NRESE_FUZZ_SEED` or `NRESE_FUZZ_CASES`, it draws 25 seeds.
#[test]
fn both_stacks_match_the_model_with_compaction() {
    let pinned = !crate::support::nightly()
        && std::env::var_os("NRESE_FUZZ_CASES").is_none()
        && std::env::var_os("NRESE_FUZZ_SEED").is_none();
    let mut kinds = BTreeSet::new();
    let seeds = if pinned { 8 } else { 25 };
    for seed in (0..seeds).filter(|seed| !pinned || [0, 2, 4, 7].contains(seed)) {
        let engine = engine(); // inline compaction after every commit
        let mut rng = Rng(fuzz(seed));
        let mut committed = Model::default();
        kinds.extend(run_random_transactions(
            &engine,
            &mut rng,
            &mut committed,
            40,
        ));
    }
    if pinned {
        assert_eq!(kinds.len(), OPERATIONS * 4, "witnessed edits: {kinds:?}");
    }
}

#[test]
fn both_stacks_survive_checkpoints_and_reopening() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    };
    let mut rng = Rng(fuzz(99));
    let mut committed = Model::default();
    for round in 0..6 {
        let engine = Engine::open(dir.path(), config.clone()).expect("open");
        assert_eq!(
            intern_terms(&engine),
            (0..TERM_COUNT).map(id).collect::<Vec<_>>()
        );
        assert_snapshot(&engine.snapshot(), &committed, &format!("reopen {round}"));
        run_random_transactions(&engine, &mut rng, &mut committed, 15);
        if round % 2 == 1 {
            engine.checkpoint().expect("checkpoint");
        }
    }
}

/// A snapshot restricted to a subset of its inferred statements reads that subset alone,
/// in every read path, whichever side of the split names it; the whole snapshot is
/// unchanged.
#[test]
fn inferred_subsets_restrict_every_read() {
    use nrese_engine::InferredSubset;
    let engine = engine();
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(triple(1, 2, 3).in_default_graph()));
    let inferred: Vec<EncodedQuad> = (4..10)
        .map(|o| triple(1, 2, o).in_default_graph())
        .collect();
    for quad in &inferred {
        assert!(tx.insert_inferred(EncodedTriple::new(
            quad.subject,
            quad.predicate,
            quad.object
        )));
    }
    tx.commit().expect("commit");
    let whole = engine.snapshot();
    let (kept, hidden) = inferred.split_at(2);
    for subset in [
        InferredSubset::Only(kept.to_vec()),
        InferredSubset::Without(hidden.to_vec()),
    ] {
        let restricted = whole.with_inferred_subset(subset);
        let expected: BTreeSet<EncodedQuad> = kept.iter().copied().collect();
        assert_eq!(scan(&restricted, ReadModel::Inferred), expected);
        assert_eq!(restricted.len_in(ReadModel::Inferred), 2);
        let pattern = QuadPattern {
            subject: Some(id(1)),
            ..QuadPattern::all()
        };
        assert_eq!(
            restricted.count_in(ReadModel::Materialised, &pattern),
            Count::Exact(3)
        );
        let sorted: Vec<EncodedQuad> = restricted
            .scan_sorted_in(ReadModel::Materialised, &pattern, Permutation::Spog)
            .expect("sorted scan")
            .collect();
        assert_eq!(sorted.len(), 3);
        assert!(!restricted.contains_in(ReadModel::Materialised, &hidden[0]));
        assert!(restricted.contains_in(ReadModel::Materialised, &kept[0]));
        assert_eq!(restricted.revision(), whole.revision());
    }
    assert_eq!(whole.len_in(ReadModel::Inferred), 6);
}

/// A snapshot with statements added to its inferred stack reads them in every read path,
/// counts and sorted scans included; the whole snapshot is unchanged.
#[test]
fn inferred_additions_are_read_by_that_snapshot_alone() {
    let engine = engine();
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(triple(1, 2, 3).in_default_graph()));
    assert!(tx.insert_inferred(EncodedTriple::new(id(1), id(2), id(4))));
    tx.commit().expect("commit");
    let whole = engine.snapshot();
    let added: Vec<EncodedQuad> = (5..8).map(|o| triple(1, 2, o).in_default_graph()).collect();
    let extended = whole.with_inferred_added(&added);
    assert_eq!(extended.len_in(ReadModel::Inferred), 4);
    let pattern = QuadPattern {
        subject: Some(id(1)),
        ..QuadPattern::all()
    };
    assert_eq!(
        extended.count_in(ReadModel::Materialised, &pattern),
        Count::Exact(5)
    );
    let sorted: Vec<EncodedQuad> = extended
        .scan_sorted_in(ReadModel::Materialised, &pattern, Permutation::Spog)
        .expect("sorted scan")
        .collect();
    assert_eq!(sorted.len(), 5);
    assert!(extended.contains_in(ReadModel::Materialised, &added[0]));
    assert!(!whole.contains_in(ReadModel::Materialised, &added[0]));
    assert_eq!(whole.len_in(ReadModel::Inferred), 1);
    assert_eq!(extended.revision(), whole.revision());
}

/// A mask of hidden inferred statements carried across a commit by a run per change:
/// reads see exactly the statements neither hidden nor gone, counts included. What the
/// masks and views make stays charged until the last of them lets it go.
#[test]
fn inferred_masks_stack_across_commits() {
    use nrese_engine::InferredMask;
    let budget = std::sync::Arc::new(nrese_exec::Budget::unlimited());
    let engine = engine();
    let quad = |o: u64| triple(1, 2, o).in_default_graph();
    let infer = |tx: &mut Transaction<'_>, o: u64| {
        let q = quad(o);
        assert!(tx.insert_inferred(EncodedTriple::new(q.subject, q.predicate, q.object)));
    };
    let mut tx = engine.transaction();
    for o in 4..10 {
        infer(&mut tx, o);
    }
    tx.commit().expect("commit");
    let first = engine.snapshot();
    // Hide 6, 7, 8.
    let first_mask = InferredMask::hiding(&first, &[quad(6), quad(7), quad(8)], &budget).unwrap();
    let view = first
        .with_inferred_mask(&first_mask, true, &budget)
        .unwrap()
        .expect("same layout");
    let seen = |view: &Snapshot| -> Vec<u64> {
        scan(view, ReadModel::Inferred)
            .into_iter()
            .map(|q| (0..TERM_COUNT).find(|&n| id(n) == q.object).unwrap())
            .collect()
    };
    assert_eq!(seen(&view), [4, 5, 9]);
    assert_eq!(view.len_in(ReadModel::Inferred), 3);
    // A commit removes 7 (hidden) and 4 (shown) and adds 10 and 11.
    let mut tx = engine.transaction();
    for o in [7, 4] {
        let q = quad(o);
        assert!(tx.remove_inferred(EncodedTriple::new(q.subject, q.predicate, q.object)));
    }
    infer(&mut tx, 10);
    infer(&mut tx, 11);
    tx.commit().expect("commit");
    let second = engine.snapshot();
    // Now hidden: 6 still, 11 newly; 8 shown again; 7 gone.
    let mask = first_mask
        .changed(&second, &[quad(11)], &[quad(8), quad(7)], &budget)
        .unwrap();
    assert_eq!(mask.runs(), 2);
    drop((first_mask, view));
    let view = second
        .with_inferred_mask(&mask, true, &budget)
        .unwrap()
        .expect("same layout");
    assert_eq!(seen(&view), [5, 8, 9, 10]);
    assert_eq!(view.len_in(ReadModel::Inferred), 4);
    let pattern = QuadPattern {
        subject: Some(id(1)),
        ..QuadPattern::all()
    };
    assert_eq!(
        view.count_in(ReadModel::Inferred, &pattern),
        Count::Exact(4)
    );
    assert!(!view.contains_in(ReadModel::Materialised, &quad(6)));
    assert!(!view.contains_in(ReadModel::Materialised, &quad(7)));
    assert!(view.contains_in(ReadModel::Materialised, &quad(8)));
    let sorted: Vec<EncodedQuad> = view
        .scan_sorted_in(ReadModel::Inferred, &pattern, Permutation::Spog)
        .expect("sorted scan")
        .collect();
    assert_eq!(sorted.len(), 4);
    // The first run is the second mask's too: still charged, as the view over it is.
    assert!(budget.used() > mask.charged());
    drop(mask);
    assert!(budget.used() > 0);
    drop(view);
    assert_eq!(budget.used(), 0);
}

/// A canonical view is an exact delta over the asserted stack (`index/run.rs`): a
/// named-graph statement it renames onto one that is asserted too is one statement, which
/// every read counts once, while the stored snapshot keeps both (review B-201: the renamed
/// statement was inserted again, so counts, the length and group counts found two where a
/// scan found one).
#[test]
fn a_canonical_view_counts_a_statement_renamed_onto_an_asserted_one_once() {
    let engine = engine();
    let (rep, alias, same_as, p, o, g) = (id(1), id(2), id(3), id(4), id(5), id(10));
    let mut tx = engine.transaction();
    // The class's statements in the default graph: the alias's marker, and the
    // representative's own `sameAs`, which canonical reads give once and expanding reads
    // give for every pair of identities.
    assert!(tx.insert_inferred(EncodedTriple::new(alias, same_as, rep)));
    assert!(tx.insert_inferred(EncodedTriple::new(rep, same_as, rep)));
    for subject in [alias, rep] {
        assert!(tx.insert_encoded(EncodedQuad::new(subject, p, o, g)));
    }
    tx.commit().expect("commit");
    engine.transaction().install(Some(same_as), None);
    let stored = engine.snapshot();
    let canonical = stored.with_canonical_equality();
    let in_g = QuadPattern::in_graph(g);
    let named = QuadPattern {
        graph: GraphSelector::AnyNamed,
        ..QuadPattern::all()
    };
    // Canonical reads are those with inferred statements (asserted ones read as stored).
    let model = ReadModel::Materialised;
    let read: Vec<_> = canonical.quads_for_pattern_in(model, &in_g).collect();
    assert_eq!(read, [EncodedQuad::new(rep, p, o, g)]);
    assert_eq!(
        canonical.count_in(model, &in_g),
        Count::Exact(1),
        "count in the graph"
    );
    assert_eq!(
        canonical.count_in(model, &named),
        Count::Exact(1),
        "named graphs"
    );
    // What canonical reads see: the named statement and `rep sameAs rep`, nothing expanded;
    // the inferred `alias sameAs rep` is held but not visible, so the length, which counts
    // what the stacks hold, is one more (PR #65; PR #70).
    let all = QuadPattern::all();
    assert_eq!(
        canonical.quads_for_pattern_in(model, &all).count(),
        2,
        "scan"
    );
    assert_eq!(canonical.count_in(model, &all), Count::Exact(2), "count");
    assert_eq!(canonical.len_in(model), 3, "held");
    // Expanding reads see more than is held: both named statements and `sameAs` between
    // every pair of the two identities, of the four held.
    assert_eq!(
        stored.count_in(model, &all),
        Count::Exact(6),
        "expanded count"
    );
    assert_eq!(stored.len_in(model), 4, "held, expanding");
    let budget = nrese_exec::Budget::unlimited();
    assert_eq!(
        canonical
            .group_counts_in(model, &in_g, Permutation::Gspo, &budget)
            .expect("an unlimited budget")
            .map(|groups| groups.to_vec()),
        Some(vec![(rep, 1)]),
        "subjects counted"
    );
    assert_eq!(stored.count_in(model, &in_g), Count::Exact(2), "stored");
    assert_eq!(stored.quads_for_pattern_in(model, &in_g).count(), 2);
}

/// Spec: a graph step (`ProbeCursor::seek_graph`) on a canonical view reads its pattern's
/// constants by their representatives, as every canonical read does. With the class
/// `alias → rep` and `(rep, p, o)` asserted in `g`, the step for `(alias, p, o)` finds the
/// statement in `g`.
#[test]
fn a_graph_seek_on_a_canonical_view_reads_constants_by_their_representatives() {
    use nrese_engine::Seek::Found;
    let engine = engine();
    let (rep, alias, same_as, p, o, g) = (id(1), id(2), id(3), id(4), id(5), id(10));
    let mut tx = engine.transaction();
    assert!(tx.insert_inferred(EncodedTriple::new(alias, same_as, rep)));
    assert!(tx.insert_inferred(EncodedTriple::new(rep, same_as, rep)));
    assert!(tx.insert_encoded(EncodedQuad::new(rep, p, o, g)));
    tx.commit().expect("commit");
    engine.transaction().install(Some(same_as), None);
    let canonical = engine.snapshot().with_canonical_equality();
    let in_g = QuadPattern {
        subject: Some(alias),
        predicate: Some(p),
        object: Some(o),
        graph: GraphSelector::Exact(g),
    };
    let mut cursor = canonical.probe_cursor(ReadModel::Materialised);
    assert_eq!(cursor.seek_graph(&in_g), Found, "in g");
}

/// Spec: a graph step on reads that expand equality classes is answered as found or
/// missing (`ProbeCursor::seek_graph`, as `exists` answers). With the class `alias → rep`
/// and `(rep, p, o)` inferred in the default graph: `(alias, p, o)` at the default graph is
/// found, `(alias, q, o)` missing, and the default graph alone found.
#[test]
fn a_graph_seek_on_expanding_reads_is_found_or_missing() {
    use nrese_engine::Seek::{Found, Missing};
    let engine = engine();
    let (rep, alias, same_as, p, o, q) = (id(1), id(2), id(3), id(4), id(5), id(6));
    let mut tx = engine.transaction();
    assert!(tx.insert_inferred(EncodedTriple::new(alias, same_as, rep)));
    assert!(tx.insert_inferred(EncodedTriple::new(rep, same_as, rep)));
    assert!(tx.insert_inferred(EncodedTriple::new(rep, p, o)));
    tx.commit().expect("commit");
    engine.transaction().install(Some(same_as), None);
    let stored = engine.snapshot();
    let d = GraphSelector::Exact(TermId::DEFAULT_GRAPH);
    let statement = |predicate| QuadPattern {
        subject: Some(alias),
        predicate: Some(predicate),
        object: Some(o),
        graph: d,
    };
    let mut cursor = stored.probe_cursor(ReadModel::Materialised);
    assert_eq!(cursor.seek_graph(&statement(p)), Found, "(alias, p, o)");
    assert_eq!(cursor.seek_graph(&statement(q)), Missing, "(alias, q, o)");
    let graph_alone = QuadPattern {
        graph: d,
        ..QuadPattern::all()
    };
    assert_eq!(cursor.seek_graph(&graph_alone), Found, "the default graph");
}

/// A snapshot is empty when reads see nothing, even where its stacks hold quads equality
/// hides: a subset holding only an alias's marker reads as empty, expanded or canonical
/// (PR #70: `is_empty` answered from the held length).
#[test]
fn equality_subset_emptiness_agrees_with_reads() {
    let engine = engine();
    let (rep, alias, same_as) = (id(1), id(2), id(3));
    let mut tx = engine.transaction();
    assert!(tx.insert_inferred(EncodedTriple::new(rep, same_as, rep)));
    assert!(tx.insert_inferred(EncodedTriple::new(alias, same_as, rep)));
    tx.commit().expect("commit");
    engine.transaction().install(Some(same_as), None);
    let marker = EncodedTriple::new(alias, same_as, rep).in_default_graph();
    let subset = engine
        .snapshot()
        .with_inferred_subset(nrese_engine::InferredSubset::Only(vec![marker]));
    let (all, model) = (QuadPattern::all(), ReadModel::Materialised);
    for (name, view) in [
        ("expanding", subset.clone()),
        ("canonical", subset.with_canonical_equality()),
    ] {
        assert_eq!(view.len_in(model), 1, "{name}: held");
        assert_eq!(view.quads_for_pattern_in(model, &all).count(), 0, "{name}");
        assert_eq!(view.count_in(model, &all), Count::Exact(0), "{name}");
        assert!(view.is_empty(), "{name}");
    }
    assert!(!engine.snapshot().is_empty(), "the whole class reads");
}

/// Whether a read under equality finds a first quad makes none of a class's copies: over a
/// class of 301 identities, a snapshot reading within 256 KiB isn't empty and refused
/// nothing (PR #70: existence reserved every copy of `rep sameAs rep` first, so the
/// read was refused and the snapshot looked empty).
#[test]
fn emptiness_under_equality_makes_no_copies() {
    let engine = engine();
    let mut tx = engine.transaction();
    let terms: Vec<TermId> = (0..=301)
        .map(|n| {
            let iri = NamedNode::new_unchecked(format!("http://example.com/class/{n}"));
            tx.intern(iri.as_ref().into())
        })
        .collect();
    let (same_as, rep, aliases) = (terms[0], terms[1], &terms[2..]);
    assert!(tx.insert_inferred(EncodedTriple::new(rep, same_as, rep)));
    for &alias in aliases {
        assert!(tx.insert_inferred(EncodedTriple::new(alias, same_as, rep)));
    }
    tx.commit().expect("commit");
    engine.transaction().install(Some(same_as), None);
    let view = engine
        .snapshot()
        .reading_within(std::sync::Arc::new(nrese_exec::Budget::new(256 << 10)))
        .expect("a reader's budget");
    assert!(view.exists_in(ReadModel::Materialised, &QuadPattern::all()));
    // Inferred reads show a copy only where it isn't asserted, so they look at the copies:
    // the first shown one answers.
    assert!(view.exists_in(ReadModel::Inferred, &QuadPattern::all()));
    assert!(!view.is_empty());
    assert!(view.read_refused().is_none(), "nothing refused");
}

/// Spec: a part of a column read holds the rows from its start to its end: none where the end lies
/// before the start, and nothing is charged for it.
#[test]
fn a_part_that_ends_before_it_starts_is_empty() {
    let engine = engine();
    let mut tx = engine.transaction();
    for o in 5..8 {
        assert!(tx.insert_encoded(triple(1, 4, o).in_default_graph()));
    }
    tx.commit().expect("commit");
    let budget = nrese_exec::Budget::unlimited();
    let snapshot = engine.snapshot();
    let part = snapshot.scan_columns_in(
        ReadModel::Asserted,
        &QuadPattern::all(),
        Permutation::Spog,
        &[2],
        std::ops::Range { start: 2, end: 1 },
        &budget,
        nrese_exec::NEVER_CANCELLED,
    );
    let columns = part.expect("an unlimited budget").expect("one run");
    assert_eq!((columns.columns(), budget.used()), (&[vec![]][..], 0));
}

/// Columns of both stacks, merged, come in the order [`Snapshot::scan_sorted_in`] yields
/// their quads, or not at all (the caller then reads quads): merged on the projected
/// columns alone, rows whose order an unprojected column decides came out by the
/// projected ones (review B-202). A projection that holds every varying column up to its
/// last keeps the column read, through both entry points.
#[test]
fn merged_columns_keep_the_scan_order_or_are_refused() {
    let engine = engine();
    let (s1, s2, p, o1, o100) = (id(1), id(2), id(4), id(5), id(9));
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(EncodedTriple::new(s1, p, o100).in_default_graph()));
    assert!(tx.insert_inferred(EncodedTriple::new(s2, p, o1)));
    tx.commit().expect("commit");
    let snapshot = engine.snapshot();
    let model = ReadModel::Materialised;
    let all = QuadPattern::all();
    // In subject order the objects are o100, o1: the subject, not projected, decides.
    let scanned: Vec<u64> = snapshot
        .scan_sorted_in(model, &all, Permutation::Spog)
        .expect("sorted scan")
        .map(|q| q.object.raw())
        .collect();
    assert_eq!(scanned, [o100.raw(), o1.raw()]);
    use nrese_exec::NEVER_CANCELLED;
    let budget = nrese_exec::Budget::unlimited();
    fn columns(
        scanned: Result<Option<nrese_engine::ScanColumns<'_>>, nrese_exec::PartStop>,
    ) -> Option<Vec<Vec<u64>>> {
        scanned
            .expect("an unlimited budget")
            .map(|columns| columns.into_parts().0)
    }
    let all_columns = columns(snapshot.scan_columns_in(
        model,
        &all,
        Permutation::Spog,
        &[2],
        0..usize::MAX,
        &budget,
        NEVER_CANCELLED,
    ));
    assert!(
        all_columns.as_ref().is_none_or(|c| c[0] == scanned),
        "columns {all_columns:?}, scan {scanned:?}"
    );
    let ranged = range_columns(&snapshot, model, &all, Permutation::Spog, (s1, s2), &[2]);
    assert!(
        ranged.as_ref().is_none_or(|c| c[0] == scanned),
        "range columns {ranged:?}, scan {scanned:?}"
    );
    // The predicate bound, the object is the first varying column: merged on it.
    let by_predicate = QuadPattern {
        predicate: Some(p),
        ..QuadPattern::all()
    };
    let in_order = vec![vec![o1.raw(), o100.raw()]];
    // Two stacks have matches: the whole is merged, a part refused.
    for (rows, expected) in [(0..usize::MAX, Some(in_order.clone())), (0..1, None)] {
        let read = snapshot.scan_columns_in(
            model,
            &by_predicate,
            Permutation::Posg,
            &[2],
            rows,
            &budget,
            NEVER_CANCELLED,
        );
        assert_eq!(columns(read), expected);
    }
    assert_eq!(
        range_columns(
            &snapshot,
            model,
            &by_predicate,
            Permutation::Posg,
            (o1, o100),
            &[2]
        ),
        Some(in_order)
    );
}

/// `components` of `pattern`'s matches in the range, by column; `None` where that can't answer,
/// and then nothing was written.
fn range_columns(
    snapshot: &Snapshot,
    model: ReadModel,
    pattern: &QuadPattern,
    order: Permutation,
    (low, high): (TermId, TermId),
    components: &[usize],
) -> Option<Vec<Vec<u64>>> {
    let budget = nrese_exec::Budget::unlimited();
    let mut columns: Vec<nrese_exec::ChargedVec<u64, &nrese_exec::Budget>> = components
        .iter()
        .map(|_| nrese_exec::ChargedVec::new(&budget))
        .collect();
    let stop = nrese_exec::NEVER_CANCELLED;
    let table = &mut columns;
    let written = snapshot
        .scan_range_columns_into(
            model,
            pattern,
            order,
            low,
            high,
            components,
            move |rows| table.iter_mut().map(|column| column.room(rows)).collect(),
            stop,
        )
        .expect("an unlimited budget");
    let columns: Vec<Vec<u64>> = columns.iter().map(|column| column.to_vec()).collect();
    assert!(written || columns.iter().all(Vec::is_empty));
    written.then_some(columns)
}

/// Reads `components` of `pattern` by column and asserts that they are the sorted scan's, row by
/// row; the rows read, or `None` where the read declines.
fn columns_as_scanned(
    snapshot: &Snapshot,
    model: ReadModel,
    pattern: &QuadPattern,
    order: Permutation,
    components: &[usize],
) -> Option<usize> {
    let budget = nrese_exec::Budget::unlimited();
    let stop = nrese_exec::NEVER_CANCELLED;
    let whole = 0..usize::MAX;
    let columns = snapshot
        .scan_columns_in(model, pattern, order, components, whole, &budget, stop)
        .expect("an unlimited budget")?;
    let scan = snapshot.scan_sorted_in(model, pattern, order);
    let rows: Vec<_> = scan.expect("sorted").map(|q| q.components()).collect();
    assert_eq!(columns.columns().len(), components.len(), "columns read");
    for (column, &c) in columns.columns().iter().zip(components) {
        let scanned: Vec<u64> = rows.iter().map(|row| row[c]).collect();
        assert!(
            *column == scanned,
            "component {c} of {model:?} {pattern:?} in {order:?}"
        );
    }
    Some(rows.len())
}

/// Spec: the rows of a column read, the whole or a part, are those of the sorted scan in its order,
/// also where later commits deleted all matches of one stack.
///
/// - Input: eight random histories of both stacks, each commit a run of its own that is never
///   merged, every fifth deleting all asserted statements of one predicate; after each, every read
///   model and pattern shape in two orders, whole and in parts that begin inside the rows, end
///   behind them, and begin behind them.
/// - Expected: the scan's rows, or no answer where runs or stacks have to be merged. All of these
///   cases occur.
#[test]
fn a_column_read_of_random_stacks_has_the_rows_of_the_scan() {
    let (mut wholes, mut parts, mut merged, mut emptied) = (0, 0, 0, 0);
    for seed in 0..8 {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            compaction: nrese_engine::CompactionPolicy {
                fanout: 0,
                ..nrese_engine::CompactionPolicy::default()
            },
            ..EngineConfig::default()
        })
        .expect("engine");
        intern_terms(&engine);
        let (mut rng, mut model) = (Rng(fuzz(seed)), Model::default());
        let mut matched = BTreeSet::new();
        for step in 0..10 {
            let mut tx = engine.transaction();
            for _ in 0..4 {
                random_operation(&mut rng, &mut tx, &mut model);
            }
            if step % 5 == 4 {
                for quad in model.asserted.clone() {
                    if quad.predicate == id(1) {
                        assert!(tx.remove_encoded(quad) && model.asserted.remove(&quad));
                    }
                }
            }
            tx.commit().expect("commit");
            model = model.committed();
            let snapshot = engine.snapshot();
            let budget = nrese_exec::Budget::unlimited();
            for (at, read_model) in MODELS.into_iter().enumerate() {
                for (shape, pattern) in patterns().iter().enumerate() {
                    for order in [Permutation::Spog, Permutation::Posg] {
                        let Some(scan) = snapshot.scan_sorted_in(read_model, pattern, order) else {
                            continue;
                        };
                        let rows: Vec<[u64; 4]> = scan.map(|quad| quad.components()).collect();
                        if rows.is_empty() {
                            emptied += usize::from(matched.contains(&(at, shape)));
                        } else {
                            matched.insert((at, shape));
                        }
                        for part in [0..usize::MAX, 0..1, 1..3, 2..100, 100..200] {
                            let context = format!(
                                "seed {seed} step {step}: {part:?} of {read_model:?} {pattern:?} {order:?}"
                            );
                            let read = snapshot.scan_columns_in(
                                read_model,
                                pattern,
                                order,
                                &[0, 1, 2, 3],
                                part.clone(),
                                &budget,
                                nrese_exec::NEVER_CANCELLED,
                            );
                            let Some(columns) = read.expect("an unlimited budget") else {
                                merged += 1;
                                continue;
                            };
                            let columns = columns.columns();
                            let got: Vec<[u64; 4]> = (0..columns[0].len())
                                .map(|row| [0, 1, 2, 3].map(|c: usize| columns[c][row]))
                                .collect();
                            let end = part.end.min(rows.len());
                            assert_eq!(got, rows[part.start.min(end)..end], "{context}");
                            match part.end {
                                usize::MAX => wholes += 1,
                                _ => parts += 1,
                            }
                        }
                    }
                }
            }
        }
    }
    let seen = [wholes, parts, merged, emptied];
    assert!(
        seen.iter().all(|&n| n > 50),
        "wholes, parts, merged, emptied: {seen:?}"
    );
}

/// Spec: two stacks read by column come in the order of the sorted scan, however many rows in
/// turn one of them gives; where rows of both share their first component, by the next; and
/// where they are equal in all that is read, every one of them is there.
///
/// - Input: 9,000 statements, two a subject, each in one stack: in turn row by row; in turns of
///   1,023, 1,024 and 1,025; the first half in one, the rest in the other; every thousandth
///   alone in one. And each with the stacks exchanged.
/// - Expected: the scan's rows, read by column: whole in two orders; the objects alone, of
///   which there are two, each 4,500 times; and the subjects from the 51st to the 4,000th, a
///   range that starts and ends inside a block of the index.
#[test]
fn columns_of_two_large_stacks_come_in_the_order_of_the_scan() {
    const ROWS: usize = 9_000;
    let turns: [fn(usize) -> bool; 6] = [
        |n| n.is_multiple_of(2),
        |n| (n / 1_023).is_multiple_of(2),
        |n| (n / 1_024).is_multiple_of(2),
        |n| (n / 1_025).is_multiple_of(2),
        |n| n < ROWS / 2,
        |n| n.is_multiple_of(1_000),
    ];
    for (turn, asserted) in turns.into_iter().enumerate() {
        for exchanged in [false, true] {
            let engine = new_engine();
            let mut tx = engine.transaction();
            let ids: Vec<TermId> = (0..ROWS / 2)
                .map(|n| tx.intern(NamedNode::new_unchecked(format!("urn:{n}")).as_ref().into()))
                .collect();
            for n in 0..ROWS {
                let one = EncodedTriple::new(ids[n / 2], ids[0], ids[n % 2]);
                assert!(match asserted(n) != exchanged {
                    true => tx.insert_encoded(one.in_default_graph()),
                    false => tx.insert_inferred(one),
                });
            }
            tx.commit().expect("commit");
            let snapshot = engine.snapshot();
            let by_predicate = QuadPattern {
                predicate: Some(ids[0]),
                ..QuadPattern::all()
            };
            let (all, whole) = (QuadPattern::all(), &[0, 1, 2, 3][..]);
            for (pattern, order, components) in [
                (all, Permutation::Spog, whole),
                (all, Permutation::Posg, whole),
                (by_predicate, Permutation::Posg, &[2][..]),
            ] {
                let model = ReadModel::Materialised;
                let rows = columns_as_scanned(&snapshot, model, &pattern, order, components);
                assert_eq!(rows, Some(ROWS), "turn {turn}, exchanged {exchanged}");
            }
            let (model, order) = (ReadModel::Materialised, Permutation::Spog);
            let (low, high) = (ids[50], ids[3_999]);
            let scan = snapshot.scan_range_in(model, &all, order, low, high);
            let rows: Vec<_> = scan.expect("a range").map(|q| q.components()).collect();
            assert_eq!(rows.len(), 2 * 3_950);
            let columns = range_columns(&snapshot, model, &all, order, (low, high), whole);
            let columns = columns.expect("one run a stack");
            for &c in whole {
                let scanned: Vec<u64> = rows.iter().map(|row| row[c]).collect();
                assert!(columns[c] == scanned, "turn {turn}, component {c}");
            }
        }
    }
}

/// Spec: a range read gives the pattern's matches whose first unbound component lies in the
/// range. Of `AnyNamed` in a graph-first order that is a range of graphs, and the default graph
/// is none of the pattern's, also where the range names it.
///
/// - Input: `1 2 3` in the graph 20, then `4 5 6` in the default graph, two runs of the index;
///   the graphs from the default one to itself, and from it to 20.
/// - Expected, as rows, count and columns: nothing; the one quad in 20.
#[test]
fn a_range_of_named_graphs_leaves_the_default_graph_out() {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        compaction: nrese_engine::CompactionPolicy {
            fanout: 0,
            ..nrese_engine::CompactionPolicy::default()
        },
        ..EngineConfig::default()
    })
    .expect("engine");
    intern_terms(&engine);
    let (default, named) = (TermId::DEFAULT_GRAPH, id(20));
    let in_named = EncodedQuad::new(id(1), id(2), id(3), named);
    for quad in [in_named, triple(4, 5, 6).in_default_graph()] {
        let mut tx = engine.transaction();
        assert!(tx.insert_encoded(quad));
        tx.commit().expect("commit");
    }
    let snapshot = engine.snapshot();
    let (model, order) = (ReadModel::Asserted, Permutation::Gspo);
    let pattern = QuadPattern {
        graph: GraphSelector::AnyNamed,
        ..QuadPattern::all()
    };
    for (high, expected) in [(default, vec![]), (named, vec![in_named])] {
        let rows: Vec<EncodedQuad> = snapshot
            .scan_range_in(model, &pattern, order, default, high)
            .expect("a range of graphs")
            .collect();
        assert_eq!(rows, expected, "rows up to {high:?}");
        assert_eq!(
            snapshot.count_range_in(model, &pattern, order, default, high),
            Some(expected.len() as u64),
            "count up to {high:?}"
        );
        let range = (default, high);
        let columns = range_columns(&snapshot, model, &pattern, order, range, &[0, 3])
            .expect("one run at most in the range");
        let of = |value: fn(&EncodedQuad) -> TermId| -> Vec<u64> {
            expected.iter().map(|quad| value(quad).raw()).collect()
        };
        assert_eq!(
            columns,
            [of(|quad| quad.subject), of(|quad| quad.graph)],
            "columns up to {high:?}"
        );
    }
}

/// What `Snapshot::asserted_identity` says (P2-C1; DUR's and NUM's conditions): a commit of
/// inferred statements only keeps it, as does a restricted view; a commit of asserted
/// statements gives a new one, as does a transaction's pending state, even unchanged, and
/// `CommitSummary::asserted` is the published snapshot's.
#[test]
fn the_asserted_identity_follows_the_asserted_statements_only() {
    let engine = engine();
    let first = engine.snapshot().asserted_identity();
    let mut tx = engine.transaction();
    tx.insert_inferred(triple(1, 2, 3));
    let summary = tx.commit().expect("commit");
    assert_eq!(
        engine.snapshot().asserted_identity(),
        first,
        "inferred only"
    );
    assert_eq!(summary.asserted, first);
    let mut tx = engine.transaction();
    assert_ne!(
        tx.pending_snapshot().asserted_identity(),
        first,
        "pending, unchanged"
    );
    assert!(tx.insert_encoded(EncodedQuad::new(id(4), id(5), id(6), TermId::DEFAULT_GRAPH)));
    let pending = tx.pending_snapshot().asserted_identity();
    assert_ne!(pending, first, "pending");
    let summary = tx.commit().expect("commit");
    let after = engine.snapshot().asserted_identity();
    assert_ne!(after, first, "an asserted commit");
    assert_ne!(after, pending, "the committed state isn't the pending view");
    assert_eq!(
        summary.asserted, after,
        "the summary names what was published"
    );
    let nothing = engine.transaction().commit().expect("commit");
    assert_eq!(nothing.asserted, after, "a commit that changes nothing");
}

/// Spec (`Transaction::pending_over`'s contract; review P2B0-F1, 8 Nov): the pending state as a
/// reader of a restricted view reads it is the view's asserted statements with the pending
/// asserted changes, and the view's inferred statements less those the pending changes delete
/// or assert and those `hidden` names. The pending inferred inserts aren't in it.
///
/// - Input: a base asserting `a` and inferring `i1`..`i5`; a view without `i5`; a transaction
///   that deletes `i1` as inferred and asserts it too (two removal sources of one statement),
///   asserts `i2`, infers `n`; `hidden` naming `i2` (asserted as well), `i3`, `i5` (not in the
///   view) and `x` (in nothing).
/// - Expected: asserted `a`, `i1`, `i2`; inferred `i4` alone; the view itself unchanged.
#[test]
fn a_pending_read_over_a_view_drops_every_removed_inference_once() {
    use nrese_engine::InferredSubset;
    let engine = engine();
    let a = triple(1, 2, 3).in_default_graph();
    let inferred: Vec<EncodedTriple> = (4..9).map(|o| triple(1, 2, o)).collect();
    let [i1, i2, i3, i4, i5] = [0, 1, 2, 3, 4].map(|n| inferred[n].in_default_graph());
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(a));
    for &statement in &inferred {
        assert!(tx.insert_inferred(statement));
    }
    tx.commit().expect("commit");

    let view = engine
        .snapshot()
        .with_inferred_subset(InferredSubset::Without(vec![i5]));
    let mut tx = engine.transaction();
    assert!(tx.remove_inferred(inferred[0]), "i1 deleted as inferred");
    assert!(tx.insert_encoded(i1), "i1 asserted too");
    assert!(tx.insert_encoded(i2), "i2 asserted");
    let n = triple(1, 2, 9);
    assert!(tx.insert_inferred(n), "n inferred, pending");
    let x = triple(9, 9, 9).in_default_graph();
    let pending = tx.pending_over(&view, &[i2, i3, i5, x]);

    assert_eq!(
        scan(&pending, ReadModel::Asserted),
        BTreeSet::from([a, i1, i2]),
        "the view's asserted statements with the pending changes"
    );
    assert_eq!(
        scan(&pending, ReadModel::Inferred),
        BTreeSet::from([i4]),
        "the view's inferred statements less those deleted, asserted or hidden"
    );
    assert_eq!(
        MODELS.map(|model| pending.len_in(model)),
        [4, 3, 1],
        "materialised, asserted, inferred: the counts kept"
    );
    assert!(
        !pending.contains(&n.in_default_graph()),
        "no pending inference"
    );
    assert!(!pending.contains(&x));
    assert_eq!(
        scan(&view, ReadModel::Inferred),
        BTreeSet::from([i1, i2, i3, i4]),
        "the view unchanged"
    );
    assert_eq!(scan(&view, ReadModel::Asserted), BTreeSet::from([a]));
}

/// Spec (the transaction's read methods' docs; review P2B0-F2, 8 Nov): a transaction's named
/// graphs and its pending inferred changes include what it has done so far.
///
/// - Input: a base asserting in graphs `g9` and `g10` and the default graph, inferring `i`; a
///   transaction that empties `g10`, fills `g11`, asserts and retracts in `g12`, asserts one
///   more statement in `g9` (a graph both the base and the pending inserts name) and one in
///   `g8` (an id before every base graph's: review P2B1-F2, so the order and the single
///   listing are the method's work); deletes `i`, infers `n`, infers `m` and then asserts it,
///   and tries to infer an asserted statement.
/// - Expected: named graphs `g8`, `g9` and `g11`, in id order, each once, and only those
///   contain statements (the default graph is not a named graph); inferred pending: inserted
///   `n` and `m`, deleted `i`, counted before the commit; the commit drops `m` from the
///   inferred stack.
#[test]
fn a_transaction_reads_its_own_graphs_and_pending_inferences() {
    let engine = engine();
    let in_graph = |o: u64, g: u64| EncodedQuad::new(id(1), id(2), id(o), id(g));
    let asserted = triple(1, 2, 5).in_default_graph();
    let i = triple(1, 2, 6);
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(in_graph(3, 9)));
    assert!(tx.insert_encoded(in_graph(4, 10)));
    assert!(tx.insert_encoded(asserted));
    assert!(tx.insert_inferred(i));
    tx.commit().expect("commit");

    let mut tx = engine.transaction();
    assert!(tx.remove_encoded(in_graph(4, 10)), "g10 emptied");
    assert!(tx.insert_encoded(in_graph(7, 11)), "g11 filled");
    assert!(tx.insert_encoded(in_graph(8, 12)));
    assert!(tx.remove_encoded(in_graph(8, 12)), "g12 back to empty");
    assert!(
        tx.insert_encoded(in_graph(14, 9)),
        "g9 named by a pending insert too"
    );
    assert!(
        tx.insert_encoded(in_graph(16, 8)),
        "g8, before every base graph"
    );
    assert!(id(8) < id(9), "the fixture's ids are in order");
    assert_eq!(
        tx.named_graphs(|_| true),
        vec![id(8), id(9), id(11)],
        "the non-empty named graphs, in id order, each once"
    );
    assert_eq!(
        [8, 9, 10, 11, 12].map(|g| tx.contains_named_graph(id(g))),
        [true, true, false, true, false],
        "g8, g9, g10, g11, g12"
    );
    assert!(
        !tx.contains_named_graph(TermId::DEFAULT_GRAPH),
        "the default graph is not a named graph"
    );

    let (n, m) = (triple(1, 2, 13), triple(1, 2, 15));
    assert!(tx.remove_inferred(i));
    assert!(tx.insert_inferred(n));
    assert!(tx.insert_inferred(m));
    assert!(tx.insert_encoded(m.in_default_graph()), "m asserted");
    assert!(
        !tx.insert_inferred(EncodedTriple::new(id(1), id(2), id(5))),
        "an asserted statement is never inferred"
    );
    assert_eq!(tx.inferred_pending(), (2, 1), "inserted n and m, deleted i");
    assert_eq!(
        tx.inferred_inserted().collect::<BTreeSet<_>>(),
        BTreeSet::from([n, m])
    );
    assert_eq!(
        tx.inferred_deleted().collect::<BTreeSet<_>>(),
        BTreeSet::from([i])
    );
    let summary = tx.commit().expect("commit");
    assert_eq!(
        (summary.inferred_inserted, summary.inferred_deleted),
        (1, 1),
        "m asserted, so not inferred: {summary:?}"
    );
}
