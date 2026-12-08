//! The reasoner in the store: what a rematerialisation or a commit-path run reports, and
//! the reasoner's engine verbs (`nrese_reasoner::engine`) the store calls. The store
//! decides when to reason; how is the reasoner's.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nrese_engine::{ReadModel, TermId, Transaction};
use nrese_reasoner::delta;
use nrese_reasoner::eval::GroundProgram;
use nrese_reasoner::ir::Violations;
use nrese_reasoner::lists::ListDiagnostic;

pub use nrese_reasoner::RuleProgram;
pub use nrese_reasoner::engine::{
    Closure, InferenceStep, JUSTIFICATIONS_AT_MOST, JustificationAnswer, JustificationMode,
    JustifiedStatement, Program, decoded, explain_fact, explain_violation, justify_fact,
    materialise, materialise_until, materialise_with, materialise_within,
};

/// The revisions whose closure leaves out no list axiom (a list the rules can't build, any
/// list diagnostic), as one range `[from, to]` (`from > to`: empty), and the last revision a
/// scan found leaving one out. A commit off `to` that leaves none out extends it, any other
/// commit empties it, and a scan past it that finds none starts it there: a mark is never
/// lost, for a reader of any revision. Outside it, a revision is scanned. Beside it, what the
/// last 32 scans of views and pending versions found, by their identity, never the record.
#[derive(Debug)]
pub(crate) struct ListsKept(std::sync::Mutex<(u64, u64, u64)>, Own);

type Own = std::sync::Mutex<std::collections::VecDeque<(nrese_engine::SnapshotIdentity, bool)>>;

impl Default for ListsKept {
    fn default() -> Self {
        Self(std::sync::Mutex::new((1, 0, u64::MAX)), Own::default())
    }
}

impl ListsKept {
    pub(crate) fn commit(&self, base: u64, revision: u64, left_out: bool) {
        let mut r = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let clean = !left_out && r.0 <= base && base == r.1;
        (r.0, r.1) = if clean { (r.0, revision) } else { (1, 0) };
    }

    /// What the record holds of `revision`, if anything: never scanned, never written.
    pub(crate) fn known(&self, revision: u64) -> Option<bool> {
        let r = *self.0.lock().unwrap_or_else(|p| p.into_inner());
        ((r.0..=r.1).contains(&revision) || r.2 == revision).then_some(r.2 == revision)
    }

    pub(crate) fn left_out(&self, revision: u64, scan: impl FnOnce() -> bool) -> bool {
        if let Some(known) = self.known(revision) {
            return known;
        }
        let found = scan();
        let mut r = self.0.lock().unwrap_or_else(|p| p.into_inner());
        match found {
            true => r.2 = revision,
            false if revision > r.1 => (r.0, r.1) = (revision, revision),
            false => {}
        }
        found
    }

    /// What the own scan of `view` (a reader's view or a pending version) found; if none is
    /// noted, `scan`, noted by its identity (the newest 32 kept). Scanned outside the lock.
    pub(crate) fn own(&self, view: &nrese_engine::Snapshot, scan: impl FnOnce() -> bool) -> bool {
        let noted = (self.1.lock().unwrap_or_else(|p| p.into_inner()).iter())
            .find_map(|&(at, found)| (at == view.identity()).then_some(found));
        noted.unwrap_or_else(|| {
            let found = scan();
            let mut own = self.1.lock().unwrap_or_else(|p| p.into_inner());
            own.push_front((view.identity(), found));
            own.truncate(32);
            found
        })
    }
}

/// The most diagnostics a report lists; `diagnostics_total` counts them all.
pub const MAX_REPORTED_DIAGNOSTICS: usize = 100;

