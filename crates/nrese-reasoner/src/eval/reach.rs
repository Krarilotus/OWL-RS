//! What a change of the asserted facts may move of the inferred ones, read off the ground rules
//! alone: no fact is derived. Asked before maintenance, to leave it out where nothing that is read
//! next can have moved ([`crate::engine::Program::moved_by`]).

use hashbrown::{HashMap, HashSet};

use super::GroundProgram;
use crate::ir::{Head, Term, Triple};

/// The inferred facts that may have come or gone, as patterns: a predicate with some objects, or
/// with any. Too much at times, never too little.
#[derive(Debug, Default)]
pub struct Reach {
    /// It isn't worked out: anything may have moved.
    everything: bool,
    /// Per predicate, the objects; `None` for any.
    moved: HashMap<u64, Option<HashSet<u64>>>,
    /// The rules followed.
    rules: HashSet<usize>,
    /// Which terms have an equal one in the state before the changes: another state takes a new
    /// `Reach`.
    pub(crate) names: EqualNames,
}

/// What is known so far of which terms another is equal to.
#[derive(Debug, Default)]
pub(crate) struct EqualNames {
    /// `true`: it has an equal one.
    pub(crate) known: HashMap<u64, bool>,
    /// How many statements of equality were read for it, and whether these are all there are.
    pub(crate) read: usize,
    pub(crate) whole: bool,
}

/// What the rules' own index doesn't say.
pub(crate) struct Surroundings<'a> {
    /// Whether a fact changes the ground rules themselves (schema, lists).
    pub(crate) feeds_rules: &'a dyn Fn(Triple) -> bool,
    /// Whether a fact holds without premises.
    pub(crate) axiom: &'a dyn Fn(&Triple) -> bool,
    pub(crate) rdf_type: u64,
    /// The equality the rules hold, if they do.
    pub(crate) same_as: Option<u64>,
    /// Whether another term is equal to this one; `None` where no two terms are.
    pub(crate) equal: Option<&'a dyn Fn(u64) -> bool>,
}

impl Surroundings<'_> {
    fn has_equal(&self, term: u64) -> bool {
        self.equal.is_some_and(|equal| equal(term))
    }
}

impl Reach {
    /// The most rules followed: a change that reaches more is taken to move anything.
    const RULES: usize = 256;

    pub fn is_empty(&self) -> bool {
        !self.everything && self.moved.is_empty()
    }

    /// Whether an inferred fact of `predicate` with `object` (`None`: any) may have moved.
    pub fn holds(&self, predicate: u64, object: Option<u64>) -> bool {
        self.everything
            || match (self.moved.get(&predicate), object) {
                (None, _) => false,
                (Some(Some(objects)), Some(object)) => objects.contains(&object),
                (Some(_), _) => true,
            }
    }

    /// Anything may have moved.
    pub(crate) fn give_up(&mut self) {
        self.everything = true;
    }

    /// Adds `predicate` with `object`; whether that is new.
    fn add(&mut self, predicate: u64, object: Option<u64>) -> bool {
        let known = (self.moved.entry(predicate)).or_insert_with(|| Some(HashSet::new()));
        match (known.as_mut(), object) {
            (None, _) => false,
            (Some(objects), Some(object)) => objects.insert(object),
            (Some(_), None) => {
                *known = None;
                true
            }
        }
    }

    /// Adds what a rule or an equality gives, and leaves it in `next` to be followed: with every
    /// object where the object has an equal term, since its copies have another one. A copy for
    /// an equal subject has the same pattern; one for an equal predicate isn't followed.
    fn open(
        &mut self,
        around: &Surroundings<'_>,
        (predicate, object): (u64, Option<u64>),
        next: &mut Vec<(u64, Option<u64>)>,
    ) {
        let object = object.filter(|&object| !around.has_equal(object));
        if Some(predicate) == around.same_as
            || predicate == around.rdf_type && object.is_none()
            || (around.feeds_rules)([0, predicate, object.unwrap_or(0)])
            || around.has_equal(predicate)
        {
            self.give_up();
        } else if self.add(predicate, object) {
            next.push((predicate, object));
        }
    }
}

impl GroundProgram {
    /// Adds to `reach` what `changes` may move: each an asserted fact, and whether a derived copy of
    /// it may show or go with the change.
    pub(crate) fn reached_by(
        &self,
        around: &Surroundings<'_>,
        changes: impl IntoIterator<Item = (Triple, bool)>,
        reach: &mut Reach,
    ) {
        let mut next = Vec::new();
        for (fact, copy) in changes {
            let [s, p, o] = fact;
            if reach.everything
                || (around.feeds_rules)(fact)
                || Some(p) == around.same_as
                || around.has_equal(p)
            {
                return reach.give_up();
            }
            // Its copies for equal terms.
            if around.has_equal(s) || around.has_equal(o) {
                reach.open(around, (p, None), &mut next);
            }
            // It is one only where something derives the fact. (The equality module copies any fact,
            // which is seen to above.)
            let still_derived = || {
                self.bodiless.contains(&fact)
                    || (around.axiom)(&fact)
                    || self.transitive.contains(&p)
                    || (self.heads.rules_matching(fact)).any(|rule| !self.replaced(around, rule))
            };
            if copy && still_derived() {
                reach.open(around, (p, Some(o)), &mut next);
            }
            self.follow(around, (p, Some(o)), reach, &mut next);
        }
        while let Some(pattern) = next.pop() {
            if reach.everything {
                return;
            }
            self.follow(around, pattern, reach, &mut next);
        }
    }

    /// Whether the equality module stands in for `rule`: only where the rules hold it whole. One of
    /// its rules alone, a user's, is a rule as any other.
    fn replaced(&self, around: &Surroundings<'_>, rule: usize) -> bool {
        around.same_as.is_some() && self.equality[rule].is_some()
    }

    /// Opens what one step derives from a fact of `predicate` with `object` (`None`: any).
    fn follow(
        &self,
        around: &Surroundings<'_>,
        (predicate, object): (u64, Option<u64>),
        reach: &mut Reach,
        next: &mut Vec<(u64, Option<u64>)>,
    ) {
        if self.transitive.contains(&predicate) {
            reach.open(around, (predicate, None), next);
        }
        let objects = self.dispatch.by_object.get(&predicate);
        let (one, each) = match object {
            Some(object) => (objects.and_then(|objects| objects.get(&object)), None),
            None => (None, objects),
        };
        let atoms = (one.into_iter().flatten())
            .chain(
                each.into_iter()
                    .flat_map(|objects| objects.values().flatten()),
            )
            .chain(
                self.dispatch
                    .by_predicate
                    .get(&predicate)
                    .into_iter()
                    .flatten(),
            )
            .chain(&self.dispatch.any);
        for &(rule, _) in atoms {
            let rule = rule as usize;
            let Head::Facts(heads) = &self.rules[rule].head else {
                continue;
            };
            if self.replaced(around, rule) || !reach.rules.insert(rule) {
                continue;
            }
            if reach.rules.len() > Reach::RULES {
                return reach.give_up();
            }
            for head in heads {
                match head.0 {
                    [_, Term::Const(p), Term::Const(o)] => reach.open(around, (p, Some(o)), next),
                    [_, Term::Const(p), Term::Var(_)] => reach.open(around, (p, None), next),
                    [_, Term::Var(_), _] => reach.give_up(),
                }
            }
        }
    }
}
