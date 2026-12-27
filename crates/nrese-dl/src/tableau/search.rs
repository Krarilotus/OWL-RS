//! The search (docs/design/owl2-dl.md §6, "search"): one step is saturation, then the
//! ≥-rule, then at-most merges, then a disjunctive choice; a clash backtracks. Where none
//! of them has work left, the ≥-rule looks at every node once more: only then is the graph
//! a model.
//!
//! - **Branch points** save the tables' lengths; a backtrack cuts back to them and undoes
//!   the trail. Nothing is copied.
//! - **Dependency-directed backjumping:** a clash jumps to the newest branch point its
//!   dependency set holds; the levels in between are skipped. Switched off, every clash
//!   goes to the newest branch point (chronological backtracking).
//! - **Semantic branching:** after an alternative failed, the later ones are taken with
//!   its negation, by what its clash depended on besides this branch point.
//! - **Boolean constraint propagation:** a disjunct whose negation holds is dropped; a
//!   disjunction with one disjunct left is asserted without a branch point.

use std::time::Instant;

use super::depset::DepSetId;
use super::engine::{Engine, Lit, Step, Stop, proof};
use super::graph::{Annot, NONE};
use super::program::ConceptId;

/// Where a run's test goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Site {
    /// No test: the ontology's consistency.
    Nothing,
    /// A fresh root.
    Fresh,
    /// An individual's root, by its index.
    Individual(u32),
}

/// A run's test: concepts asserted and refuted at one root.
#[derive(Debug, Clone)]
pub struct Seed {
    pub site: Site,
    pub positive: Vec<ConceptId>,
    pub negative: Vec<ConceptId>,
}

impl Seed {
    /// No test.
    pub fn none() -> Self {
        Self {
            site: Site::Nothing,
            positive: Vec::new(),
            negative: Vec::new(),
        }
    }
}

/// Why a resumed run stops: it would have to undo a choice of the base it was resumed
/// from.
pub const FLOOR: &str = "a choice of the base would have to be undone";

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// A clash-free graph no rule applies to.
    Model,
    /// Every branch clashed.
    Refuted,
    GaveUp(String),
}

impl<'p> Engine<'p> {
    /// Roots for the individuals, the test and the assertions, at level 0.
    pub fn init(&mut self, seed: &Seed) -> Step<()> {
        for i in 0..self.p.individuals.len() as u32 {
            let n = self.new_node(NONE, i)?;
            self.roots.push(n);
        }
        self.init_probe(seed)?;
        self.init_assertions()
    }

    /// The test's root and concepts; an existing root carries its merge dependencies.
    pub fn init_probe(&mut self, seed: &Seed) -> Step<()> {
        let at = match seed.site {
            Site::Fresh => self.new_node(NONE, NONE)?,
            Site::Individual(i) => self.roots[i as usize],
            Site::Nothing if self.p.individuals.is_empty() => {
                // A model has at least one element (the calculus's non-empty ABox).
                self.new_node(NONE, NONE)?;
                NONE
            }
            Site::Nothing => NONE,
        };
        self.probe = at;
        // A retained state's individual may already be merged. Keep the original
        // probe root for label provenance, but assert on its current representative
        // with the merge dependencies so a model-only clash can fall back.
        let (at, dep) = match seed.site {
            Site::Individual(_) => self.canonical(at),
            _ => (at, DepSetId::EMPTY),
        };
        for &c in &seed.positive {
            self.assert(Lit::Concept(c, at), dep, proof::ASSERTED)?;
        }
        for &c in &seed.negative {
            self.add_negative(at, c, dep, proof::ASSERTED)?;
        }
        Ok(())
    }

    /// The assertions on the individuals' roots.
    fn init_assertions(&mut self) -> Step<()> {
        let a = &self.p.assertions;
        for &(c, i) in &a.concepts {
            let lit = Lit::Concept(c, self.roots[i as usize]);
            self.assert(lit, DepSetId::EMPTY, proof::ASSERTED)?;
        }
        for &(r, i, j) in &a.roles {
            let lit = Lit::Role(r, self.roots[i as usize], self.roots[j as usize]);
            self.assert(lit, DepSetId::EMPTY, proof::ASSERTED)?;
        }
        for &(i, j) in &a.different {
            let (x, y) = (self.roots[i as usize], self.roots[j as usize]);
            self.add_inequality(x, y, DepSetId::EMPTY, proof::ASSERTED)?;
        }
        for &(i, j) in &a.same {
            let lit = Lit::Equal(self.roots[i as usize], self.roots[j as usize], Annot::NONE);
            self.assert(lit, DepSetId::EMPTY, proof::ASSERTED)?;
        }
        let literals = self.literal_nodes()?;
        for &(r, i, l) in &self.p.assertions.data {
            let lit = Lit::Role(r, self.roots[i as usize], literals[l as usize]);
            self.assert(lit, DepSetId::EMPTY, proof::ASSERTED)?;
        }
        Ok(())
    }