/// A part of the ontology the reasoner couldn't use, with its terms decoded. Today these
/// are list axioms (property chains, keys, intersections, unions, enumerations,
/// AllDisjoint/AllDifferent members) whose list is malformed, cyclic or too large: their
/// rules are missing from the closure, and nothing else is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OntologyDiagnostic {
    /// `malformed-list`, `cyclic-list`, `too-many-list-variants` or `list-too-long`.
    pub kind: &'static str,
    /// The OWL 2 RL rules the axiom feeds.
    pub rules: &'static str,
    /// The axiom: its subject, its predicate and the list's first node.
    pub subject: String,
    pub predicate: String,
    pub list: String,
    /// The node the problem is at, for malformed and cyclic lists.
    pub node: Option<String>,
    pub message: String,
}

/// `found`, decoded for reports (at most [`MAX_REPORTED_DIAGNOSTICS`]).
fn decode_diagnostics(
    found: &[ListDiagnostic],
    decode: &dyn Fn(u64) -> String,
) -> Vec<OntologyDiagnostic> {
    found
        .iter()
        .take(MAX_REPORTED_DIAGNOSTICS)
        .map(|d| OntologyDiagnostic {
            kind: d.problem.kind(),
            rules: d.rules,
            subject: decode(d.subject),
            predicate: decode(d.predicate),
            list: decode(d.head),
            node: d.problem.node().map(decode),
            message: d.describe(decode),
        })
        .collect()
}

/// Logs `diagnostics` as warnings: they mean the closure lacks those axioms' rules.
pub(crate) fn log_diagnostics(diagnostics: &[OntologyDiagnostic], total: usize, context: &str) {
    for diagnostic in diagnostics {
        tracing::warn!(kind = diagnostic.kind, "{context}: {}", diagnostic.message);
    }
    if total > diagnostics.len() {
        tracing::warn!(
            omitted = total - diagnostics.len(),
            "{context}: further ontology diagnostics omitted"
        );
    }
}

/// What a rematerialisation or a commit-path run did.
#[derive(Debug, Clone, Default)]
pub struct MaterialisationReport {
    /// The rule program's name ([`RuleProgram::name`]).
    pub ruleset: String,
    /// The revision holding the new inferred stack (for commits: the commit's).
    pub revision: u64,
    pub asserted: u64,
    pub inferred: u64,
    pub inferred_inserted: u64,
    pub inferred_deleted: u64,
    /// The OWL 2 QL verdict and causes when this run assesses them.
    pub consistency: crate::service::ConsistencyReport,
    /// False-head matches found by the rule program; a lower bound where
    /// [`Self::violations_at_least`].
    pub violations: usize,
    /// Their list stopped at its memory budget, so [`Self::violations`] is a lower bound
    /// (at least 1: the program found a match).
    pub violations_at_least: bool,
    /// Ontology parts the reasoner couldn't use: after a rematerialisation all of them,
    /// after a commit those the commit introduced. At most [`MAX_REPORTED_DIAGNOSTICS`].
    pub diagnostics: Vec<OntologyDiagnostic>,
    pub diagnostics_total: usize,
    pub rounds: usize,
    pub elapsed: Duration,
    /// Time per phase of a full materialisation (grounding, rule joins, the modules for
    /// hierarchies, transitive and equivalence properties and equality, merging,
    /// consistency); zero for a commit.
    pub phases: nrese_reasoner::batch::Phases,
    /// What a commit's maintenance did, in counts (zero for a rematerialisation).
    pub work: nrese_reasoner::delta::policy::Counts,
}

impl MaterialisationReport {
    /// The report's diagnostics, decoding ids with `decode`.
    pub(crate) fn with_diagnostics(
        mut self,
        found: &[ListDiagnostic],
        decode: &dyn Fn(u64) -> String,
    ) -> Self {
        self.diagnostics = decode_diagnostics(found, decode);
        self.diagnostics_total = found.len();
        self
    }
}

