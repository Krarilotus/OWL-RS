//! Probe cursors: a snapshot's index read one pattern after another, each seek starting
//! where the last one landed ([`crate::index::cursor`]).
//!
//! Index joins, sideways probes, a worst-case-optimal join's checks and membership tests
//! read many small ranges of one shape, mostly in ascending key order. A [`ProbeCursor`]
//! answers each like [`Snapshot::quads_for_pattern_in`] does, without a search from the
//! root per run and pattern and without allocating per probe; [`ProbeCursor::seek`] is
//! the leapfrog step, reporting the next value a component takes where the pattern
//! doesn't match.
//!
//! Reads that expand equality classes, or that ask for the named graphs only, are
//! answered by the snapshot's own scans (each counted as a search from the root).

use std::ops::ControlFlow;

use super::Snapshot;
use crate::engine::{ReadModel, Stack, Version};
use crate::index::cursor::{SeekStats, StackCursor};
use crate::quad::{AccessPlan, EncodedQuad, GraphSelector, Permutation, QuadPattern};

/// The outcome of a [`ProbeCursor::seek`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seek {
    /// The pattern matches.
    Found,
    /// It doesn't; the smallest value above the asked one that the component takes
    /// among the matches of the pattern without it is this (raw id). Every value in
    /// between can be skipped.
    Next(u64),
    /// It doesn't, and no larger value of the component matches either.
    Exhausted,
    /// It doesn't; no next value is known (no index order ends with the component).
    Missing,
}

/// A read the cursors can't answer ([`ProbeCursor::unseekable`]).
enum Unseekable {
    /// It expands equality classes: its copies are made and charged as it goes.
    Expanding,
    /// It asks for the named graphs only: it expands nothing and charges nothing.
    Named,
}

/// Which positions of a pattern are bound (subject, predicate, object, graph), and the
/// component a leapfrog step asks for.
type Shape = ([bool; 4], usize);

/// A snapshot's index in one read model, read probe after probe (the module's docs).
pub struct ProbeCursor<'a> {
    snapshot: &'a Snapshot,
    model: ReadModel,
    /// What the model reads ([`Snapshot::data`]), and whether its patterns' constants are
    /// put in by their representatives: decided once, not per probe.
    data: &'a Version,
    canonical: bool,
    /// Per stack (asserted, inferred): a cursor in the permutation the last probe read.
    stacks: [Option<StackCursor<'a>>; 2],
    /// The order the last leapfrog step read, for its pattern's shape (which positions
    /// are bound, the component, whether the graph is): shapes repeat probe after probe.
    leapfrog: Option<(Shape, Option<Permutation>)>,
    stats: SeekStats,
}

impl Snapshot {
    /// A cursor reading this snapshot's matches in `model` one pattern after another
    /// ([`ProbeCursor`]).
    pub fn probe_cursor(&self, model: ReadModel) -> ProbeCursor<'_> {
        ProbeCursor {
            snapshot: self,
            model,
            data: self.data(model),
            canonical: matches!(
                self.read_pattern(model, &QuadPattern::all()),
                std::borrow::Cow::Owned(_)
            ),
            stacks: [None, None],
            leapfrog: None,
            stats: SeekStats::default(),
        }
    }
}

impl<'a> ProbeCursor<'a> {
    /// Calls `f` with each quad matching `pattern`: what
    /// [`Snapshot::quads_for_pattern_in`] yields, asserted matches first.
    pub fn for_each(&mut self, pattern: &QuadPattern, f: impl FnMut(EncodedQuad)) {
        self.for_each_until(pattern, f, || false);
    }