    /// Runs to a model, a refutation or a stop.
    pub fn run(&mut self, seed: &Seed) -> End {
        self.run_with_checkpoint(seed, None)
    }

    /// Optionally retain the first saturated state, before any search choice.
    pub(super) fn run_with_checkpoint(
        &mut self,
        seed: &Seed,
        checkpoint: Option<&mut Option<Engine<'p>>>,
    ) -> End {
        if self.refuted() {
            return End::Refuted;
        }
        if let Err(stop) = self.init(seed) {
            return match stop {
                Stop::Clash(_) => End::Refuted,
                Stop::GaveUp(why) | Stop::Abandon(_, why) => End::GaveUp(why),
            };
        }
        self.search_with_checkpoint(None, checkpoint)
    }

    /// Adds a test to a state a run left (a base, [`super::probe::Base`]) and runs on:
    /// the base's choices stay below [`Engine::floor`].
    pub fn resume(&mut self, seed: &Seed) -> End {
        if self.refuted() {
            return End::Refuted;
        }
        let first = self.init_probe(seed).err();
        self.search(first)
    }

    /// The class sizes refute the program: no model, whatever the test.
    fn refuted(&self) -> bool {
        self.config.counting && self.p.refuted.is_some()
    }

    /// The search from the state as it is (`first`: a stop already met).
    pub fn search(&mut self, first: Option<Stop>) -> End {
        self.search_with_checkpoint(first, None)
    }

    fn search_with_checkpoint(
        &mut self,
        mut first: Option<Stop>,
        mut checkpoint: Option<&mut Option<Engine<'p>>>,
    ) -> End {
        // Why a branch was abandoned, if one was: a refutation is then no answer.
        let mut abandoned: Option<String> = None;
        loop {
            let stop = match first.take() {
                Some(stop) => stop,
                None => match self.step(&mut checkpoint) {
                    Ok(true) => continue,
                    Ok(false) => {
                        if self.config.check_retraction {
                            self.check_decided();
                        }
                        return End::Model;
                    }
                    Err(stop) => stop,
                },
            };
            let dep = match stop {
                Stop::GaveUp(why) => return End::GaveUp(why),
                Stop::Clash(dep) => dep,
                Stop::Abandon(dep, why) => {
                    abandoned.get_or_insert(why);
                    dep
                }
            };
            match self.backtrack(dep) {
                Ok(true) => {}
                Ok(false) => {
                    return match abandoned {
                        Some(why) => End::GaveUp(why),
                        None => End::Refuted,
                    };
                }
                Err(why) => return End::GaveUp(why),
            }
        }
    }

    /// One round; `false` when nothing is left to do.
    fn step(&mut self, checkpoint: &mut Option<&mut Option<Engine<'p>>>) -> Step<bool> {
        self.check_time()?;
        self.check_memory()?;
        self.saturate()?;
        if let Some(checkpoint) = checkpoint.take() {
            *checkpoint = Some(self.clone());
            self.check_time()?;
        }
        self.check_data()?;
        if self.apply_keys()? {
            return Ok(true);
        }
        if self.apply_ni()? {
            return Ok(true);
        }
        if !self.config.disjunctions_first && self.expand_at_least()? {
            return Ok(true);
        }
        if self.at_most()? {
            return Ok(true);
        }
        let started = Instant::now();
        let chose = self.choose();
        self.stats.search += started.elapsed();
        if chose? {
            return Ok(true);
        }
        if self.config.disjunctions_first && self.expand_at_least()? {
            return Ok(true);
        }
        // No rule is left to apply, as far as the changes tell. A model needs more: every
        // node has the neighbours its at-least restrictions ask for (JAIR 2009, Table 5). So
        // the ≥-rule looks at each once more, and the search goes on if it adds one.
        self.blocking.expand_from = 0;
        self.expand_at_least()
    }

