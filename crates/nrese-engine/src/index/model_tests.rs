//! Differential test: random operation sequences against a `BTreeSet` model (E2 gate).
//!
//! The universe is kept small so inserts and deletes collide constantly, which exercises
//! tombstones, re-inserts and cancellation in merges. Every step checks the count, point
//! lookups and every pattern shape (8 bound/unbound combinations x 4 graph selectors).
//! Every test runs for both layouts; the inferred stack's layout draws default-graph quads
//! only, and is still queried with all graph selectors.

use std::collections::BTreeSet;
use std::sync::Arc;

use nrese_exec::ChargedVec;

use super::compaction::{CompactionPolicy, merge_runs};
use super::run::Run;
use super::{IndexVersion, Layout};
use crate::quad::{AccessPlan, EncodedQuad, GraphSelector, Permutation, QuadPattern};
use crate::term::{TermId, TermKind};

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
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const TERMS: u64 = 5;
const GRAPHS: u64 = 3; // 0 = default graph

fn term(n: u64) -> TermId {
    TermId::new(TermKind::Iri, n + 1)
}

fn graph(n: u64) -> TermId {
    if n == 0 {
        TermId::DEFAULT_GRAPH
    } else {
        term(10 + n)
    }
}

const LAYOUTS: [Layout; 2] = [Layout::Quads, Layout::DefaultGraph];

fn random_quad(layout: Layout, rng: &mut Rng) -> EncodedQuad {
    let graphs = match layout {
        Layout::Quads => GRAPHS,
        Layout::DefaultGraph => 1,
    };
    EncodedQuad::new(
        term(rng.below(TERMS)),
        term(rng.below(TERMS)),
        term(rng.below(TERMS)),
        graph(rng.below(graphs)),
    )
}

/// Applies a random batch as an exact delta, the way the transaction layer does.
fn random_commit(layout: Layout, rng: &mut Rng, model: &mut BTreeSet<EncodedQuad>) -> Run {
    let (inserts, deletes) = random_delta(layout, rng, model);
    Run::from_delta(layout, &inserts, &deletes)
}

/// A random exact delta of quads `layout` can hold, applied to `model`: inserts, deletes.
fn random_delta(
    layout: Layout,
    rng: &mut Rng,
    model: &mut BTreeSet<EncodedQuad>,
) -> (Vec<EncodedQuad>, Vec<EncodedQuad>) {
    let mut inserts = BTreeSet::new();
    let mut deletes = BTreeSet::new();
    for _ in 0..=rng.below(12) {
        let quad = random_quad(layout, rng);
        let present =
            (model.contains(&quad) || inserts.contains(&quad)) && !deletes.contains(&quad);
        if rng.below(2) == 0 {
            // Re-inserting a quad deleted earlier in the batch cancels the delete.
            if !present && !deletes.remove(&quad) {
                inserts.insert(quad);
            }
        } else if present && !inserts.remove(&quad) {
            deletes.insert(quad);
        }
    }
    for quad in &inserts {
        model.insert(*quad);
    }
    for quad in &deletes {
        model.remove(quad);
    }
    (inserts.into_iter().collect(), deletes.into_iter().collect())
}

