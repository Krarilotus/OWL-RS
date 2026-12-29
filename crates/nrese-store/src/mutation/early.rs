//! The inferred statements a request's `WHERE` clauses read, kept in line with its earlier
//! operations.
//!
//! A commit maintains the inferred stack once, after the whole command. Between operations the
//! stack would be the base's: a `WHERE` after a deletion would still read what followed from the
//! deleted statement, and an insertion's consequences would be missing. So the commit's own
//! maintenance step runs before such a clause too, in the same transaction: the first time from
//! the base, then from the state the last run left, on what was asserted and retracted since.
//!
//! - **Only where the clause may read what moved.** The ground rules say what a change can move
//!   ([`Program::moved_by`]); a clause that reads none of it needs no run.
//! - **Judged as a whole.** Only the state the request ends in is judged. Where every early run
//!   found nothing, nothing was introduced up to its state, and the commit goes on from there; one
//!   that found something is forgotten, and the commit works from the base. So a request may
//!   break a rule between two operations. The same where it took back a change of its own: what the
//!   change moved and maintenance can't bring back (a premise no store holds) is as it was.

use std::sync::Arc;

use nrese_engine::{EngineError, ReadModel, Snapshot, Transaction};
use nrese_exec::Budget;
use nrese_rdf::NamedNodeRef;
use nrese_reasoner::delta::Interrupted;
use nrese_reasoner::eval::{GroundProgram, OperationStop, Reach};
use nrese_reasoner::ir::Violations;
use nrese_sparql_syntax::algebra::GraphPattern;
use nrese_sparql_syntax::term::TermPattern;
use nrese_sparql_syntax::visit::Node;

use crate::reasoning::{MaterialisationReport, Program, apply_delta};

/// What one maintenance step runs with.
pub(super) struct Step<'a> {
    pub(super) program: &'a Program,
    pub(super) operation: &'a OperationStop<'a>,
    /// What the list of violations is charged to, and the changes a run after the first copies.
    pub(super) memory: &'a Arc<Budget>,
    pub(super) base_consistent: bool,
}

/// What a step gives ([`apply_delta`]): the violations, the report, the ground program where it
/// changed, and whether a literal was equated with another term.
type Done = (
    Violations,
    MaterialisationReport,
    Option<Arc<GroundProgram>>,
    bool,
);

impl Step<'_> {
    fn run(
        &self,
        ground: Option<&GroundProgram>,
        tx: &mut Transaction<'_>,
    ) -> Result<Done, Interrupted> {
        let (violations, report, ground, literal) = apply_delta(
            self.program,
            ground,
            tx,
            self.operation,
            self.memory,
            self.base_consistent,
        )?;
        Ok((violations, report, ground.map(Arc::new), literal))
    }
}

/// Why a run ended the request.
pub(super) enum Stopped {
    Reasoning(Interrupted),
    /// The changes it copies or the state it leaves were refused their memory.
    Refused(EngineError),
}

impl From<Interrupted> for Stopped {
    fn from(why: Interrupted) -> Self {
        Self::Reasoning(why)
    }
}

impl From<EngineError> for Stopped {
    fn from(refused: EngineError) -> Self {
        Self::Refused(refused)
    }
}

/// The state an early run left.
struct Left {
    state: Snapshot,
    /// The asserted changes it knows ([`Transaction::changes_since`]).
    mark: usize,
    ground: Option<Arc<GroundProgram>>,
    /// No run up to here introduced a violation, left a list out, equated a literal or derived a
    /// fact no store holds.
    clean: bool,
}

/// The early runs of one request.
pub(super) struct EarlyRuns {
    /// The base's ground program, where it is at hand.
    ground: Option<Arc<GroundProgram>>,
    last: Option<Left>,
    /// The net asserted changes the first run found, and the mark it left.
    first: (usize, usize),
    /// What the asserted changes since the last run may have moved, of those up to `asked`.
    reach: Reach,
    asked: Option<usize>,
}

impl EarlyRuns {
    pub(super) fn new(ground: Option<Arc<GroundProgram>>) -> Self {
        Self {
            ground,
            last: None,
            first: (0, 0),
            reach: Reach::default(),
            asked: None,
        }
    }

    /// Brings the inferred statements of `tx` in line with its operations so far where `pattern`,
    /// the next `WHERE` clause, may read what they moved. The state it leaves is made against
    /// `budget`, the clause's own, which reads the same one.
    pub(super) fn before(
        &mut self,
        step: &Step<'_>,
        tx: &mut Transaction<'_>,
        budget: &Arc<Budget>,
        pattern: &GraphPattern,
    ) -> Result<(), Stopped> {
        if !self.needed(step.program, tx, pattern) {
            return Ok(());
        }
        tx.read_equality_as(step.program.stored_equality());
        let last = self.last.take();
        let before =
            (last.as_ref()).map_or_else(|| self.ground.clone(), |last| last.ground.clone());
        let (violations, report, ground, literal) = match &last {
            Some(last) => last.go_on(step, tx)?,
            None => {
                let done = step.run(before.as_deref(), tx)?;
                tx.take_over_inferred();
                done
            }
        };
        let found =
            !violations.consistent() || report.diagnostics_total > 0 || literal || report.unstored;
        let state = tx.pending_snapshot_within(budget)?;
        let mark = tx.follow_changes();
        if last.is_none() {
            self.first = (net_changes(tx), mark);
        }
        self.reach = Reach::default();
        self.asked = Some(mark);
        self.last = Some(Left {
            state,
            mark,
            ground: ground.or(before),
            clean: !found && last.map_or(step.base_consistent, |last| last.clean),
        });
        Ok(())
    }