    /// The first open disjunction: asserted if one disjunct is left, else a branch point.
    fn choose(&mut self) -> Step<bool> {
        while let Some(at) = self.reopen.pop() {
            self.reopened_low = self.reopened_low.min(at);
            if (at as usize) < self.pending.len()
                && let Some(step) = self.decide(at as usize)
            {
                return step;
            }
        }
        if self.config.conflict_order
            && let Some(at) = self.most_active()
            && let Some(step) = self.decide(at)
        {
            // Decided in place: the scan below skips it later, as satisfied.
            return step;
        }
        let mut at = self.pending_open as usize;
        while at < self.pending.len() {
            let here = at;
            at += 1;
            match self.decide(here) {
                Some(step) => return step,
                None => {
                    if here == self.pending_open as usize {
                        self.pending_open = at as u32;
                    }
                }
            }
        }
        Ok(false)
    }

    /// The pending disjunction at `at`: `None` if it no longer needs a choice (a node of
    /// it merged away, or a disjunct holds), else asserted (one disjunct left), a clash
    /// (none left) or a branch point.
    fn decide(&mut self, at: usize) -> Option<Step<bool>> {
        if self.pending_dead[at] {
            return None;
        }
        let pend = self.pending[at];
        let clause = &self.p.clauses[pend.clause as usize];
        let bind = &self.bindings[pend.bind as usize..pend.bind as usize + clause.vars as usize];
        if bind.iter().any(|&n| !self.g.live(n)) {
            // A merged node's facts were copied, and fire again at the target.
            return None;
        }
        let bind: Vec<u32> = bind.to_vec();
        let mut dep = pend.dep;
        let annotation = clause.annotation;
        let mut open = Vec::new();
        for (i, &h) in clause.head.iter().enumerate() {
            let lit = self.lit(h, &bind, annotation);
            match self.holds(lit) {
                Ok(true) => return None,
                Ok(false) => open.push((lit, i as u8)),
                Err(refuted) => dep = self.deps.union(dep, refuted),
            }
        }
        let source = clause.source;
        Some(match open.len() {
            0 => Err(self.clash(dep, DepSetId::EMPTY)),
            1 => self.assert(open[0].0, dep, source).map(|()| true),
            _ => {
                self.order_disjuncts(pend.clause, &mut open);
                let (alternatives, heads) = open.into_iter().unzip();
                self.branch_on_clause(alternatives, dep, pend.clause, heads, at as u32)
                    .map(|()| true)
            }
        })
    }

    /// The open pending disjunction (an index past the cursor, among the next few
    /// thousand) whose clause is the most active, if any has activity.
    fn most_active(&mut self) -> Option<usize> {
        const WINDOW: usize = 4096;
        let start = self.pending_open as usize;
        let end = self.pending.len().min(start + WINDOW);
        let mut best: Option<(u32, usize)> = None;
        for at in start..end {
            let pend = self.pending[at];
            let a = self
                .activity
                .get(pend.clause as usize)
                .copied()
                .unwrap_or(0);
            if a == 0 || best.is_some_and(|(b, _)| b >= a) {
                continue;
            }
            let clause = &self.p.clauses[pend.clause as usize];
            let bind =
                &self.bindings[pend.bind as usize..pend.bind as usize + clause.vars as usize];
            if bind.iter().any(|&n| !self.g.live(n)) {
                continue;
            }
            let bind: Vec<u32> = bind.to_vec();
            let annotation = clause.annotation;
            let heads = clause.head.clone();
            let satisfied = heads
                .iter()
                .any(|&h| matches!(self.holds(self.lit(h, &bind, annotation)), Ok(true)));
            if !satisfied {
                best = Some((a, at));
            }
        }
        best.map(|(_, at)| at)
    }

    /// The order to try a clause's open disjuncts in: those that failed less often first,
    /// the clause's order on ties (HermiT's disjunct learning, Glimm et al., JAR 2014,
    /// `GroundDisjunctionHeader`). HermiT also groups the disjuncts first (at-least
    /// restrictions over a negated concept first, over others last); in the A/B (5 October
    /// 2026) the whole grouping made DL-623 and the wine ontology branch several times as
    /// often, its second half the wine ontology, and DL-664 run out of time, while neither
    /// changed DL-202 to DL-209. Learning acts only once a disjunct has failed.
    fn order_disjuncts(&mut self, clause: u32, open: &mut [(Lit, u8)]) {
        if !self.config.disjunct_learning {
            return;
        }
        let heads = &self.p.clauses[clause as usize].head;
        if self.failures.len() <= clause as usize {
            self.failures.resize(clause as usize + 1, Vec::new());
        }
        let failures = &mut self.failures[clause as usize];
        if failures.len() < heads.len() {
            failures.resize(heads.len(), 0);
        }
        let failures = &self.failures[clause as usize];
        open.sort_by_key(|&(_, i)| failures[i as usize]);
    }

