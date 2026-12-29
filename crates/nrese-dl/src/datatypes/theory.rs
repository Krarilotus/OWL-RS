//! The datatype theory (docs/design/owl2-dl.md, "The datatype theory"): whether data
//! variables, each constrained by literals and data ranges of either polarity and some
//! pairwise unequal, can take values, solved per connected component of the
//! inequalities.
//!
//! - A variable's values are the intersection of its ranges and the complements of its
//!   negated ones (`ValueSet`s, exact or bounded both ways: `ranges.rs`).
//! - The data domain may hold values outside the datatype map, as many as a model needs. A
//!   variable each constraint of which certainly holds all of those takes one, or as many as
//!   are asked for: it never clashes for want of a value of the map.
//! - A component needs distinct values where variables are unequal. A variable with at
//!   least as many values as the component has variables always finds one; the others
//!   (few values, listed) are searched, smallest first. Before the search, a set of
//!   pairwise unequal variables whose values together are fewer is a clash at once.
//! - **A clash carries the dependency sets of the constraints it used**: for one
//!   variable, a minimal subset of its constraints (by deletion); for a component, those
//!   of the searched variables and the inequalities between them. Backjumping over a
//!   choice only a facet combination refutes stays sound.
//! - Where a set is only bounded (`Eval::approximate`, `Eval::limited`), a clash found with
//!   its superset is a clash, and a solution that relied on it is reported, by the kind
//!   of the bound: outside OWL 2 DL (`approximate`) or a resource limit (`limited`).
//! - The search for distinct values is exact: it runs until it decides, or until the
//!   operation's deadline or cancellation stops it ([`Verdict::Stopped`]).

use std::collections::{HashMap, HashSet};

use nrese_owl::DataRange;
use nrese_xsd::owl::{Value, ValueSet};

use super::ranges::{Eval, Ranges};
use crate::tableau::depset::{DepSetId, DepSets};

/// A data variable of the theory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DataVar(pub u32);

/// The answer for a component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The variables can take values; `approximate`, `limited`: only as far as bounded
    /// ranges tell (why: outside OWL 2 DL, a resource limit), so not an answer for a
    /// model.
    Sat {
        approximate: Option<String>,
        limited: Option<String>,
    },
    /// No values: the union of what the clash depends on.
    Clash(DepSetId),
    /// The operation stopped the search (its deadline passed, or it was cancelled).
    Stopped,
}

#[derive(Debug, Clone, Copy)]
struct Constraint {
    range: nrese_owl::RangeId,
    positive: bool,
    dep: DepSetId,
}

/// A component's inequalities over its own indexes.
struct Local {
    edges: Vec<(usize, usize, DepSetId)>,
    adjacent: Vec<HashSet<usize>>,
}

impl Local {
    /// A set of pairwise unequal variables, greedily by degree.
    fn clique(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.adjacent.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.adjacent[i].len()));
        let mut clique: Vec<usize> = Vec::new();
        for i in order {
            if clique.iter().all(|c| self.adjacent[i].contains(c)) {
                clique.push(i);
            }
        }
        clique
    }
}

/// How many assignments the search tries between two looks at whether to stop.
const STOP_EVERY: u64 = 4096;

/// Constraints over data variables.
#[derive(Debug, Clone, Default)]
pub struct DatatypeTheory {
    constraints: Vec<Vec<Constraint>>,
    unequal: Vec<(u32, u32, DepSetId)>,
}

/// A variable's values: the superset decides clashes, the subset certainty.
struct Values {
    over: ValueSet,
    under: ValueSet,
    /// Whether every constraint certainly holds all values outside the datatype map.
    outside: bool,
    approximate: Option<String>,
    limited: Option<String>,
}

impl DatatypeTheory {
    pub fn clear(&mut self) {
        self.constraints.clear();
        self.unequal.clear();
    }

    pub fn var(&mut self) -> DataVar {
        let id = self.constraints.len() as u32;
        self.constraints.push(Vec::new());
        DataVar(id)
    }