    /// [`Self::for_each`], where a read that expands equality classes ends once `stop` holds
    /// after a quad: its copies are made and charged as it goes, so nothing it would make after
    /// that quad is made or charged. Any other read, one of the named graphs only included,
    /// charges nothing and visits every match whatever `stop` says.
    pub fn for_each_until(
        &mut self,
        pattern: &QuadPattern,
        mut f: impl FnMut(EncodedQuad),
        stop: impl Fn() -> bool,
    ) {
        let normalised;
        let pattern = match self.canonical {
            true => {
                normalised = self.snapshot.read_pattern(self.model, pattern).into_owned();
                &normalised
            }
            false => pattern,
        };
        match self.unseekable_read(pattern) {
            Some(Unseekable::Expanding) => {
                let _ = self
                    .snapshot
                    .quads_for_pattern_in(self.model, pattern)
                    .try_for_each(|quad| {
                        f(quad);
                        match stop() {
                            true => ControlFlow::Break(()),
                            false => ControlFlow::Continue(()),
                        }
                    });
                return;
            }
            Some(Unseekable::Named) => {
                self.snapshot
                    .quads_for_pattern_in(self.model, pattern)
                    .for_each(f);
                return;
            }
            None => {}
        }
        let plan = AccessPlan::for_pattern(pattern);
        self.scan(&plan, |quad| {
            f(quad);
            true
        });
    }

    /// Whether some quad matches `pattern`: [`Snapshot::exists_in`].
    pub fn exists(&mut self, pattern: &QuadPattern) -> bool {
        let normalised;
        let pattern = match self.canonical {
            true => {
                normalised = self.snapshot.read_pattern(self.model, pattern).into_owned();
                &normalised
            }
            false => pattern,
        };
        if self.unseekable(pattern) {
            return self.snapshot.exists_in(self.model, pattern);
        }
        let plan = AccessPlan::for_pattern(pattern);
        if plan.exclude_default_graph {
            let mut found = false;
            self.scan(&plan, |_| {
                found = true;
                false
            });
            return found;
        }
        let mut found = false;
        self.first_each(&plan, |adapted| adapted.high, |_, _| found = true);
        found
    }

    /// The matches of `pattern` for planning: [`Snapshot::estimate_in`] (exact where no
    /// equality class is expanded), each run's range found from its finger.
    pub fn count(&mut self, pattern: &QuadPattern) -> u64 {
        let normalised;
        let pattern = match self.canonical {
            true => {
                normalised = self.snapshot.read_pattern(self.model, pattern).into_owned();
                &normalised
            }
            false => pattern,
        };
        if self.unseekable(pattern) {
            return self.snapshot.estimate_in(self.model, pattern);
        }
        let plan = AccessPlan::for_pattern(pattern);
        if plan.exclude_default_graph {
            return self.snapshot.estimate_in(self.model, pattern);
        }
        let mut count = 0;
        for (k, stack) in Stack::ALL.into_iter().enumerate() {
            if !self.model.includes(stack) {
                continue;
            }
            let index = self.data.stack(stack);
            let Some(adapted) = index.layout().adapt(&plan) else {
                continue;
            };
            let cursor = cursor(&mut self.stacks[k], index, adapted.permutation);
            count += cursor.count(&adapted.low, &adapted.high, &mut self.stats);
        }
        count
    }