    /// Takes the next alternative of the newest branch point.
    pub fn take_alternative(&mut self) -> Step<()> {
        let Some(frame) = self.frames.last() else {
            return Ok(());
        };
        let level = frame.id;
        let lit = frame.alternatives[frame.next];
        let (premise, failed) = (frame.premise, frame.failed);
        let tried: Vec<Lit> = frame.alternatives[..frame.next].to_vec();
        let semantic = frame.semantic;
        let single = self.deps.single(level);
        let dep = self.deps.union(premise, single);
        self.assert(lit, dep, proof::CHOICE)?;
        if self.config.semantic_branching && semantic {
            for t in tried {
                self.negate(t, failed)?;
            }
        }
        Ok(())
    }

    /// Raises the activity of the clauses whose choices `dep` holds.
    fn bump(&mut self, dep: DepSetId) {
        for level in self.deps.points(dep) {
            let Some(frame) = self.frame_of(level).map(|i| &self.frames[i]) else {
                continue;
            };
            if frame.clause == NONE {
                continue;
            }
            let c = frame.clause as usize;
            if self.activity.len() <= c {
                self.activity.resize(c + 1, 0);
            }
            self.activity[c] = self.activity[c].saturating_add(1);
        }
    }

    /// `frame` leaves the stack with its disjunction undecided (exhausted, or retracted
    /// with a culprit): the disjunction is open again. The scan can't be relied on to find
    /// it: a frame decided again on top keeps its disjunction's old place, behind the scan
    /// position it saved (fuzz seed 700160, case 144: popped exhausted, and the retraction
    /// below reopened only the disjunctions binding the nodes it touched). `decide` passes
    /// over one that is satisfied, dead or merged away.
    pub(super) fn abandon_frame(&mut self, frame: &super::engine::Frame) {
        if frame.disjunction != NONE {
            self.reopen.push(frame.disjunction);
        }
    }

    /// The stack position of level `level`'s frame, if it is on the stack.
    pub(super) fn frame_of(&self, level: u32) -> Option<usize> {
        self.frames.binary_search_by_key(&level, |f| f.id).ok()
    }