    /// `var` is in `range` (`positive`) or not.
    pub fn add_range(
        &mut self,
        var: DataVar,
        range: nrese_owl::RangeId,
        positive: bool,
        dep: DepSetId,
    ) {
        self.constraints[var.0 as usize].push(Constraint {
            range,
            positive,
            dep,
        });
    }

    /// `a` and `b`, two variables, differ (the tableau clashes on a value unequal to itself).
    pub fn add_not_equal(&mut self, a: DataVar, b: DataVar, dep: DepSetId) {
        debug_assert_ne!(a, b, "two variables");
        self.unequal.push((a.0, b.0, dep));
    }

    /// The inequalities within `component`, over the component's indexes.
    fn local(&self, component: &[DataVar]) -> Local {
        let index: HashMap<u32, usize> = component
            .iter()
            .enumerate()
            .map(|(i, v)| (v.0, i))
            .collect();
        let mut local = Local {
            edges: Vec::new(),
            adjacent: vec![HashSet::new(); component.len()],
        };
        for &(a, b, d) in &self.unequal {
            if let (Some(&i), Some(&j)) = (index.get(&a), index.get(&b)) {
                local.edges.push((i, j, d));
                local.adjacent[i].insert(j);
                local.adjacent[j].insert(i);
            }
        }
        local
    }

    fn values(constraints: &[Constraint], ranges: &Ranges) -> Values {
        let mut v = Values {
            over: ValueSet::all(),
            under: ValueSet::all(),
            outside: true,
            approximate: None,
            limited: None,
        };
        for c in constraints {
            let eval: Eval = ranges.eval(c.range).clone();
            let eval = if c.positive { eval } else { eval.not() };
            v.outside &= eval.foreign_under;
            if v.over.combines(&eval.over) {
                v.over = v.over.intersection(&eval.over);
            } else {
                // Past the patterns one set holds: the superset without this constraint.
                v.limited
                    .get_or_insert_with(|| super::ranges::TOO_MANY_PATTERNS.into());
            }
            if v.under.combines(&eval.under) {
                v.under = v.under.intersection(&eval.under);
            } else {
                v.under = ValueSet::empty();
                v.limited
                    .get_or_insert_with(|| super::ranges::TOO_MANY_PATTERNS.into());
            }
            if v.approximate.is_none() {
                v.approximate = eval.approximate;
            }
            if v.limited.is_none() {
                v.limited = eval.limited;
            }
        }
        if v.outside {
            v.over = ValueSet::all();
        }
        // Exact sets show it themselves.
        if (v.approximate.is_some() || v.limited.is_some())
            && Self::asked_both_ways(constraints, ranges)
        {
            v.over = ValueSet::empty();
        }
        v
    }

    /// Whether `constraints` ask for a value in a range and not in it, through complements,
    /// intersections and what is in none of a union: there is none, whatever the range holds.
    fn asked_both_ways(constraints: &[Constraint], ranges: &Ranges) -> bool {
        // Where nothing is denied and no range holds a denial, as with a date under its range.
        let plain = |c: &Constraint| {
            let range = ranges.get(c.range);
            c.positive && !matches!(range, DataRange::Not(_) | DataRange::And(_))
        };
        if constraints.iter().all(plain) {
            return false;
        }
        let mut asked = HashMap::new();
        let mut left: Vec<_> = (constraints.iter())
            .map(|c| (c.range, c.positive))
            .collect();
        while let Some((range, positive)) = left.pop() {
            match asked.insert(range, positive) {
                Some(before) if before != positive => return true,
                Some(_) => continue,
                None => {}
            }
            match (ranges.get(range), positive) {
                (DataRange::Not(of), _) => left.push((*of, !positive)),
                (DataRange::And(of), true) | (DataRange::Or(of), false) => {
                    left.extend(of.iter().map(|&part| (part, positive)));
                }
                _ => {}
            }
        }
        false
    }