    /// Appends the values `component` (subject 0, predicate 1, object 2) takes in the
    /// matches of `pattern`, ascending and distinct, where it is the pattern's only
    /// unbound position (the graph bound); `false`, nothing appended, otherwise.
    pub fn values(&mut self, pattern: &QuadPattern, component: usize, out: &mut Vec<u64>) -> bool {
        let normalised;
        let pattern = match self.canonical {
            true => {
                normalised = self.snapshot.read_pattern(self.model, pattern).into_owned();
                &normalised
            }
            false => pattern,
        };
        let GraphSelector::Exact(_) = pattern.graph else {
            return false;
        };
        let bound = [pattern.subject, pattern.predicate, pattern.object].map(|t| t.is_some());
        if bound[component] || (0..3).any(|c| c != component && !bound[c]) {
            return false;
        }
        // A graph-first order with `component` last.
        let permutation = match component {
            0 => Permutation::Gpos,
            1 => Permutation::Gosp,
            _ => Permutation::Gspo,
        };
        if self.unseekable(pattern) {
            return false;
        }
        let Some(plan) = AccessPlan::in_permutation(pattern, permutation) else {
            return false;
        };
        let start = out.len();
        let mut stacks = 0;
        for (k, stack) in Stack::ALL.into_iter().enumerate() {
            if !self.model.includes(stack) {
                continue;
            }
            let index = self.data.stack(stack);
            let Some(adapted) = index.layout().adapt(&plan) else {
                continue;
            };
            let before = out.len();
            let cursor = cursor(&mut self.stacks[k], index, adapted.permutation);
            cursor.scan(&adapted.low, &adapted.high, &mut self.stats, |key| {
                out.push(adapted.permutation.key_to_quad(key).components()[component]);
                true
            });
            stacks += usize::from(out.len() > before);
        }
        // Each stack's values ascend; the stacks are disjoint, so a value is in one.
        if stacks > 1 {
            out[start..].sort_unstable();
        }
        true
    }

    /// The leapfrog step: whether `pattern` matches, where `component` (subject 0,
    /// predicate 1, object 2) is bound in it; if not, the next value `component` takes
    /// among the matches with every other bound position as in `pattern`. Read in an
    /// index order whose bound prefix ends with `component`, where the layout has one.
    /// The graph's step is [`Self::seek_graph`].
    pub fn seek(&mut self, pattern: &QuadPattern, component: usize) -> Seek {
        debug_assert!(
            component < 3,
            "seek steps on subject, predicate or object; the graph's step is seek_graph"
        );
        let normalised;
        let pattern = match self.canonical {
            true => {
                normalised = self.snapshot.read_pattern(self.model, pattern).into_owned();
                &normalised
            }
            false => pattern,
        };
        let plan = match self.unseekable(pattern) {
            true => None,
            false => self.leapfrog_plan(pattern, component),
        };
        let Some(plan) = plan else {
            return match self.exists(pattern) {
                true => Seek::Found,
                false => Seek::Missing,
            };
        };
        // From the pattern's key up to the end of the prefix before `component`: the
        // first key there matches, or names the next value.
        let position = |permutation: Permutation| {
            permutation
                .order()
                .iter()
                .position(|&c| c == component)
                .expect("every component has a key position")
        };
        let (mut found, mut next) = (false, None::<u64>);
        let until = |adapted: &AccessPlan| {
            let mut high = adapted.low;
            high[position(adapted.permutation)..].fill(u64::MAX);
            high
        };
        self.first_each(&plan, until, |key, adapted| {
            if key <= adapted.high {
                found = true;
            } else {
                let value = key[position(adapted.permutation)];
                next = Some(next.map_or(value, |n| n.min(value)));
            }
        });
        match (found, next) {
            (true, _) => Seek::Found,
            (false, Some(value)) => Seek::Next(value),
            (false, None) => Seek::Exhausted,
        }
    }