    /// Backtracks from a clash with `dep`; `false` if no branch point is left to try.
    fn backtrack(&mut self, mut dep: DepSetId) -> Result<bool, String> {
        let started = Instant::now();
        if self.config.conflict_order {
            self.bump(dep);
        }
        let out = loop {
            let Some(top) = self.frames.last().map(|f| f.id) else {
                break Ok(false);
            };
            let k = if self.config.backjumping {
                match self.deps.max(dep) {
                    Some(k) => k.min(top),
                    None => break Ok(false),
                }
            } else {
                top
            };
            if self.floor > 0 && k <= self.floor {
                // The clash needs a choice of the base undone: not this run's to decide.
                break Err(FLOOR.into());
            }
            // Dynamic backtracking: `k` retracted alone, its disjunction re-decided on top.
            if self.config.dynamic_backtracking && !self.dynamic_off && k < top {
                match self.retract_culprit(dep, k) {
                    Some(Ok(())) => break Ok(true),
                    Some(Err(Stop::Clash(d) | Stop::Abandon(d, _))) => {
                        dep = d;
                        continue;
                    }
                    Some(Err(Stop::GaveUp(why))) => break Err(why),
                    None => {}
                }
            }
            if self.last_retraction > k {
                // A retraction since `k`'s checkpoint killed facts below its mark, and what
                // redid them (the retracted choice made again on top, the disjunctions it
                // reopened) lies above: restoring the checkpoint would keep the one without
                // the other (fuzz seed 131, case 138: a re-decided choice lost, a model
                // without it). The search starts again from its first branch point as it
                // was before any retraction, without dynamic backtracking.
                let Some(point) = self.restart_point.take() else {
                    break Err("a restart found no branch point to start from".into());
                };
                let first = self.frames.partition_point(|f| f.id <= self.floor);
                self.frames.truncate(first);
                self.restore(&point);
                self.dynamic_off = true;
                self.last_retraction = 0;
                self.stats.restarts += 1;
                break Ok(true);
            }
            // The frames up to level `k` stay (`k` itself, the culprit, on top).
            let keep = self.frames.partition_point(|f| f.id <= k);
            let skipped = self.frames.len() - keep;
            if skipped > 0 {
                self.stats.backjumps += 1;
                self.stats.levels_skipped += skipped as u64;
            }
            self.frames.truncate(keep);
            let rest = if self.config.backjumping {
                self.deps.without(dep, k)
            } else {
                self.deps.prefix(k - 1)
            };
            let Some(frame) = self.frames.last_mut() else {
                break Ok(false);
            };
            let failed = self.deps.union(frame.failed, rest);
            frame.failed = failed;
            if frame.clause != NONE {
                // The alternative taken failed: it goes further back next time.
                let (clause, head) = (frame.clause as usize, frame.heads[frame.next]);
                if let Some(count) = self
                    .failures
                    .get_mut(clause)
                    .and_then(|c| c.get_mut(head as usize))
                {
                    *count = count.saturating_add(1);
                }
            }
            frame.next += 1;
            let frame = frame.clone();
            self.restore(&frame);
            if frame.next < frame.alternatives.len() {
                match self.take_alternative() {
                    Ok(()) => break Ok(true),
                    Err(Stop::Clash(d) | Stop::Abandon(d, _)) => {
                        dep = d;
                        continue;
                    }
                    Err(Stop::GaveUp(why)) => break Err(why),
                }
            }
            // Every alternative failed: the clash is the disjunction's.
            dep = if self.config.backjumping {
                self.deps.union(frame.premise, frame.failed)
            } else {
                self.deps.prefix(k - 1)
            };
            self.frames.pop();
            // A truncation further back restores a queue from before it; a retraction
            // (dynamic backtracking) keeps this one.
            self.abandon_frame(&frame);
        };
        self.stats.search += started.elapsed();
        out
    }

    /// A point to come back to: the state as it is, with its queues processed (as a
    /// run leaves it, or a branch point finds it).
    pub fn checkpoint(&self) -> super::engine::Frame {
        super::engine::Frame {
            // A point to roll back to, not a branch point: no level of its own.
            id: 0,
            mark: self.g.mark(),
            pending: self.pending.len() as u32,
            bindings: self.bindings.len() as u32,
            pending_open: self.pending_open,
            ni_pending: self.ni.pending.len() as u32,
            ni_open: self.ni.open,
            semantic: false,
            alternatives: Vec::new(),
            clause: NONE,
            heads: Vec::new(),
            disjunction: NONE,
            next: 0,
            premise: DepSetId::EMPTY,
            failed: DepSetId::EMPTY,
            reopen: self.reopen.clone(),
            refire: self.refire.clone(),
        }
    }

    /// Back to `point` (taken with `frames` branch points open): what a test added since
    /// is cut away and its changes undone through the trail, as a backtrack does.
    pub fn rollback(&mut self, point: &super::engine::Frame, frames: usize) {
        self.frames.truncate(frames);
        self.restore(point);
        self.probe = NONE;
    }

    /// Cuts everything back to the state the branch point was opened in.
    fn restore(&mut self, frame: &super::engine::Frame) {
        self.g.cut(&frame.mark);
        self.pending.truncate(frame.pending as usize);
        self.pending_dead.truncate(frame.pending as usize);
        // The redoing a retraction before the point queued, as it was then (`backtrack`
        // never restores a point older than a retraction).
        self.refire.clone_from(&frame.refire);
        self.reopen.clone_from(&frame.reopen);
        self.bindings.truncate(frame.bindings as usize);
        self.pending_open = frame.pending_open;
        self.ni.pending.truncate(frame.ni_pending as usize);
        self.ni.open = frame.ni_open;
        // The queues were empty when the branch point was opened.
        self.done.nodes = frame.mark.nodes;
        self.done.unary = frame.mark.unary;
        self.done.edges = frame.mark.edges;
        self.done.equalities = frame.mark.equalities;
        // What the datatype stage checked before the branch point stays checked.
        let d = &mut self.data_done;
        d.unary = d.unary.min(frame.mark.unary);
        d.negatives = d.negatives.min(frame.mark.negatives);
        d.inequalities = d.inequalities.min(frame.mark.inequalities);
    }
}