    /// A minimal subset of `constraints` whose values are still empty, by deletion: the
    /// union of their dependencies. Of a range asked both ways the subset asks so too: that
    /// surely has no value, while one that only looks empty may have one outside the map.
    fn empty_core(constraints: &[Constraint], ranges: &Ranges, deps: &mut DepSets) -> DepSetId {
        let both_ways = Self::asked_both_ways(constraints, ranges);
        let empty = |some: &[Constraint]| {
            if both_ways {
                Self::asked_both_ways(some, ranges)
            } else {
                Self::values(some, ranges).over.is_empty()
            }
        };
        let mut kept: Vec<Constraint> = constraints.to_vec();
        if kept.len() <= 24 {
            let mut i = 0;
            while i < kept.len() {
                let mut without = kept.clone();
                without.remove(i);
                if empty(&without) {
                    kept = without;
                } else {
                    i += 1;
                }
            }
        }
        kept.iter()
            .fold(DepSetId::EMPTY, |acc, c| deps.union(acc, c.dep))
    }

    /// Whether the variables of `component` can take values; the search for distinct
    /// values asks `stop` from time to time whether to give up.
    pub fn check_until(
        &self,
        component: &[DataVar],
        ranges: &Ranges,
        deps: &mut DepSets,
        stop: &dyn Fn() -> bool,
    ) -> Verdict {
        let n = component.len() as u64;
        let mut approximate: Option<String> = None;
        let mut limited: Option<String> = None;
        let mut vars: Vec<(&[Constraint], Values)> = Vec::with_capacity(component.len());
        for &DataVar(v) in component {
            let constraints = self.constraints[v as usize].as_slice();
            let values = Self::values(constraints, ranges);
            if values.over.is_empty() {
                return Verdict::Clash(Self::empty_core(constraints, ranges, deps));
            }
            vars.push((constraints, values));
        }
        let local = self.local(component);
        // A variable is certain if its subset has a value for everyone, uncertain
        // otherwise where it is approximated.
        for (_, values) in &vars {
            if !values.outside && !values.under.count().at_least(n.max(1)) {
                if values.approximate.is_some() {
                    approximate = approximate.or_else(|| values.approximate.clone());
                }
                if values.limited.is_some() {
                    limited = limited.or_else(|| values.limited.clone());
                }
            }
        }
        if n <= 1 {
            return Verdict::Sat {
                approximate,
                limited,
            };
        }
        // The dependencies of a set of variables' constraints and inequalities.
        let core = |within: &dyn Fn(usize) -> bool, deps: &mut DepSets| {
            let mut d = DepSetId::EMPTY;
            for (i, (constraints, _)) in vars.iter().enumerate() {
                if within(i) {
                    for c in *constraints {
                        d = deps.union(d, c.dep);
                    }
                }
            }
            for &(a, b, e) in &local.edges {
                if within(a) && within(b) {
                    d = deps.union(d, e);
                }
            }
            d
        };
        // Pairwise unequal variables with fewer values among them than they are. Past the patterns
        // one set holds the search below finds that: each of them has fewer values than that.
        let clique = local.clique();
        if clique.len() > 1 {
            let union = clique.iter().try_fold(ValueSet::empty(), |u, &i| {
                let over = &vars[i].1.over;
                u.combines(over).then(|| u.union(over))
            });
            if union.is_some_and(|u| u.count().below(clique.len() as u64)) {
                let set: HashSet<usize> = clique.into_iter().collect();
                return Verdict::Clash(core(&|i| set.contains(&i), deps));
            }
        }
        // The variables that may have fewer values than the component has variables,
        // with their values listed.
        let mut small: Vec<(usize, Vec<Value>)> = Vec::new();
        for (i, (_, values)) in vars.iter().enumerate() {
            if values.over.count().at_least(n) {
                continue;
            }
            match values.over.values(n) {
                Some(list) => small.push((i, list)),
                // Fewer values than variables, but too many to list: only in a component
                // of more pairwise-unequal values than a region of texts of one length
                // has (over a million).
                None => {
                    limited.get_or_insert_with(|| {
                        "a component of more data values than are listed".to_owned()
                    });
                }
            }
        }
        if small.is_empty() {
            return Verdict::Sat {
                approximate,
                limited,
            };
        }
        small.sort_by_key(|(_, list)| list.len());
        let position: HashMap<usize, usize> = small
            .iter()
            .enumerate()
            .map(|(k, &(i, _))| (i, k))
            .collect();
        let neighbours: Vec<Vec<usize>> = small
            .iter()
            .map(|&(i, _)| {
                local.adjacent[i]
                    .iter()
                    .filter_map(|j| position.get(j).copied())
                    .collect()
            })
            .collect();
        let mut chosen: Vec<Option<usize>> = vec![None; small.len()];
        match Self::search(&small, &neighbours, &mut chosen, stop) {
            Some(true) => Verdict::Sat {
                approximate,
                limited,
            },
            None => Verdict::Stopped,
            Some(false) => Verdict::Clash(core(&|i| position.contains_key(&i), deps)),
        }
    }