    /// The leapfrog step on the graph: whether `pattern` matches, its graph bound; if not,
    /// the next graph among the matches with every other bound position as in `pattern`.
    /// Read in an order whose bound prefix ends with the graph: graph-first where the graph
    /// alone is bound, subject-predicate-object-graph where every position is; any other
    /// pattern is answered as found or missing. The range runs from the pattern's key
    /// through the last graph, widened in the plan's order before a layout reads it, so it
    /// keeps whole-graph ends ([`AccessPlan`]). Joins step on subject, predicate and
    /// object ([`Self::seek`]); this step is off their path.
    pub fn seek_graph(&mut self, pattern: &QuadPattern) -> Seek {
        let normalised;
        let pattern = match self.canonical {
            true => {
                normalised = self.snapshot.read_pattern(self.model, pattern).into_owned();
                &normalised
            }
            false => pattern,
        };
        let plan = match self.unseekable(pattern) {
            true => None,
            false => graph_seek_plan(pattern),
        };
        let Some(plan) = plan else {
            return match self.exists(pattern) {
                true => Seek::Found,
                false => Seek::Missing,
            };
        };
        let graph = |permutation: Permutation| {
            permutation
                .order()
                .iter()
                .position(|&c| c == 3)
                .expect("the graph has a key position")
        };
        let mut reach = plan;
        reach.high[graph(plan.permutation)..].fill(u64::MAX);
        let (mut found, mut next) = (false, None::<u64>);
        for (k, stack) in Stack::ALL.into_iter().enumerate() {
            if !self.model.includes(stack) {
                continue;
            }
            let index = self.data.stack(stack);
            let layout = index.layout();
            let (Some(adapted), Some(reach)) = (layout.adapt(&plan), layout.adapt(&reach)) else {
                continue;
            };
            debug_assert_eq!(adapted.permutation, reach.permutation, "one order read");
            let cursor = cursor(&mut self.stacks[k], index, reach.permutation);
            let Some(key) = cursor.first(&reach.low, &reach.high, &mut self.stats) else {
                continue;
            };
            if key <= adapted.high {
                found = true;
            } else {
                let value = key[graph(reach.permutation)];
                next = Some(next.map_or(value, |n| n.min(value)));
            }
        }
        match (found, next) {
            (true, _) => Seek::Found,
            (false, Some(value)) => Seek::Next(value),
            (false, None) => Seek::Exhausted,
        }
    }

    /// Calls `f` with each stack's first visible key in `[low, until(adapted)]` of
    /// `plan` adapted to the stack's layout (the stacks are disjoint, and their layouts
    /// may read in different orders, so keys of two stacks aren't compared).
    fn first_each(
        &mut self,
        plan: &AccessPlan,
        until: impl Fn(&AccessPlan) -> crate::quad::Key,
        mut f: impl FnMut(crate::quad::Key, &AccessPlan),
    ) {
        for (k, stack) in Stack::ALL.into_iter().enumerate() {
            if !self.model.includes(stack) {
                continue;
            }
            let index = self.data.stack(stack);
            let Some(adapted) = index.layout().adapt(plan) else {
                continue;
            };
            let high = until(&adapted);
            let cursor = cursor(&mut self.stacks[k], index, adapted.permutation);
            if let Some(key) = cursor.first(&adapted.low, &high, &mut self.stats) {
                f(key, &adapted);
            }
        }
    }

    /// [`leapfrog_plan`] for `pattern`, its order cached for the pattern's shape.
    fn leapfrog_plan(&mut self, pattern: &QuadPattern, component: usize) -> Option<AccessPlan> {
        let shape = (
            [
                pattern.subject.is_some(),
                pattern.predicate.is_some(),
                pattern.object.is_some(),
                pattern.graph != GraphSelector::Any,
            ],
            component,
        );
        let permutation = match self.leapfrog {
            Some((cached, permutation)) if cached == shape => permutation,
            _ => {
                let permutation = leapfrog_plan(pattern, component).map(|plan| plan.permutation);
                self.leapfrog = Some((shape, permutation));
                permutation
            }
        };
        AccessPlan::in_permutation(pattern, permutation?)
    }

    /// The seeks so far and how many searched a run from the root.
    pub fn stats(&self) -> SeekStats {
        self.stats
    }

    /// Reads the cursors can't answer: equality expanded, or the named graphs only.
    fn unseekable(&mut self, pattern: &QuadPattern) -> bool {
        self.unseekable_read(pattern).is_some()
    }