/// [`nrese_reasoner::engine::maintain_with`] on a commit, or on the speculative change of a
/// refutation ([`StoreService::entails`](crate::StoreService::entails)), with its report: the
/// violations the change introduced (charged to `memory`, the request's part), what it did,
/// the ground program to reuse, and whether it equated a literal with another term
/// ([`nrese_reasoner::engine::Maintenance::literal_equality`]). Where maintenance
/// installed a rebuilt closure over a state assessed consistent (`base_consistent`), the
/// rebuild's own violations judge the change alone: the delta reads less than the rebuilt
/// state holds. Otherwise maintenance's report of the violations the change introduced stands,
/// as before: the delta's, or, for a redeclaration or a change to the hidden classes, a
/// comparison of the rebuilds before and after the change.
pub(crate) fn apply_delta(
    program: &Program,
    ground: Option<&GroundProgram>,
    tx: &mut Transaction<'_>,
    operation: &nrese_reasoner::eval::OperationStop<'_>,
    memory: &Arc<nrese_exec::Budget>,
    working_memory: &dyn Fn() -> Arc<nrese_exec::Budget>,
    base_consistent: bool,
) -> Result<
    (
        Violations,
        MaterialisationReport,
        Option<GroundProgram>,
        bool,
    ),
    delta::Interrupted,
