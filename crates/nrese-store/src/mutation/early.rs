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
//! - **For the clauses alone.** The commit's own run starts from the base, over the whole request, as
//!   if none had run before it. So what a request leaves and whether it is accepted rest on its net
//!   change, and it may break a rule between two operations.

use std::sync::Arc;

use nrese_engine::{EngineError, Snapshot, Transaction};
use nrese_exec::Budget;
use nrese_rdf::NamedNodeRef;
use nrese_reasoner::delta::Interrupted;
use nrese_reasoner::eval::{GroundProgram, OperationStop, Reach};
use nrese_reasoner::ir::Violations;
use nrese_sparql::compat::names_default_graph;
use nrese_sparql_syntax::algebra::GraphPattern;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern};
use nrese_sparql_syntax::visit::Node;

use crate::dl::query::node_reads;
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
}

/// The early runs of one request.
pub(super) struct EarlyRuns {
    /// The base's ground program, where it is at hand.
    ground: Option<Arc<GroundProgram>>,
    last: Option<Left>,
    /// What the asserted changes since the last run may have moved, of those up to `asked`.
    reach: Reach,
    asked: Option<usize>,
}

impl EarlyRuns {
    pub(super) fn new(ground: Option<Arc<GroundProgram>>) -> Self {
        Self {
            ground,
            last: None,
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
        let ground = match &last {
            Some(last) => last.go_on(step, tx)?,
            None => {
                let (_, _, ground, _) = step.run(before.as_deref(), tx)?;
                tx.take_over_inferred();
                ground
            }
        };
        let state = tx.pending_snapshot_within(budget)?;
        let mark = tx.follow_changes();
        self.reach = Reach::default();
        self.asked = Some(mark);
        self.last = Some(Left {
            state,
            mark,
            ground: ground.or(before),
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
        let before = self.last.as_ref().map_or(tx.base(), |last| &last.state);
        match self.asked {
            Some(mark) => {
                let changes = tx.changes_since(mark).iter().copied();
                program.moved_by(ground, before, tx, changes, &mut self.reach);
            }
            None if tx.pending() == (0, 0) => return false,
            None => {
                let added = tx.inserted().map(|quad| (quad, true));
                let changes = added.chain(tx.deleted().map(|quad| (quad, false)));
                program.moved_by(ground, before, tx, changes, &mut self.reach);
            }
        }
        self.asked = Some(tx.follow_changes());
        !self.reach.is_empty() && may_read(pattern, tx, &self.reach)
    }

    /// The commit's own step over the whole request, in `tx`: [`apply_delta`] from the base, whose
    /// ground program `ground` is.
    pub(super) fn finish(
        self,
        step: &Step<'_>,
        ground: Option<&GroundProgram>,
        tx: &mut Transaction<'_>,
    ) -> Result<Done, Stopped> {
        // What they hold goes first: the run has the memory it would have without them.
        drop(self);
        tx.forget_inferred();
        Ok(step.run(ground, tx)?)
    }
}

impl Left {
    /// `step` over this state and what `tx` was given since: what it changes of the inferred
    /// statements, `tx` gets. The ground program, where it changed.
    fn go_on(
        &self,
        step: &Step<'_>,
        tx: &mut Transaction<'_>,
    ) -> Result<Option<Arc<GroundProgram>>, Stopped> {
        let mut since = tx.uncommitted_over(&self.state);
        since.charge_pending_to(Arc::clone(step.memory))?;
        for &(quad, added) in tx.changes_since(self.mark) {
            match added {
                true => since.try_insert_encoded(quad)?,
                false => since.try_remove_encoded(quad)?,
            };
        }
        let (_, _, ground, _) = step.run(self.ground.as_deref(), &mut since)?;
        for fact in since.inferred_deleted() {
            tx.remove_inferred(fact);
        }
        for fact in since.inferred_inserted() {
            tx.insert_inferred(fact);
        }
        tx.settle_inferred_since(self.mark);
        Ok(ground)
    }
}

/// Whether `pattern` may read a statement of `reach`, by `tx`'s ids. A predicate `tx` has no id for
/// may be a search's; one that may be computed reads statements it doesn't name; and a path that can
/// match no step between two open ends reads every node there is. A named graph is read as it is
/// stated, whatever is inferred; a variable for one may stand for the default graph, by a name other
/// stores have for it.
fn may_read(pattern: &GraphPattern, tx: &Transaction<'_>, reach: &Reach) -> bool {
    let id = |iri: &str| tx.lookup(NamedNodeRef::new_unchecked(iri).into());
    let open =
        |end: &TermPattern| !matches!(end, TermPattern::NamedNode(_) | TermPattern::Literal(_));
    let mut reads = Vec::new();
    // Each node with whether it stands in a graph named by an IRI.
    let mut nodes = vec![(Node::Pattern(pattern), false)];
    while let Some((node, mut named)) = nodes.pop() {
        match node {
            Node::Pattern(GraphPattern::Service { .. }) => return true,
            Node::Pattern(GraphPattern::Graph { name, .. }) => {
                named = matches!(name, NamedNodePattern::NamedNode(name)
                    if !names_default_graph(name.as_str()));
            }
            Node::Pattern(GraphPattern::Path {
                subject,
                path,
                object,
            }) if !named && path.can_match_zero() && open(subject) && open(object) => return true,
            _ => {}
        }
        node_reads(node, &mut reads);
        let moved = reads.drain(..).any(|(predicate, class)| {
            let Some(predicate) = predicate else {
                return !named;
            };
            let class = class.and_then(id).map(|class| class.raw());
            nrese_sparql::may_be_computed(predicate)
                || !named
                    && id(predicate).is_none_or(|predicate| reach.holds(predicate.raw(), class))
        });
        if moved {
            return true;
        }
        node.each_child(|child| nodes.push((child, named)));
    }
    false
}