fn all_patterns() -> Vec<QuadPattern> {
    let choices = |n: u64| [None, Some(term(n))];
    let graphs = [
        GraphSelector::Any,
        GraphSelector::AnyNamed,
        GraphSelector::Exact(graph(0)),
        GraphSelector::Exact(graph(1)),
    ];
    let mut patterns = Vec::new();
    for subject in choices(1) {
        for predicate in choices(2) {
            for object in choices(0) {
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

/// The quads `rows` of `plan`'s as a column scan of every component gives them; `None` where it
/// can't answer.
fn by_column(
    version: &IndexVersion,
    plan: &AccessPlan,
    rows: std::ops::Range<usize>,
) -> Option<Vec<EncodedQuad>> {
    let mut scan = version.column_scan(plan, &[0, 1, 2, 3])?;
    scan.narrow(rows);
    let mut columns = vec![Vec::new(); 4];
    scan.decode(0, &mut columns, nrese_exec::NEVER_CANCELLED)
        .expect("never stopped");
    let lengths = columns.iter().map(Vec::len);
    assert!(lengths.eq([scan.rows(); 4]), "other rows than announced");
    let quad = |row: usize| {
        let [s, p, o, g] = [0, 1, 2, 3].map(|c: usize| TermId::from_raw(columns[c][row]));
        EncodedQuad::new(s, p, o, g)
    };
    Some((0..scan.rows()).map(quad).collect())
}

fn assert_matches_model(version: &IndexVersion, model: &BTreeSet<EncodedQuad>, context: &str) {
    assert_eq!(version.len(), model.len() as u64, "{context}: len");
    let all: BTreeSet<_> = version.scan(&QuadPattern::all()).collect();
    assert_eq!(&all, model, "{context}: full scan");
    for pattern in all_patterns() {
        let mut got: Vec<_> = version.scan(&pattern).collect();
        let before = got.len();
        got.sort();
        got.dedup();
        assert_eq!(before, got.len(), "{context}: duplicates for {pattern:?}");
        let expected: Vec<_> = model
            .iter()
            .filter(|q| pattern.matches(q))
            .copied()
            .collect();
        assert_eq!(got, expected, "{context}: pattern {pattern:?}");
        let plan = AccessPlan::for_pattern(&pattern);
        assert_eq!(
            version.count_plan(&plan),
            expected.len() as u64,
            "{context}: exact count for {pattern:?}"
        );
        // Every supported permutation whose order the pattern binds a prefix of yields the
        // same quads, sorted by that permutation's key.
        for permutation in Permutation::ALL {
            let Some(plan) = AccessPlan::in_permutation(&pattern, permutation) else {
                continue;
            };
            if !version.layout.supports(permutation) {
                continue;
            }
            let got: Vec<_> = version.scan_plan(&plan).collect();
            let mut sorted = expected.clone();
            sorted.sort_by_key(|q| permutation.to_key(q));
            assert_eq!(got, sorted, "{context}: {pattern:?} in {permutation:?}");
            if let Some(columns) = by_column(version, &plan, 0..usize::MAX) {
                assert_eq!(
                    columns, sorted,
                    "{context}: columns of {pattern:?} in {permutation:?}"
                );
                // Read in stages, each behind the last until one is empty, they are the same.
                let (most, mut staged) = (1 + sorted.len() / 3, Vec::new());
                loop {
                    let next = staged.len()..staged.len() + most;
                    let stage = by_column(version, &plan, next).expect("a part of a column scan");
                    assert!(
                        stage.len() <= most,
                        "{context}: a stage of {} rows",
                        stage.len()
                    );
                    if stage.is_empty() {
                        break;
                    }
                    staged.extend(stage);
                }
                assert_eq!(
                    staged, sorted,
                    "{context}: stages of {pattern:?} in {permutation:?}"
                );
            }
            assert_eq!(
                version.count_plan(&plan),
                expected.len() as u64,
                "{context}: count of {pattern:?} in {permutation:?}"
            );
            // Group counts by the first free key position equal grouping the model.
            let bound = plan
                .low
                .iter()
                .zip(&plan.high)
                .take_while(|(l, h)| l == h)
                .count();
            if bound < 4 && !plan.exclude_default_graph {
                let budget = nrese_exec::Budget::unlimited();
                let mut counts = ChargedVec::new(&budget);
                version
                    .group_counts(&plan, bound, &mut counts, &budget)
                    .expect("an unlimited budget");
                let mut totals = std::collections::BTreeMap::new();
                for &(value, count) in counts.iter() {
                    *totals.entry(value).or_insert(0i64) += count;
                }
                totals.retain(|_, count| *count != 0);
                let mut grouped = std::collections::BTreeMap::new();
                for quad in &expected {
                    *grouped
                        .entry(permutation.to_key(quad)[bound])
                        .or_insert(0i64) += 1;
                }
                assert_eq!(
                    totals, grouped,
                    "{context}: group counts of {pattern:?} in {permutation:?}"
                );
            }
        }
    }
    let graphs: Vec<_> = std::iter::successors(version.next_named_graph(None), |&g| {
        version.next_named_graph(Some(g))
    })
    .collect();
    let expected: BTreeSet<_> = model
        .iter()
        .map(|q| q.graph)
        .filter(|g| !g.is_default_graph())
        .collect();
    assert_eq!(
        graphs,
        expected.into_iter().collect::<Vec<_>>(),
        "{context}: named graphs"
    );
}

/// Spec: a range is read by column where at most one run has entries in it and none of them
/// is a deletion, whatever the other runs hold; elsewhere its runs must be merged. Which
/// commits touch a pattern is read off their deltas, over random stacks never compacted.
#[test]
fn a_range_one_run_alone_holds_is_read_by_column() {
    for layout in LAYOUTS {
        let mut answered = BTreeSet::new();
        for seed in 300..304 {
            let mut rng = Rng(fuzz(seed));
            let mut model = BTreeSet::new();
            let mut version = IndexVersion::empty(layout);
            let mut deltas = Vec::new();
            for step in 0..6 {
                let (inserts, deletes) = random_delta(layout, &mut rng, &mut model);
                version = version.with_run(Run::from_delta(layout, &inserts, &deletes));
                deltas.push((inserts, deletes));
                for pattern in all_patterns() {
                    let holds = |quads: &[EncodedQuad]| quads.iter().any(|q| pattern.matches(q));
                    let runs = deltas.iter().filter(|(i, d)| holds(i) || holds(d)).count();
                    let one = runs <= 1 && !deltas.iter().any(|(_, d)| holds(d));
                    for permutation in Permutation::ALL {
                        let plan = AccessPlan::in_permutation(&pattern, permutation)
                            .filter(|p| !p.exclude_default_graph && layout.supports(permutation));
                        let Some(plan) = plan else { continue };
                        let merged: Vec<_> = version.scan_plan(&plan).collect();
                        assert_eq!(
                            by_column(&version, &plan, 0..usize::MAX),
                            one.then_some(merged),
                            "{layout:?} seed {seed} step {step}: {pattern:?} in {permutation:?}"
                        );
                    }
                    answered.insert((version.runs().len() > 1, runs.min(2), one));
                }
            }
        }
        for case in [(true, 0, true), (true, 1, true), (true, 2, false)] {
            assert!(answered.contains(&case), "{layout:?}: no {case:?} drawn");
        }
    }
}

/// Spec (`IndexVersion::next_named_graph`): the graphs that hold a visible quad, in order, as a
/// full scan has them, over several runs and once they are merged: with graphs a commit
/// creates, two it empties, one that loses its first quad, one its first 39 and every one its
/// last. The skip takes a search in each run and, where a graph's first quad is deleted, two more;
/// it merges none of the runs' keys (a merge decodes a block of them for the one it takes),
/// however many are deleted. Where a graph was emptied it may merge them, up to the next quad
/// left: at most some eight steps for each entry it passes, and a block ahead in each run.
#[test]
fn listing_graphs_merges_no_keys() {
    use crate::witness::{Site, get};
    let quad = |g: u64, s: u64| EncodedQuad::new(term(s), term(1), term(2), graph(g));
    let listed = |version: &IndexVersion| -> (Vec<TermId>, u64) {
        let before = get(Site::MergeWork);
        let graphs = std::iter::successors(version.next_named_graph(None), |&g| {
            version.next_named_graph(Some(g))
        });
        let graphs = graphs.collect();
        (graphs, get(Site::MergeWork) - before)
    };
    let scanned = |version: &IndexVersion| -> Vec<TermId> {
        let graphs: BTreeSet<_> = version.scan(&QuadPattern::all()).map(|q| q.graph).collect();
        (graphs.into_iter().filter(|g| !g.is_default_graph())).collect()
    };
    // The default graph and 1 to 200, three quads each, but forty in the hundredth.
    let base = (0..=200).flat_map(|g| [quad(g, 0), quad(g, 1), quad(g, 2)]);
    let base = base.chain((3..40).map(|s| quad(100, s)));
    let mut version = IndexVersion::from_quads(Layout::Quads, base.collect());
    let created: Vec<_> = (201..=210).map(|g| quad(g, 0)).collect();
    let later: Vec<_> = (1..=200).map(|g| quad(g, 2)).collect();
    // Two in a row, so that a skip past one meets the other.
    let emptied = [50, 51].map(|g| [quad(g, 0), quad(g, 1)]).concat();
    let many: Vec<_> = (0..39).filter(|&s| s != 2).map(|s| quad(100, s)).collect();
    for (what, inserts, deletes, graphs, most) in [
        ("one run", &[][..], &[][..], 200, 0),
        ("graphs created", &created, &[], 210, 0),
        ("a later quad of each deleted", &[], &later, 210, 0),
        ("a graph's first quad deleted", &[], &[quad(60, 0)], 210, 0),
        ("all of a graph's but the last", &[], &many, 210, 0),
        ("the last too", &[], &[quad(100, 39)], 209, 1_500),
        ("two graphs deleted whole", &[], &emptied, 207, 3_000),
    ] {
        if !(inserts.is_empty() && deletes.is_empty()) {
            version = version.with_run(Run::from_delta(Layout::Quads, inserts, deletes));
        }
        let (found, merged) = listed(&version);
        assert_eq!(found, scanned(&version), "{what}");
        assert_eq!(found.len(), graphs, "{what}");
        assert!(merged <= most, "{what}: {merged} merge work");
    }
    let quads: Vec<_> = version.scan(&QuadPattern::all()).collect();
    let (found, merged) = listed(&IndexVersion::from_quads(Layout::Quads, quads));
    assert_eq!((found, merged), (scanned(&version), 0), "merged");
}

/// Spec (`IndexVersion::next_named_graph`): what the next graph takes where a graph of 100,000
/// quads lost its first: no tombstone word and no merge where the ranges' lengths say that it
/// holds another, however many commits stand unmerged; else a merge up to the first key left. A
/// graph emptied isn't listed, and takes no more keys than its tombstones have words, then those.
#[test]
fn listing_graphs_reads_little_of_a_large_graph() {
    use crate::witness::{Site, get};
    const N: u64 = 100_000;
    let quad = |s: u64, p: u64| EncodedQuad::new(term(s), term(p), term(2), graph(1));
    let of = |s: std::ops::Range<u64>, p| s.map(|s| quad(s, p)).collect::<Vec<_>>();
    let elsewhere = EncodedQuad::new(term(0), term(1), term(2), graph(2));
    let mut base = of(0..N, 1);
    base.push(elsewhere);
    let base = IndexVersion::from_quads(Layout::Quads, base);
    // Each commit's inserts and deletes; the graph found; the most tombstone words and merge work.
    let a_word = N / 64 + 2;
    for (what, commits, found, words, merged) in [
        ("one deleted", vec![(of(0..N, 3), of(0..1, 1))], 1, 0, 0),
        (
            "1,000 deleted",
            vec![(of(0..N, 3), of(0..1_000, 1))],
            1,
            0,
            0,
        ),
        (
            "all, and one added",
            vec![(of(0..1, 3), of(0..N, 1))],
            1,
            0,
            0,
        ),
        (
            "as many changed as there were",
            vec![(of(1_000..N, 3), of(0..1_000, 1))],
            1,
            0,
            20_000,
        ),
        (
            "all but the second, then two added and one deleted elsewhere",
            vec![
                (vec![], [of(0..1, 1), of(2..N, 1)].concat()),
                (of(N..N + 2, 3), vec![elsewhere]),
            ],
            1,
            0,
            1_000,
        ),
        (
            "two commits longer than the graph together",
            vec![
                (of(0..60_000, 3), of(0..1, 1)),
                (of(0..60_000, 4), of(1..2, 1)),
            ],
            1,
            0,
            1_000,
        ),
        ("all", vec![(vec![], of(0..N, 1))], 2, a_word, 20 * a_word),
    ] {
        let mut version = base.with_runs(&[]);
        for (inserts, deletes) in &commits {
            version = version.with_run(Run::from_delta(Layout::Quads, inserts, deletes));
        }
        let sites = [Site::TombstoneWords, Site::MergeWork];
        let before = sites.map(get);
        let listed = version.next_named_graph(None);
        let read = [0, 1].map(|i| get(sites[i]) - before[i]);
        assert_eq!(listed, Some(graph(found)), "{what}");
        let within = read[0] <= words && read[1] <= merged;
        assert!(within, "{what}: {read:?} words and merge work");
    }
}

/// Spec (`IndexVersion::next_named_graph`): 10,000 graphs of one quad that one commit emptied are
/// passed in batches of about a thousand, not each by searches of its own: those would compare
/// some 300,000 keys.
#[test]
fn listing_graphs_passes_emptied_graphs_together() {
    use crate::witness::{Site, get};
    let quad = |g: u64| EncodedQuad::new(term(0), term(1), term(2), graph(g));
    let base = IndexVersion::from_quads(Layout::Quads, (1..=10_001).map(quad).collect());
    let deletes: Vec<_> = (1..=10_000).map(quad).collect();
    let version = base.with_run(Run::from_delta(Layout::Quads, &[], &deletes));
    let before = get(Site::SearchWork);
    assert_eq!(version.next_named_graph(None), Some(graph(10_001)));
    let compared = get(Site::SearchWork) - before;
    assert!(compared <= 3_000, "{compared} keys compared");
}

/// Spec (`IndexVersion::next_named_graph`): the same graphs as a full scan, while graphs of two
/// quads empty and fill again, over runs that insert, delete and insert again a graph's first
/// quad, merged now and then. (The histories above rarely empty a graph: theirs hold up to 125
/// quads.)
#[test]
fn listing_graphs_matches_a_scan_while_graphs_empty_and_fill() {
    let mut emptied = 0;
    for seed in 0..20 {
        let mut rng = Rng(fuzz(400 + seed));
        let mut model = BTreeSet::new();
        let mut version = IndexVersion::empty(Layout::Quads);
        for step in 0..60 {
            let changed: BTreeSet<_> = (0..=rng.below(4))
                .map(|_| (rng.below(5), rng.below(2)))
                .map(|(g, s)| EncodedQuad::new(term(s), term(1), term(2), graph(g)))
                .collect();
            let (deletes, inserts): (Vec<_>, Vec<_>) =
                changed.into_iter().partition(|quad| model.contains(quad));
            model.retain(|quad| !deletes.contains(quad));
            model.extend(inserts.iter().copied());
            version = version.with_run(Run::from_delta(Layout::Quads, &inserts, &deletes));
            if rng.below(8) == 0 {
                let merged = merge_runs(version.runs());
                version = version.with_compacted(0..version.runs().len(), merged);
            }
            let graphs: BTreeSet<_> = model.iter().map(|q| q.graph).collect();
            emptied += usize::from(deletes.iter().any(|q| !graphs.contains(&q.graph)));
            let expected = (graphs.into_iter()).filter(|g| !g.is_default_graph());
            let listed = std::iter::successors(version.next_named_graph(None), |&g| {
                version.next_named_graph(Some(g))
            });
            assert!(listed.eq(expected), "seed {seed} step {step}: {model:?}");
        }
    }
    assert!(emptied > 100, "setup: {emptied} commits emptied a graph");
}

/// Replay pinned seeds when the tier is unset or `landing`, with no seed or count.
fn pinned_compactions() -> bool {
    !crate::check_tier::nightly()
        && std::env::var_os("NRESE_FUZZ_CASES").is_none()
        && std::env::var_os("NRESE_FUZZ_SEED").is_none()
}

/// The range containing the pinned seed offsets, or all 40 offsets for a full draw.
fn seeds() -> u64 {
    if pinned_compactions() { 10 } else { 40 }
}

/// By default (tier unset or `landing`, with no seed or count), this test replays policy compactions in each layout. With `NRESE_CHECK_TIER=nightly`, `NRESE_FUZZ_SEED` or `NRESE_FUZZ_CASES`, it draws 40 seeds per layout.
#[test]
fn random_commits_with_policy_compaction_match_the_model() {
    let policy = CompactionPolicy {
        fanout: 2,
        ..CompactionPolicy::default()
    };
    let pinned = pinned_compactions();
    let cases = seeds();
    for layout in LAYOUTS {
        let mut compacted = false;
        let (mut inserted, mut deleted) = (false, false);
        // Seed 0 catches a fault that drops tombstones during compaction.
        for seed in (0..cases).filter(|seed| !pinned || [0, 9].contains(seed)) {
            let mut rng = Rng(fuzz(seed));
            let mut model = BTreeSet::new();
            let mut version = IndexVersion::empty(layout);
            for step in 0..60 {
                let run = random_commit(layout, &mut rng, &mut model);
                let edits = (run.inserts() > 0, run.deletes() > 0);
                version = version.with_run(run);
                let plan = policy.plan(version.runs());
                if let Some(plan) = &plan {
                    let merged = merge_runs(&version.runs()[plan.window.clone()]);
                    version = version.with_compacted(plan.window.clone(), merged);
                }
                let context = format!("{layout:?} seed {seed} step {step}");
                assert_matches_model(&version, &model, &context);
                // Probes include named-graph quads, which the default-graph layout never holds.
                let probe = random_quad(Layout::Quads, &mut rng);
                assert_eq!(
                    version.contains(&probe),
                    model.contains(&probe),
                    "{context}"
                );
                compacted |= plan.is_some();
                inserted |= edits.0;
                deleted |= edits.1;
            }
        }
        if pinned {
            assert!(compacted, "no compaction in {layout:?}");
            assert!(
                inserted && deleted,
                "missing insert or delete in {layout:?}"
            );
        }
    }
}

/// By default (tier unset or `landing`, with no seed or count), this test replays fixed windows that touch or leave either boundary in each layout. With `NRESE_CHECK_TIER=nightly`, `NRESE_FUZZ_SEED` or `NRESE_FUZZ_CASES`, it draws 40 seeds per layout.
#[test]
fn arbitrary_compaction_windows_preserve_contents() {
    let pinned = pinned_compactions();
    let cases = seeds();
    for layout in LAYOUTS {
        let mut windows = BTreeSet::new();
        let (mut inserted, mut deleted) = (false, false);
        for seed in (100..100 + cases).filter(|seed| !pinned || [100, 103, 109].contains(seed)) {
            let mut rng = Rng(fuzz(seed));
            let mut model = BTreeSet::new();
            let mut version = IndexVersion::empty(layout);
            for step in 0..40 {
                let run = random_commit(layout, &mut rng, &mut model);
                let edits = (run.inserts() > 0, run.deletes() > 0);
                version = version.with_run(run);
                let runs = version.runs().len() as u64;
                let window = if runs >= 2 && rng.below(3) == 0 {
                    let start = rng.below(runs - 1) as usize;
                    let end = start + 2 + rng.below(runs - start as u64 - 1) as usize;
                    let merged = merge_runs(&version.runs()[start..end]);
                    version = version.with_compacted(start..end, merged);
                    Some((start == 0, end as u64 == runs))
                } else {
                    None
                };
                let context = format!("{layout:?} seed {seed} step {step}");
                assert_matches_model(&version, &model, &context);
                windows.extend(window);
                inserted |= edits.0;
                deleted |= edits.1;
            }
        }
        if pinned {
            assert_eq!(windows.len(), 4, "{layout:?}: {windows:?}");
            assert!(
                inserted && deleted,
                "missing insert or delete in {layout:?}"
            );
        }
    }
}

#[test]
fn old_versions_are_unaffected_by_later_writes() {
    let mut rng = Rng(fuzz(7));
    let mut model = BTreeSet::new();
    let mut version = IndexVersion::default();
    let mut history = Vec::new();
    for _ in 0..30 {
        version = version.with_run(random_commit(Layout::Quads, &mut rng, &mut model));
        history.push((version.clone(), model.clone()));
    }
    let merged = merge_runs(version.runs());
    let compacted = version.with_compacted(0..version.runs().len(), merged);
    assert_eq!(compacted.runs().len(), 1);
    assert_matches_model(&compacted, &model, "fully compacted");
    for (i, (old, old_model)) in history.iter().enumerate() {
        assert_matches_model(old, old_model, &format!("version {i}"));
    }
}

#[test]
fn base_run_from_quads_deduplicates() {
    let quad = EncodedQuad::new(term(0), term(1), term(2), graph(0));
    let version = IndexVersion::from_quads(Layout::Quads, vec![quad, quad]);
    assert_eq!(version.len(), 1);
    assert_eq!(Arc::strong_count(&version.runs()[0]), 1);
}

#[test]
fn default_graph_layout_stores_four_of_seven_permutations() {
    let quads: Vec<_> = (0..4)
        .map(|n| EncodedQuad::new(term(n), term(1), term(2), graph(0)))
        .collect();
    let quads_bytes =
        IndexVersion::from_quads(Layout::Quads, quads.clone()).runs()[0].memory_bytes();
    let triples = IndexVersion::from_quads(Layout::DefaultGraph, quads);
    assert_eq!(triples.runs()[0].memory_bytes() * 7, quads_bytes * 4);
}

/// A default-graph version turns into a quad version at its first quad in a named graph:
/// the same answers before and after in every permutation, tombstones and all, and its
/// runs (converted and new) still compact.
#[test]
fn default_graph_versions_turn_into_quad_versions_at_a_named_graph() {
    let policy = CompactionPolicy {
        fanout: 2,
        ..CompactionPolicy::default()
    };
    for seed in 200..230 {
        let mut rng = Rng(fuzz(seed));
        let mut model = BTreeSet::new();
        let mut version = IndexVersion::empty(Layout::DefaultGraph);
        let mut named = false;
        for step in 0..50 {
            // Default-graph quads first, then any.
            let layout = match step < 20 {
                true => Layout::DefaultGraph,
                false => Layout::Quads,
            };
            let (inserts, deletes) = random_delta(layout, &mut rng, &mut model);
            named |= Layout::holding(&inserts) == Layout::Quads;
            version = version.with_delta(&inserts, &deletes);
            let expected = match named {
                true => Layout::Quads,
                false => Layout::DefaultGraph,
            };
            assert_eq!(version.layout(), expected, "seed {seed} step {step}");
            if step % 3 == 0
                && let Some(plan) = policy.plan(version.runs())
            {
                let merged = merge_runs(&version.runs()[plan.window.clone()]);
                version = version.with_compacted(plan.window, merged);
            }
            assert_matches_model(&version, &model, &format!("seed {seed} step {step}"));
        }
    }
}

/// Group counts over ranges large enough to be walked in parallel parts: groups that span
/// the parts' cuts are added up once, and deletions in a later run still count.
#[test]
fn group_counts_of_large_ranges_add_up_across_parts() {
    // Subject s has 2s + 1 quads: groups of every size, many across the cuts.
    let quads: Vec<EncodedQuad> = (0..200_000u64)
        .map(|i| {
            let s = (i as f64).sqrt() as u64;
            EncodedQuad::new(term(1000 + s), term(1), term(10_000 + i), graph(0))
        })
        .collect();
    let deletes: Vec<EncodedQuad> = quads.iter().step_by(7).copied().collect();
    let version =
        IndexVersion::from_quads(Layout::DefaultGraph, quads.clone()).with_delta(&[], &deletes);
    let pattern = QuadPattern {
        subject: None,
        predicate: Some(term(1)),
        object: None,
        graph: GraphSelector::Any,
    };
    let plan = AccessPlan::in_permutation(&pattern, Permutation::Psog).unwrap();
    let budget = nrese_exec::Budget::unlimited();
    let mut counts = ChargedVec::new(&budget);
    version
        .group_counts(&plan, 1, &mut counts, &budget)
        .expect("an unlimited budget");
    let mut totals = std::collections::BTreeMap::new();
    for &(value, count) in counts.iter() {
        *totals.entry(value).or_insert(0i64) += count;
    }
    totals.retain(|_, count| *count != 0);
    let deleted: BTreeSet<EncodedQuad> = deletes.into_iter().collect();
    let mut expected = std::collections::BTreeMap::new();
    for quad in quads.iter().filter(|q| !deleted.contains(q)) {
        *expected.entry(quad.subject.raw()).or_insert(0i64) += 1;
    }
    assert_eq!(totals, expected);
}

/// `rows` quads of one predicate, the `i`-th with subject `subject(i)`, and the plan of their
/// group walk by subject.
fn subject_walk(rows: u64, subject: impl Fn(u64) -> u64) -> (IndexVersion, AccessPlan) {
    let quads: Vec<EncodedQuad> = (0..rows)
        .map(|i| EncodedQuad::new(term(subject(i)), term(1), term(10_000 + i), graph(0)))
        .collect();
    let version = IndexVersion::from_quads(Layout::DefaultGraph, quads);
    let pattern = QuadPattern {
        subject: None,
        predicate: Some(term(1)),
        object: None,
        graph: GraphSelector::Any,
    };
    let plan = AccessPlan::in_permutation(&pattern, Permutation::Psog).unwrap();
    (version, plan)
}

/// A group walk's answer: each group's count, or its refusal.
type WalkAnswer = Result<Vec<(u64, i64)>, nrese_exec::BudgetExceeded>;

/// The group walk of [`subject_walk`]'s quads under a budget of `limit` bytes: its answer,
/// what the budget still holds once the walk's groups are dropped, and whether it recorded a
/// refusal.
fn walk_by_subject(
    rows: u64,
    subject: impl Fn(u64) -> u64,
    limit: usize,
) -> (WalkAnswer, usize, bool) {
    walk_by_subject_on(rows, subject, limit, None)
}

/// [`walk_by_subject`] on the path `in_parts` names, or (`None`) the one the walk decides.
fn walk_by_subject_on(
    rows: u64,
    subject: impl Fn(u64) -> u64,
    limit: usize,
    in_parts: Option<bool>,
) -> (WalkAnswer, usize, bool) {
    let (version, plan) = subject_walk(rows, subject);
    let budget = nrese_exec::Budget::new(limit);
    let answer = {
        let mut counts = ChargedVec::new(&budget);
        match in_parts {
            None => version.group_counts(&plan, 1, &mut counts, &budget),
            Some(in_parts) => version.group_counts_on(&plan, 1, &mut counts, &budget, in_parts),
        }
        .map(|()| counts.to_vec())
    };
    (answer, budget.used(), budget.refused())
}

/// A walk that fits its budget is answered, however its parts start: two parallel parts of
/// one group each, whose merge appends that one group, need about 2 KiB with their slab,
/// and under 32 KiB they are answered with the group's whole count. The room a part asks
/// for ahead is optional: none of it may refuse the
/// merge.
#[test]
fn a_walk_in_parts_that_fits_its_budget_is_answered() {
    let rows = 2 * super::GROUP_PART as u64;
    let (answer, ..) = walk_by_subject_on(rows, |_| 1000, 32 << 10, Some(true));
    let counts = answer.expect("one group fits 32 KiB");
    assert_eq!(counts, [(term(1000).raw(), rows as i64)]);
}

/// Parts of uneven size, as the parts of a real walk are: one of a single group, one of 513.
/// Grown as the groups come, they peak near 26 KiB with their merge and slab, and under
/// 32 KiB the walk is answered: no part's room asked ahead and left unfilled may take the
/// merge's (a part held 16 KiB for one group, and the merge of 514 was
/// refused).
#[test]
fn a_walk_in_uneven_parts_that_fits_its_budget_is_answered() {
    let part = super::GROUP_PART as u64;
    let subject = |i: u64| match i < part {
        true => 1000,
        false => 2000 + (i - part) * 513 / part,
    };
    let (answer, ..) = walk_by_subject_on(2 * part, subject, 32 << 10, Some(true));
    let counts = answer.expect("514 groups and their parts fit 32 KiB");
    let mut expected = std::collections::BTreeMap::new();
    for i in 0..2 * part {
        *expected.entry(term(subject(i)).raw()).or_insert(0i64) += 1;
    }
    assert_eq!(counts.len(), 514);
    assert_eq!(counts, expected.into_iter().collect::<Vec<_>>());
}

/// A walk leaves nothing charged once its groups are dropped, answered or refused: its parts,
/// their growth and the merge's are all released.
#[test]
fn a_walk_releases_every_charge_answered_or_refused() {
    let part = super::GROUP_PART as u64;
    // Groups of two quads: 65,536 of them, about 1 MiB, past 64 KiB and within 8 MiB.
    let (answered, held, _) = walk_by_subject(2 * part, |i| 1000 + i / 2, 8 << 20);
    assert_eq!(
        answered.ok().map(|counts| counts.len()),
        Some(part as usize)
    );
    assert_eq!(held, 0, "an answered walk's charges");
    let (refused, held, _) = walk_by_subject(2 * part, |i| 1000 + i / 2, 64 << 10);
    assert!(refused.is_err(), "65,536 groups need more than 64 KiB");
    assert_eq!(held, 0, "a refused walk's charges");
}

/// A walk is refused only where the serial walk would be. Two parts of
/// 16,385 disjoint groups each, under 1.5 MiB: grown in parallel, each holds capacity 32,768
/// (1 MiB together) and the merge's 32,770 groups need 32 bytes more than is left; the serial
/// walk, one buffer doubling to 65,536 beside its 32,768, peaks at exactly 1.5 MiB and fits.
/// Answered with every count, no refusal recorded, nothing held once dropped.
#[test]
fn a_walk_the_serial_walk_fits_is_answered() {
    let part = super::GROUP_PART as u64;
    let subject = |i: u64| 1000 + i * 16_385 / part;
    let (answer, held, refused) = walk_by_subject(2 * part, subject, 1_572_864);
    let counts = answer.expect("the serial walk fits 1.5 MiB");
    let mut expected = std::collections::BTreeMap::new();
    for i in 0..2 * part {
        *expected.entry(term(subject(i)).raw()).or_insert(0i64) += 1;
    }
    assert_eq!(counts.len(), 32_770);
    assert_eq!(counts, expected.into_iter().collect::<Vec<_>>());
    assert!(!refused, "no refusal recorded on the budget");
    assert_eq!(held, 0);
}

/// The path is the whole walk's. Two runs under 6,291,584 bytes: the
/// first, 131,072 keys in two parts of 32,769 disjoint groups each, fits its parts' peak
/// exactly; its merge leaves the output at capacity 65,538, from which the second run's
/// 131,075 groups, walked serially, double to a growth 16 bytes past the limit. The fully
/// serial walk, one buffer doubling to 262,144, peaks 128 bytes under it and answers.
/// Answered with every count, no refusal recorded, nothing held once dropped.
#[test]
fn a_walk_over_runs_the_serial_walk_fits_is_answered() {
    let part = super::GROUP_PART as u64;
    let first: Vec<EncodedQuad> = (0..2 * part)
        .map(|i| {
            let subject = 1000 + i * 32_769 / part;
            EncodedQuad::new(term(subject), term(1), term(10_000 + i), graph(0))
        })
        .collect();
    let second: Vec<EncodedQuad> = (0..2 * part + 3)
        .map(|i| EncodedQuad::new(term(1_000_000 + i), term(1), term(2_000_000 + i), graph(0)))
        .collect();
    let mut expected = std::collections::BTreeMap::new();
    for quad in first.iter().chain(&second) {
        *expected.entry(quad.subject.raw()).or_insert(0i64) += 1;
    }
    let version = IndexVersion::from_quads(Layout::DefaultGraph, first).with_delta(&second, &[]);
    let pattern = QuadPattern {
        subject: None,
        predicate: Some(term(1)),
        object: None,
        graph: GraphSelector::Any,
    };
    let plan = AccessPlan::in_permutation(&pattern, Permutation::Psog).unwrap();
    let budget = nrese_exec::Budget::new(6_291_584);
    let answer = {
        let mut counts = ChargedVec::new(&budget);
        version
            .group_counts(&plan, 1, &mut counts, &budget)
            .map(|()| counts.to_vec())
    };
    let counts = answer.expect("the fully serial walk fits 6,291,584 bytes");
    assert_eq!(counts.len(), 196_613);
    assert_eq!(counts, expected.into_iter().collect::<Vec<_>>());
    assert!(!budget.refused(), "no refusal recorded on the budget");
    assert_eq!(budget.used(), 0);
}

/// Under an ample budget the walks above still run in parallel parts, so the normal case
/// keeps its speed; under their budgets they are walked serially, the whole walk.
#[test]
fn a_walk_with_room_for_its_parts_peak_runs_in_parts() {
    let keys = 2 * super::GROUP_PART;
    let ample = nrese_exec::Budget::new(64 << 20);
    let many = || usize::MAX;
    assert!(super::walks_in_parts(&ample, keys, 2, many));
    assert!(
        super::walks_in_parts(&ample, 2 * keys + 3, 5, many),
        "both runs in parts"
    );
    let tight = nrese_exec::Budget::new(1_572_864);
    assert!(!super::walks_in_parts(&tight, keys, 2, many));
    let tight = nrese_exec::Budget::new(6_291_584);
    assert!(
        !super::walks_in_parts(&tight, 2 * keys + 3, 5, many),
        "neither run in parts"
    );
    assert!(
        !super::walks_in_parts(&ample, keys - 1, 0, many),
        "a walk without a run of two parts is walked serially"
    );
}

/// A walk whose large runs hold few groups is walked serially, with room for its parts all
/// the same: up to `SERIAL_GROUPS` by the estimate (each run's keys over its smaller end group's),
/// and in parts past it. Either way it answers every group's count.
#[test]
fn a_walk_of_few_groups_is_walked_serially() {
    let rows = 2 * super::GROUP_PART as u64;
    let ample = nrese_exec::Budget::new(64 << 20);
    assert!(!super::walks_in_parts(&ample, rows as usize, 2, || {
        super::SERIAL_GROUPS
    }));
    assert!(super::walks_in_parts(&ample, rows as usize, 2, || {
        super::SERIAL_GROUPS + 1
    }));
    // Four groups of equal size, then groups of two keys: estimated exactly. A first or a
    // last group of half the rows before or after single keys: estimated from the smaller end
    // group, so a skewed walk of many groups keeps its parts. Each row's subject, the
    // estimate, and whether the walk runs in parts.
    const PART: u64 = super::GROUP_PART as u64;
    type Shape = (fn(u64) -> u64, usize, bool);
    let shapes: [Shape; 4] = [
        (|i| 1000 + i * 4 / (2 * PART), 4, false),
        (|i| 1000 + i / 2, super::GROUP_PART, true),
        (
            |i| 1000 + i.saturating_sub(PART),
            2 * super::GROUP_PART,
            true,
        ),
        (|i| 1000 + i.min(PART), 2 * super::GROUP_PART, true),
    ];
    for (subject, groups, in_parts) in shapes {
        let (version, plan) = subject_walk(rows, subject);
        let (keys, parts) = version.group_walk_size(&plan, 1);
        assert_eq!(version.parted_groups(&plan, 1), groups);
        let parted = || version.parted_groups(&plan, 1);
        assert_eq!(super::walks_in_parts(&ample, keys, parts, parted), in_parts);
        let (answer, held, _) = walk_by_subject(rows, subject, 64 << 20);
        let mut expected = std::collections::BTreeMap::new();
        for i in 0..rows {
            *expected.entry(term(subject(i)).raw()).or_insert(0i64) += 1;
        }
        assert_eq!(
            answer.expect("64 MiB fits"),
            expected.into_iter().collect::<Vec<_>>()
        );
        assert_eq!(held, 0);
    }
}

/// A walk grouped by graph on a layout of the default graph alone (a graph-first plan
/// adapted to graph-last) is one group, the default graph's, walked without parts: it adds
/// no group to the estimate, so a snapshot's other stacks decide alone whether the walk
/// goes in parts.
#[test]
fn a_default_graph_walk_by_graph_adds_no_group_to_the_estimate() {
    let rows = 2 * super::GROUP_PART as u64;
    let quads: Vec<EncodedQuad> = (0..rows)
        .map(|i| EncodedQuad::new(term(1000 + i), term(1), term(10_000 + i), graph(0)))
        .collect();
    let version = IndexVersion::from_quads(Layout::DefaultGraph, quads);
    let plan = AccessPlan::in_permutation(&QuadPattern::all(), Permutation::Gspo).unwrap();
    let (keys, parts) = version.group_walk_size(&plan, 0);
    assert_eq!(
        (keys, parts),
        (1, 0),
        "one key, the default graph's, and no part"
    );
    assert_eq!(version.parted_groups(&plan, 0), 0);
    // Another stack's walk of exactly `SERIAL_GROUPS` groups stays serial beside it.
    let ample = nrese_exec::Budget::new(64 << 20);
    let others = super::SERIAL_GROUPS;
    assert!(!super::walks_in_parts(&ample, rows as usize, 2, || {
        others + version.parted_groups(&plan, 0)
    }));
}

/// A walk never charges more than its bound, in parts or serially (`group_walk_peak`): a node
/// count runs its two walks at once only where the room covers both bounds, so a bound short
/// of a walk's peak would let the pair be refused where the walks one after the other fit.
#[test]
fn a_walk_charges_at_most_its_bound() {
    const PART: u64 = super::GROUP_PART as u64;
    // Rows, each row's subject, and whether the range is walked in parts.
    type Shape = (u64, fn(u64) -> u64, bool);
    let shapes: [Shape; 5] = [
        (2 * PART, |_| 1000, true),
        (2 * PART, |i| 1000 + i, true),
        (2 * PART, |i| 1000 + i * 16_385 / PART, true),
        (2 * PART - 1, |i| 1000 + i, false),
        (MIXED_ROWS, mixed_subject, true),
    ];
    for (rows, subject, in_parts) in shapes {
        let (version, plan) = subject_walk(rows, subject);
        let (keys, parts) = version.group_walk_size(&plan, 1);
        assert_eq!((keys, parts > 0), (rows as usize, in_parts), "{rows} rows");
        // Serially and, where the range has parts, in parts: the decision picks either.
        for walk in [false, true].into_iter().filter(|&walk| !walk || in_parts) {
            let budget = nrese_exec::Budget::new(64 << 20);
            let mut counts = ChargedVec::new(&budget);
            version
                .group_counts_on(&plan, 1, &mut counts, &budget, walk)
                .expect("64 MiB fits the walk");
            assert!(budget.peak() > 0);
            assert!(
                budget.peak() <= super::group_walk_peak(keys, parts),
                "{rows} rows, in parts {walk}: peak {} over the bound {}",
                budget.peak(),
                super::group_walk_peak(keys, parts)
            );
        }
    }
}

/// The subject of key `i` of `rows` keys in parts of `GROUP_PART` keys, as a walk in parts
/// cuts them: part `p` holds `groups[p]` groups of about equal size, the first of them the
/// last of part `p - 1` where `spans[p - 1]`.
fn subject_in_parts(i: u64, rows: u64, groups: &[u64], spans: &[bool]) -> u64 {
    const PART: u64 = super::GROUP_PART as u64;
    let part = (i / PART) as usize;
    let first = (0..part).fold(1000, |first, p| first + groups[p] - u64::from(spans[p]));
    let len = PART.min(rows - part as u64 * PART);
    first + (i % PART) * groups[part] / len
}

/// The groups of a part's block of the slab (`PART_BLOCK`).
const C: u64 = super::PART_BLOCK as u64;
/// Parts of a full block, one group past it, one past twice it (its own vector grown once
/// more), a single group and many: a block's every state, beside one another.
const MIXED_GROUPS: [u64; 5] = [C, C + 1, 2 * C + 1, 1, 5 * C + 1];
/// The groups across cuts: part 0's last into part 1, and one group from part 2 through
/// part 3 into part 4, across two cuts.
const MIXED_SPANS: [bool; 4] = [true, false, true, true];
const MIXED_ROWS: u64 = 4 * super::GROUP_PART as u64 + 40_000;

fn mixed_subject(i: u64) -> u64 {
    subject_in_parts(i, MIXED_ROWS, &MIXED_GROUPS, &MIXED_SPANS)
}

/// Group counts of large runs walked in parts, past their blocks of the slab or not, equal an
/// independent count (`group_counts`' contract): each run's groups in value order, a value
/// once per run however many cuts its group spans, its count the run's quads less its
/// deletions (signed). Over a run of [`MIXED_GROUPS`] and a later run of deletions and
/// inserts whose range is not aligned to the cuts, its first and last parts a key each, in
/// parts and serially; no refusal under room for the walk, nothing held once dropped.
#[test]
fn group_counts_in_parts_past_their_blocks_equal_the_reference() {
    const PART: u64 = super::GROUP_PART as u64;
    // The shape's own check: each part holds the groups it is built to.
    let per_part: Vec<u64> = (0..MIXED_ROWS.div_ceil(PART))
        .map(|p| {
            let mut subjects: Vec<u64> = (p * PART..MIXED_ROWS.min((p + 1) * PART))
                .map(mixed_subject)
                .collect();
            subjects.dedup();
            subjects.len() as u64
        })
        .collect();
    assert_eq!(per_part, MIXED_GROUPS);
    let base: Vec<EncodedQuad> = (0..MIXED_ROWS)
        .map(|i| EncodedQuad::new(term(mixed_subject(i)), term(1), term(10_000 + i), graph(0)))
        .collect();
    // Every third quad deleted; 32 new quads a subject, on the base's subjects and past them,
    // as many as make the later run's range of the predicate two parts and two keys. After
    // `PART - 1` quads of a predicate before it, that range starts a key before a cut and
    // ends a key past one: its first and last parts hold one key each.
    let deletes: Vec<EncodedQuad> = base.iter().step_by(3).copied().collect();
    let inserts: Vec<EncodedQuad> = (0..2 * PART + 2 - deletes.len() as u64)
        .map(|i| EncodedQuad::new(term(1000 + i / 32), term(1), term(1_000_000 + i), graph(0)))
        .collect();
    let before: Vec<EncodedQuad> = (0..PART - 1)
        .map(|i| EncodedQuad::new(term(1000 + i), term(0), term(10_000 + i), graph(0)))
        .collect();
    let mut first = std::collections::BTreeMap::new();
    for quad in &base {
        *first.entry(quad.subject.raw()).or_insert(0i64) += 1;
    }
    let mut second = std::collections::BTreeMap::new();
    for quad in &inserts {
        *second.entry(quad.subject.raw()).or_insert(0i64) += 1;
    }
    for quad in &deletes {
        *second.entry(quad.subject.raw()).or_insert(0i64) -= 1;
    }
    assert!(second.values().any(|&count| count < 0), "a signed count");
    let expected: Vec<(u64, i64)> = first.into_iter().chain(second).collect();
    let version = IndexVersion::from_quads(Layout::DefaultGraph, base)
        .with_delta(&[before, inserts.clone()].concat(), &deletes);
    let pattern = QuadPattern {
        subject: None,
        predicate: Some(term(1)),
        object: None,
        graph: GraphSelector::Any,
    };
    let plan = AccessPlan::in_permutation(&pattern, Permutation::Psog).unwrap();
    // The later run's range, two parts and two keys from `PART - 1` on, is walked in four
    // parts: one key, two whole parts, one key.
    let delta = (inserts.len() + deletes.len()) as u64;
    assert_eq!(delta, 2 * PART + 2);
    assert_eq!(
        version.group_walk_size(&plan, 1),
        (
            (MIXED_ROWS + delta) as usize,
            (MIXED_ROWS.div_ceil(PART) + 4) as usize
        )
    );
    for in_parts in [true, false] {
        let budget = nrese_exec::Budget::new(64 << 20);
        let answer = {
            let mut counts = ChargedVec::new(&budget);
            version
                .group_counts_on(&plan, 1, &mut counts, &budget, in_parts)
                .map(|()| counts.to_vec())
        };
        assert_eq!(
            answer.expect("64 MiB fits"),
            expected,
            "in parts {in_parts}"
        );
        assert!(!budget.refused(), "in parts {in_parts}");
        assert_eq!(budget.used(), 0, "in parts {in_parts}");
    }
}

/// A walk in parts refused after some of its parts were answered holds nothing once dropped:
/// the slab and the answered parts' own vectors are released with the refusal, which is
/// typed and recorded (`group_counts`). Under 7 KiB, three parts of 1, C + 1 and 2C + 1
/// groups: the 3 KiB slab and the two later parts' 2 KiB own vectors fit exactly, whichever
/// part asks first, and the third part's growth past twice its block, 2,064 bytes more, has
/// no room whatever the order.
#[test]
fn a_walk_in_parts_refused_after_parts_were_answered_holds_nothing() {
    const PART: u64 = super::GROUP_PART as u64;
    let groups = [1, C + 1, 2 * C + 1];
    let subject = |i| subject_in_parts(i, 3 * PART, &groups, &[false, false]);
    let (answer, held, refused) = walk_by_subject_on(3 * PART, subject, 7 << 10, Some(true));
    assert_eq!(answer.expect_err("the third part's growth").limit, 7 << 10);
    assert!(refused, "the refusal recorded");
    assert_eq!(held, 0);
}

/// A walk in parts whose part is refused room for its groups is answered in full or refused,
/// typed and recorded, never answered short (`group_counts`), and holds nothing once dropped.
/// Two parts of 1 and C + 1 groups under 3.5 KiB: the 2 KiB slab fits, and the second part's
/// first own vector (2C groups, 2 KiB) doesn't, where a merge of the groups found by then
/// (1 KiB) would.
#[test]
fn a_walk_in_parts_is_never_answered_short() {
    const PART: u64 = super::GROUP_PART as u64;
    let groups = [1, C + 1];
    let subject = |i| subject_in_parts(i, 2 * PART, &groups, &[false]);
    let (answer, held, refused) = walk_by_subject_on(2 * PART, subject, 3584, Some(true));
    let mut expected = std::collections::BTreeMap::new();
    for i in 0..2 * PART {
        *expected.entry(term(subject(i)).raw()).or_insert(0i64) += 1;
    }
    match answer {
        Ok(counts) => assert_eq!(counts, expected.into_iter().collect::<Vec<_>>()),
        Err(error) => assert!(refused && error.limit == 3584, "{error:?}"),
    }
    assert_eq!(held, 0);
}

/// A walk in parts is refused, typed and recorded, never answered short, and holds nothing
/// once dropped where its slab's charge or a part's first own vector has no room (2C groups,
/// asked exactly): forced into parts under less than the slab; or admitted to parts, the
/// room covering its peak, before another consumer takes the room the slab or a vector needs
/// (`group_counts`' concurrent-consumer exception).
#[test]
fn a_walk_in_parts_without_room_for_its_slab_or_a_vector_is_refused() {
    const PAIR: usize = size_of::<(u64, i64)>();
    let (version, plan) = subject_walk(MIXED_ROWS, mixed_subject);
    let (keys, parts) = version.group_walk_size(&plan, 1);
    let slab = parts * super::PART_BLOCK * PAIR;
    let (answer, held, refused) =
        walk_by_subject_on(MIXED_ROWS, mixed_subject, slab - 1, Some(true));
    assert!(answer.is_err(), "forced into parts under its slab");
    assert!(refused);
    assert_eq!(held, 0);
    let peak = super::group_walk_peak(keys, parts);
    // The room another consumer leaves: one pair short of the slab, then of the slab and
    // one part's first own vector.
    for left in [slab - PAIR, slab + 2 * super::PART_BLOCK * PAIR - PAIR] {
        let budget = nrese_exec::Budget::new(peak);
        let groups = || version.parted_groups(&plan, 1);
        assert!(super::walks_in_parts(&budget, keys, parts, groups));
        budget
            .charge(peak - left)
            .expect("the other consumer's charge");
        let answer = {
            let mut counts = ChargedVec::new(&budget);
            version
                .group_counts_on(&plan, 1, &mut counts, &budget, true)
                .map(|()| counts.to_vec())
        };
        assert!(answer.is_err(), "{left} bytes left");
        assert!(budget.refused());
        assert_eq!(
            budget.used(),
            peak - left,
            "only the other consumer's charge"
        );
        budget.release(peak - left);
        assert_eq!(budget.used(), 0);
    }
}

/// Every layout keeps the permutation each pattern shape's access plan reads, the pattern's
/// bound components a prefix of it: an equality expansion merges its matches in that order
/// as it reads them, collecting none (`Snapshot::expanded`).
#[test]
fn every_layout_keeps_every_access_plans_permutation() {
    let selectors = [
        GraphSelector::Any,
        GraphSelector::AnyNamed,
        GraphSelector::Exact(TermId::DEFAULT_GRAPH),
        GraphSelector::Exact(graph(1)),
    ];
    for graph in selectors {
        for bits in 0..8u8 {
            let bound = |bit: u8| (bits & bit != 0).then(|| term(1));
            let pattern = QuadPattern {
                subject: bound(1),
                predicate: bound(2),
                object: bound(4),
                graph,
            };
            let permutation = AccessPlan::for_pattern(&pattern).permutation;
            assert!(
                AccessPlan::in_permutation(&pattern, permutation).is_some(),
                "{pattern:?}"
            );
            for layout in LAYOUTS {
                assert!(layout.supports(permutation), "{pattern:?} {layout:?}");
            }
        }
    }
}