    /// Values for the variables of `component` (in its order) under their constraints,
    /// pairwise different where unequal, each from the certain part of its values (its
    /// subset, sampled: `ValueSet::sample`): a model's data values. `None` where none is
    /// found so: a set that isn't exact, a sample that misses, `stop`.
    pub fn assign(
        &self,
        component: &[DataVar],
        ranges: &Ranges,
        stop: &dyn Fn() -> bool,
    ) -> Option<Vec<Value>> {
        let local = self.local(component);
        let mut lists: Vec<(usize, Vec<Value>)> = Vec::with_capacity(component.len());
        for (i, &DataVar(v)) in component.iter().enumerate() {
            let values = Self::values(&self.constraints[v as usize], ranges);
            let list = values.under.sample(local.adjacent[i].len() + 1);
            if list.is_empty() {
                return None;
            }
            lists.push((i, list));
        }
        lists.sort_by_key(|(_, list)| list.len());
        let position: HashMap<usize, usize> = lists
            .iter()
            .enumerate()
            .map(|(k, &(i, _))| (i, k))
            .collect();
        let neighbours: Vec<Vec<usize>> = lists
            .iter()
            .map(|&(i, _)| local.adjacent[i].iter().map(|j| position[j]).collect())
            .collect();
        let mut chosen: Vec<Option<usize>> = vec![None; lists.len()];
        if Self::search(&lists, &neighbours, &mut chosen, stop) != Some(true) {
            return None;
        }
        let mut out: Vec<Option<Value>> = vec![None; component.len()];
        for (k, (i, list)) in lists.iter().enumerate() {
            out[*i] = chosen[k].map(|j| list[j].clone());
        }
        out.into_iter().collect()
    }

    /// Values for `small` unequal to their neighbours' chosen ones: whether there are
    /// (`None`: stopped). Exponential in the worst case (list colouring); `stop` is asked
    /// every [`STOP_EVERY`] steps. The search keeps its place in `chosen`.
    fn search(
        small: &[(usize, Vec<Value>)],
        neighbours: &[Vec<usize>],
        chosen: &mut [Option<usize>],
        stop: &dyn Fn() -> bool,
    ) -> Option<bool> {
        let mut steps = 0u64;
        let mut at = 0;
        while at < small.len() {
            // The next of its values, after the one that led nowhere, if one did.
            let mut next = chosen[at].take().map_or(0, |tried| tried + 1);
            while let Some(value) = small[at].1.get(next) {
                steps += 1;
                if steps.is_multiple_of(STOP_EVERY) && stop() {
                    return None;
                }
                let taken = neighbours[at]
                    .iter()
                    .any(|&o| chosen[o].is_some_and(|j| small[o].1[j] == *value));
                if !taken {
                    chosen[at] = Some(next);
                    break;
                }
                next += 1;
            }
            match chosen[at] {
                Some(_) => at += 1,
                // None is left: the one before takes its next.
                None if at == 0 => return Some(false),
                None => at -= 1,
            }
        }
        Some(true)
    }
}