    /// Whether `pattern` may read an inferred statement that the operations since the last run
    /// moved.
    fn needed(
        &mut self,
        program: &Program,
        tx: &mut Transaction<'_>,
        pattern: &GraphPattern,
    ) -> bool {
        let known = self.last.as_ref().map_or(&self.ground, |last| &last.ground);
        let Some(ground) = known else {
            // No ground program to ask.
            return match &self.last {
                Some(last) => !tx.changes_since(last.mark).is_empty(),
                None => tx.pending() != (0, 0),
            };
        };
        match self.asked {
            Some(mark) => {
                let changes = tx.changes_since(mark).iter().copied();
                program.moved_by(ground, tx, changes, &mut self.reach);
            }
            None if tx.pending() == (0, 0) => return false,
            None => {
                let added = tx.inserted().map(|quad| (quad, true));
                let changes = added.chain(tx.deleted().map(|quad| (quad, false)));
                program.moved_by(ground, tx, changes, &mut self.reach);
            }
        }
        self.asked = Some(tx.follow_changes());
        !self.reach.is_empty() && may_read(pattern, tx, &self.reach)
    }

    /// The commit's own step over the whole request, in `tx`: as [`apply_delta`] from the base,
    /// whose ground program `ground` is.
    pub(super) fn finish(
        self,
        step: &Step<'_>,
        ground: Option<&GroundProgram>,
        tx: &mut Transaction<'_>,
    ) -> Result<Done, Stopped> {
        // Each change since the first run is still there, so none was taken back.
        let (found, mark) = self.first;
        let all_stand = net_changes(tx) == found + tx.changes_since(mark).len();
        let Some(last) = self.last.filter(|last| last.clean && all_stand) else {
            tx.forget_inferred();
            return Ok(step.run(ground, tx)?);
        };
        let (violations, mut report, changed, literal) = last.go_on(step, tx)?;
        // Of the whole request, not of its last run. One that is stated now isn't counted as gone.
        let gone = (tx.inferred_deleted())
            .filter(|fact| !tx.contains_in(ReadModel::Asserted, &fact.in_default_graph()));
        report.inferred_deleted = gone.count() as u64;
        report.inferred_inserted = tx.inferred_pending().0 as u64;
        let regrounded = last
            .ground
            .filter(|now| !ground.is_some_and(|before| std::ptr::eq(Arc::as_ptr(now), before)));
        Ok((violations, report, changed.or(regrounded), literal))
    }
}

/// How many quads `tx` asserts anew or retracts.
fn net_changes(tx: &Transaction<'_>) -> usize {
    let (inserted, deleted) = tx.pending();
    inserted + deleted
}

impl Left {
    /// `step` over this state and what `tx` was given since: what it changes of the inferred
    /// statements, `tx` gets.
    fn go_on(&self, step: &Step<'_>, tx: &mut Transaction<'_>) -> Result<Done, Stopped> {
        let mut since = tx.uncommitted_over(&self.state);
        since.charge_pending_to(Arc::clone(step.memory))?;
        for &(quad, added) in tx.changes_since(self.mark) {
            match added {
                true => since.try_insert_encoded(quad)?,
                false => since.try_remove_encoded(quad)?,
            };
        }
        let done = step.run(self.ground.as_deref(), &mut since)?;
        for fact in since.inferred_deleted() {
            tx.remove_inferred(fact);
        }
        for fact in since.inferred_inserted() {
            tx.insert_inferred(fact);
        }
        tx.settle_inferred_since(self.mark);
        Ok(done)
    }
}

/// Whether `pattern` may read a statement of `reach`, by `tx`'s ids. A predicate `tx` has no id for
/// may be a search's; one that may be computed reads statements it doesn't name; and a path that can
/// match no step between two open ends reads every node there is.
fn may_read(pattern: &GraphPattern, tx: &Transaction<'_>, reach: &Reach) -> bool {
    let id = |iri: &str| tx.lookup(NamedNodeRef::new_unchecked(iri).into());
    let open =
        |end: &TermPattern| !matches!(end, TermPattern::NamedNode(_) | TermPattern::Literal(_));
    let reads_anything = pattern.find(&mut |node| match node {
        Node::Pattern(GraphPattern::Service { .. }) => true,
        Node::Pattern(GraphPattern::Path {
            subject,
            path,
            object,
        }) => path.can_match_zero() && open(subject) && open(object),
        _ => false,
    });
    reads_anything
        || crate::dl::query::reads_of(pattern)
            .into_iter()
            .any(|(predicate, class)| {
                let Some(predicate) = predicate else {
                    return true;
                };
                let class = class.and_then(id).map(|class| class.raw());
                nrese_sparql::may_be_computed(predicate)
                    || id(predicate).is_none_or(|predicate| reach.holds(predicate.raw(), class))
            })
}