    /// [`Self::unseekable`], with which of the two the read is.
    fn unseekable_read(&mut self, pattern: &QuadPattern) -> Option<Unseekable> {
        let unseekable = match pattern.graph == GraphSelector::AnyNamed {
            true => Some(Unseekable::Named),
            false => self
                .snapshot
                .expanding(self.model, pattern)
                .map(|_| Unseekable::Expanding),
        };
        if unseekable.is_some() {
            self.stats.seeks += 1;
            self.stats.root_searches += 1;
        }
        unseekable
    }

    /// Calls `f` with each quad `plan` matches in the model's stacks while it returns
    /// true.
    fn scan(&mut self, plan: &AccessPlan, mut f: impl FnMut(EncodedQuad) -> bool) {
        for (k, stack) in Stack::ALL.into_iter().enumerate() {
            if !self.model.includes(stack) {
                continue;
            }
            let index = self.data.stack(stack);
            let Some(adapted) = index.layout().adapt(plan) else {
                continue;
            };
            let cursor = cursor(&mut self.stacks[k], index, adapted.permutation);
            let mut go = true;
            cursor.scan(&adapted.low, &adapted.high, &mut self.stats, |key| {
                let quad = adapted.permutation.key_to_quad(key);
                if adapted.exclude_default_graph && quad.graph.is_default_graph() {
                    return true;
                }
                go = f(quad);
                go
            });
            if !go {
                return;
            }
        }
    }
}

/// The stack's cursor in `permutation`, made anew where the last probe read another.
fn cursor<'a, 'c>(
    slot: &'c mut Option<StackCursor<'a>>,
    index: &'a crate::index::IndexVersion,
    permutation: Permutation,
) -> &'c mut StackCursor<'a> {
    if slot
        .as_ref()
        .is_none_or(|cursor| cursor.permutation() != permutation)
    {
        *slot = Some(StackCursor::new(index, permutation));
    }
    slot.as_mut().expect("set above")
}

/// The plan of a leapfrog step on the graph of `pattern` ([`ProbeCursor::seek_graph`]),
/// where an order's bound prefix ends with the graph: GSPO for a pattern binding the graph
/// alone, SPOG for one binding every position.
fn graph_seek_plan(pattern: &QuadPattern) -> Option<AccessPlan> {
    let GraphSelector::Exact(_) = pattern.graph else {
        return None;
    };
    let permutation = match [pattern.subject, pattern.predicate, pattern.object] {
        [None, None, None] => Permutation::Gspo,
        [Some(_), Some(_), Some(_)] => Permutation::Spog,
        _ => return None,
    };
    AccessPlan::in_permutation(pattern, permutation)
}

/// An access plan for `pattern` in an order whose bound prefix ends with `component`
/// (then a key past the pattern's range with the same prefix before `component` names
/// the next value it takes), if one exists and both layouts can read it.
fn leapfrog_plan(pattern: &QuadPattern, component: usize) -> Option<AccessPlan> {
    const GRAPH_FIRST: [Permutation; 4] = [
        Permutation::Gspo,
        Permutation::Gpos,
        Permutation::Gosp,
        Permutation::Gpso,
    ];
    const GRAPH_LAST: [Permutation; 3] = [Permutation::Spog, Permutation::Posg, Permutation::Ospg];
    let candidates: &[Permutation] = match pattern.graph {
        GraphSelector::Exact(_) => &GRAPH_FIRST,
        GraphSelector::Any => &GRAPH_LAST,
        GraphSelector::AnyNamed => return None,
    };
    let bound = [
        pattern.subject.is_some(),
        pattern.predicate.is_some(),
        pattern.object.is_some(),
        pattern.graph != GraphSelector::Any,
    ];
    candidates.iter().find_map(|&permutation| {
        let order = permutation.order();
        let prefix = order.iter().take_while(|&&c| bound[c]).count();
        let last = prefix.checked_sub(1).map(|i| order[i]);
        if last != Some(component) {
            return None;
        }
        AccessPlan::in_permutation(pattern, permutation).filter(|plan| !plan.exclude_default_graph)
    })
}