> {
    let started = Instant::now();
    let mut done = nrese_reasoner::engine::maintain_with_report_budget(
        program,
        ground,
        tx,
        operation,
        memory,
        working_memory,
        base_consistent,
    )?;
    if let Some(rebuilt) = done.rebuilt_violations.take() {
        done.violations = rebuilt;
    }
    let report = MaterialisationReport {
        ruleset: program.program.name(),
        revision: tx.base().revision() + 1,
        asserted: tx.len_in(ReadModel::Asserted),
        inferred: tx.len_in(ReadModel::Inferred),
        inferred_inserted: done.inserted,
        inferred_deleted: done.removed,
        violations: done.violations.at_least(),
        violations_at_least: !done.violations.complete(),
        rounds: done.rounds,
        elapsed: started.elapsed(),
        work: done.work,
        ..MaterialisationReport::default()
    }
    .with_diagnostics(&done.diagnostics, &|id| {
        decoded(tx.decode(TermId::from_raw(id)), id)
    });
    Ok((done.violations, report, done.program, done.literal_equality))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StoreConfig, StoreService};
    use nrese_engine::{EncodedTriple, QuadPattern};
    use nrese_rdf::{GraphName, Literal, NamedNode, Quad, vocab::owl};
    use nrese_reasoner::rulesets::Ruleset;
    use std::collections::HashSet;

    /// A reader of a revision whose closure left out a list keeps the mark after a later
    /// commit deletes that list (and after the scan of a later clean revision); revisions the
    /// record doesn't know are scanned, and clean commits off a clean revision extend it.
    #[test]
    fn a_reader_of_a_revision_with_a_list_left_out_keeps_the_mark() {
        let kept = ListsKept::default();
        let unknown = || panic!("scanned a known revision");
        assert!(!kept.left_out(1, || false), "revision 1, scanned clean");
        kept.commit(1, 2, true); // the long list written
        assert!(kept.left_out(2, || true), "revision 2, scanned");
        assert!(kept.left_out(2, unknown), "revision 2, as found");
        kept.commit(2, 3, false); // the long list deleted
        assert!(!kept.left_out(3, || false), "revision 3, scanned clean");
        kept.commit(3, 4, false);
        assert!(!kept.left_out(4, unknown), "revision 4, extended");
        assert!(kept.left_out(2, || true), "the older reader keeps the mark");
        assert!(
            !kept.left_out(1, || false),
            "revision 1 scanned again, clean"
        );
    }

    /// `eq-giant-split`'s shape: a class of `size` members (two `owl:sameAs` chains and a
    /// bridge) beside classes of ten. Deleting the bridge splits the class; over a compact
    /// stack, rebuilding the state reads fewer facts than recomputing the class's copies,
    /// so the maintenance policy rebuilds in the commit's transaction (B3a) and the delta
    /// executor never runs. Its stack is the fresh closure, and the commit's work is linear
    /// in the class: its `stop` polls and its changes to the stack, never the class's
    /// pairs. Counts, not times. Before B3a, the delta ran first and was thrown away: its
    /// polls were 2,442 / 10,205 / 38,997 for 20 / 40 / 80 members.
    #[test]
    fn a_split_commit_changes_the_compact_stack_linearly_in_the_class() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let split = |size: usize| -> u64 {
            let store = StoreService::new(StoreConfig {
                equality_by_representatives: true,
                equality_compact: true,
                ..StoreConfig::in_memory()
            })
            .unwrap();
            let ex = |s: String| NamedNode::new_unchecked(format!("http://example.com/{s}"));
            let mut facts = Vec::new();
            let mut class = |name: &str, members: usize| {
                let same = |j: usize| {
                    let [a, b] = [j, j + 1].map(|j| ex(format!("{name}{j}")));
                    Quad::new(a, owl::SAME_AS, b, GraphName::DefaultGraph)
                };
                for j in 0..members {
                    let value = Literal::new_simple_literal(format!("{name}{j}"));
                    let member = ex(format!("{name}{j}"));
                    facts.push(Quad::new(
                        member,
                        ex("val".into()),
                        value,
                        GraphName::DefaultGraph,
                    ));
                    if j + 1 < members {
                        facts.push(same(j));
                    }
                }
                same(members / 2 - 1)
            };
            let bridge = class("g", size);
            for g in 0..20 {
                class(&format!("s{g}_"), 10);
            }
            let mut tx = store.engine().transaction();
            for quad in &facts {
                tx.insert(quad.as_ref());
            }
            tx.commit().unwrap();
            store.rematerialise(Ruleset::Owl2Rl).unwrap();

            let mut tx = store.engine().transaction();
            let config = store.config();
            let program = Program::compile(&Ruleset::Owl2Rl.into(), &|term| tx.intern(term))
                .hiding_unnamed_classes(config.hide_unnamed_classes)
                .unwrap()
                .by_representatives(config.equality_by_representatives)
                .storing_representatives(config.equality_compact);
            assert!(program.stores_representatives());
            tx.remove(bridge.as_ref());
            let polls = AtomicU64::new(0);
            let poll = || {
                polls.fetch_add(1, Ordering::Relaxed);
                false
            };
            let operation = nrese_reasoner::eval::OperationStop::new(&poll);
            let memory = Arc::new(nrese_exec::Budget::unlimited());
            let (violations, report, _, _) = apply_delta(
                &program,
                None,
                &mut tx,
                &operation,
                &memory,
                &|| Arc::clone(&memory),
                true,
            )
            .unwrap();
            assert!(violations.consistent());
            let pending = tx.pending_snapshot();
            let stored: HashSet<EncodedTriple> = pending
                .stored()
                .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
                .map(Into::into)
                .collect();
            let fresh: HashSet<EncodedTriple> = materialise(&program, &pending)
                .inferred
                .into_iter()
                .filter(|t| !pending.contains_in(ReadModel::Asserted, &t.in_default_graph()))
                .collect();
            assert_eq!(
                stored, fresh,
                "{size}: the split's stack is the fresh closure"
            );
            assert_eq!(
                report.work.plan,
                nrese_reasoner::delta::policy::Plan::Rebuild,
                "{size}: {report:?}"
            );
            assert!(
                report.inferred_inserted + report.inferred_deleted < 2 * size as u64,
                "{size}: {report:?}"
            );
            polls.into_inner()
        };
        let polls = [20, 40, 80].map(split);
        // Linear work, a + b·size, at most doubles when the class doubles; the class's
        // pairs would quadruple it.
        for pair in polls.windows(2) {
            assert!(
                pair[1] <= 2 * pair[0],
                "polls by size 20, 40, 80: {polls:?}"
            );
        }
    }
}
