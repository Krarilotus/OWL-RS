//! Axiom entailment under OWL 2 DL (docs/design/owl2-dl.md, the contract's tasks):
//! `O ⊨ α` iff `O ∪ ¬α` is inconsistent, with `¬α` written as axioms over fresh
//! individuals where `α` is a terminological axiom (a subclass axiom `C ⊑ D` as
//! `(C ⊓ ¬D)(x)` for a fresh `x`; transitivity of `p` as `p(x, y), p(y, z), ¬p(x, z)`).
//! Each consistency test goes to the engine the ontology allows ([`super::consistency`]).
//!
//! It is the oracle of the exact services (`ExactGroundEntailment`: a ground atom is an
//! axiom), and of entailment checks of whole documents ([`crate::StoreService::entails_dl`]).

use std::mem::{size_of, take};

use nrese_dl::limits::{Deadline, Limit};
use nrese_dl::memory::Scratch;
use nrese_exec::{Held, Stop};
use nrese_owl::{
    Axiom, Characteristic, ClassExpr, DataRange, Diagnostic, ExprId, ObjProp, Ontology, Poll,
    RangeId, Terms,
};

use super::consistency::{self, Budget, Verdict};
use nrese_owl::diagnostics::{MISPLACED_TOP, UNDEFINED, UNJUDGED};

mod batch;
pub(crate) use batch::{Batch, Test, compile};
#[cfg(test)]
pub(crate) mod scratch_lifetime_tests;

#[cfg(test)]
use scratch_lifetime_tests::ObservedScratch as CopyScratch;
#[cfg(not(test))]
type CopyScratch = Scratch;

/// Whether an axiom (or every axiom of a set) is entailed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entailed {
    Yes,
    No,
    /// Not decided: a budget, a construct the engines lack, an axiom kind not reduced.
    Unknown(String),
}

impl Entailed {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Yes => "entailed",
            Self::No => "not-entailed",
            Self::Unknown(_) => "unknown",
        }
    }

    /// Both: yes if both are, no if either is, else unknown.
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::No, _) | (_, Self::No) => Self::No,
            (Self::Yes, Self::Yes) => Self::Yes,
            (Self::Unknown(why), _) | (_, Self::Unknown(why)) => Self::Unknown(why),
        }
    }
}

/// Copies class expressions and data ranges of one ontology into another's interners
/// (the terms are the same store ids in both), memoised by source id and bounded by one
/// entry reservation and a deadline poll per visited node.
struct Import<'a> {
    from: &'a Ontology,
    to: &'a mut Ontology,
    classes: Vec<Option<ExprId>>,
    ranges: Vec<Option<RangeId>>,
    deadline: Deadline,
    work: u64,
}

/// What a class expression [`Import::class`] copies waits for: its operands' copies.
enum Copying {
    /// An intersection (`or`: a union): the operands copied so far, the next read in place
    /// from the source's.
    Set {
        or: bool,
        done: Vec<ExprId>,
    },
    Not,
    Wrap(fn(ObjProp, ExprId) -> ClassExpr, ObjProp),
    Count(fn(u32, ObjProp, ExprId) -> ClassExpr, u32, ObjProp),
}

impl<'a> Import<'a> {
    fn new(
        from: &'a Ontology,
        to: &'a mut Ontology,
        copy_scratch: &mut Scratch,
        memo_scratch: &mut Scratch,
        deadline: Deadline,
    ) -> Result<Self, Stopped> {
        charge(
            copy_scratch,
            nrese_dl::memory::ontology_bytes(from).saturating_mul(2),
        )?;
        let memo = from.classes.len() * size_of::<Option<ExprId>>()
            + from.ranges.len() * size_of::<Option<RangeId>>();
        charge(memo_scratch, memo)?;
        Ok(Self {
            from,
            to,
            classes: vec![None; from.classes.len()],
            ranges: vec![None; from.ranges.len()],
            deadline,
            work: 0,
        })
    }

    /// `bulk` (a copy or a sort of a list) under a poll of the deadline, within its chunks.
    fn bulk(&self, bulk: impl FnOnce(&mut Poll<'_>) -> Result<(), Stop>) -> Result<(), Stopped> {
        let deadline = self.deadline;
        let passed = move || deadline.passed();
        let mut poll = Poll::new(&passed).map_err(|_| Stopped::Time)?;
        bulk(&mut poll).map_err(|_| Stopped::Time)
    }

    /// `id` copied, with a stack of its own (the nesting depth is no call depth): operands
    /// in order, read in place, each expression interned once its operands are; a unit an
    /// expression and a step back up, a wide list's copy and sort polled within it.
    fn class(&mut self, id: ExprId) -> Result<ExprId, Stopped> {
        let from = self.from;
        let mut waiting: Vec<(ExprId, Copying)> = Vec::new();
        let mut next = id;
        'copy: loop {
            #[cfg(test)]
            test_hooks::visit();
            tick(&mut self.work, 1, self.deadline)?;
            let hit = self.classes[next.0 as usize];
            let wait = match hit.map_or(Some(from.class(next)), |_| None) {
                Some(ClassExpr::And(v) | ClassExpr::Or(v)) if !v.is_empty() => {
                    let or = matches!(from.class(next), ClassExpr::Or(_));
                    let done = Vec::with_capacity(v.len());
                    Some((Copying::Set { or, done }, v[0]))
                }
                Some(ClassExpr::Not(e)) => Some((Copying::Not, *e)),
                Some(ClassExpr::Some(p, e)) => Some((Copying::Wrap(ClassExpr::Some, *p), *e)),
                Some(ClassExpr::All(p, e)) => Some((Copying::Wrap(ClassExpr::All, *p), *e)),
                Some(ClassExpr::Min(n, p, e)) => Some((Copying::Count(ClassExpr::Min, *n, *p), *e)),
                Some(ClassExpr::Max(n, p, e)) => Some((Copying::Count(ClassExpr::Max, *n, *p), *e)),
                Some(ClassExpr::Exact(n, p, e)) => {
                    Some((Copying::Count(ClassExpr::Exact, *n, *p), *e))
                }
                _ => None,
            };
            if let Some((then, operand)) = wait {
                waiting.push((next, then));
                next = operand;
                continue;
            }
            let mut found = match hit {
                Some(mapped) => mapped,
                None => {
                    let expr = match from.class(next) {
                        ClassExpr::OneOf(v) => {
                            #[cfg(test)]
                            test_hooks::record_clone(v.len());
                            let mut members = Vec::new();
                            self.bulk(|poll| poll.extend(&mut members, v, |a| a))?;
                            ClassExpr::OneOf(members)
                        }
                        &ClassExpr::DataSome(d, r) => ClassExpr::DataSome(d, self.range(r)?),
                        &ClassExpr::DataAll(d, r) => ClassExpr::DataAll(d, self.range(r)?),
                        &ClassExpr::DataMin(n, d, r) => ClassExpr::DataMin(n, d, self.range(r)?),
                        &ClassExpr::DataMax(n, d, r) => ClassExpr::DataMax(n, d, self.range(r)?),
                        &ClassExpr::DataExact(n, d, r) => {
                            ClassExpr::DataExact(n, d, self.range(r)?)
                        }
                        // The rest hold no list.
                        other => other.clone(),
                    };
                    let mapped = intern(self.to, expr);
                    self.classes[next.0 as usize] = Some(mapped);
                    mapped
                }
            };
            // Up through what waits, as far as it has every operand.
            loop {
                let Some((src, then)) = waiting.pop() else {
                    return Ok(found);
                };
                tick(&mut self.work, 1, self.deadline)?;
                let expr = match then {
                    Copying::Set { or, mut done } => {
                        done.push(found);
                        let (ClassExpr::And(v) | ClassExpr::Or(v)) = from.class(src) else {
                            unreachable!("a set waits for its operands")
                        };
                        if let Some(&operand) = v.get(done.len()) {
                            waiting.push((src, Copying::Set { or, done }));
                            next = operand;
                            continue 'copy;
                        }
                        self.bulk(|poll| poll.canonical(&mut done))?;
                        match or {
                            true => ClassExpr::Or(done),
                            false => ClassExpr::And(done),
                        }
                    }
                    Copying::Not => ClassExpr::Not(found),
                    Copying::Wrap(make, p) => make(p, found),
                    Copying::Count(make, n, p) => make(n, p, found),
                };
                found = intern(self.to, expr);
                self.classes[src.0 as usize] = Some(found);
            }
        }
    }

    /// `id` copied as [`Self::class`] copies a class expression: with a stack of its own,
    /// operands in order, each range interned once its operands are.
    fn range(&mut self, id: RangeId) -> Result<RangeId, Stopped> {
        // The ranges waiting for their operands, each with those copied so far.
        let mut waiting: Vec<(RangeId, Vec<RangeId>)> = Vec::new();
        let mut next = id;
        loop {
            #[cfg(test)]
            test_hooks::visit();
            let units = match self.ranges[next.0 as usize] {
                Some(_) => 1,
                None => self.from.range(next).units(),
            };
            tick(&mut self.work, units as u64, self.deadline)?;
            let mut found = match self.ranges[next.0 as usize] {
                Some(mapped) => Some(mapped),
                None => match self.from.range(next) {
                    DataRange::And(_) | DataRange::Or(_) | DataRange::Not(_) => {
                        waiting.push((next, Vec::new()));
                        None
                    }
                    leaf => {
                        let mut copied = DataRange::Literal;
                        self.bulk(|poll| {
                            copied = match leaf {
                                DataRange::OneOf(literals) => {
                                    DataRange::OneOf(poll.cloned(literals)?)
                                }
                                DataRange::Restriction(datatype, facets) => {
                                    DataRange::Restriction(*datatype, poll.cloned(facets)?)
                                }
                                _ => leaf.clone(),
                            };
                            Ok(())
                        })?;
                        let mapped = RangeId(self.to.ranges.intern(copied));
                        self.ranges[next.0 as usize] = Some(mapped);
                        Some(mapped)
                    }
                },
            };
            // Up through what waits, as far as it has every operand.
            loop {
                let Some((src, done)) = waiting.last_mut() else {
                    return Ok(found.expect("the range is copied"));
                };
                done.extend(found.take());
                let operands = match self.from.range(*src) {
                    DataRange::And(v) | DataRange::Or(v) => &v[..],
                    DataRange::Not(r) => std::slice::from_ref(r),
                    _ => &[],
                };
                if let Some(&operand) = operands.get(done.len()) {
                    next = operand;
                    break;
                }
                let (src, mut done) = waiting.pop().expect("a waiting range");
                self.bulk(|poll| poll.canonical(&mut done))?;
                let copy = match self.from.range(src) {
                    DataRange::And(_) => DataRange::And(done),
                    DataRange::Or(_) => DataRange::Or(done),
                    _ => DataRange::Not(done[0]),
                };
                let mapped = RangeId(self.to.ranges.intern(copy));
                self.ranges[src.0 as usize] = Some(mapped);
                found = Some(mapped);
            }
        }
    }

    fn axiom(&mut self, axiom: &Axiom) -> Result<Axiom, Stopped> {
        // An axiom's own lists are cloned or sorted: one unit per element.
        let lists = match axiom {
            Axiom::EquivalentClasses(v)
            | Axiom::DisjointClasses(v)
            | Axiom::DisjointUnion(_, v) => v.len(),
            Axiom::HasKey(_, p, d) => p.len() + d.len(),
            Axiom::SubObjectPropertyOf(v, _)
            | Axiom::EquivalentObjectProperties(v)
            | Axiom::DisjointObjectProperties(v) => v.len(),
            Axiom::EquivalentDataProperties(v)
            | Axiom::DisjointDataProperties(v)
            | Axiom::SameIndividual(v)
            | Axiom::DifferentIndividuals(v) => v.len(),
            _ => 0,
        };
        tick(&mut self.work, lists as u64, self.deadline)?;
        let classes = |v: &[ExprId], me: &mut Self| -> Result<Vec<ExprId>, Stopped> {
            let mut out = Vec::with_capacity(v.len());
            for &e in v {
                out.push(me.class(e)?);
            }
            me.bulk(|poll| poll.canonical(&mut out))?;
            Ok(out)
        };
        Ok(match axiom {
            Axiom::SubClassOf(a, b) => Axiom::SubClassOf(self.class(*a)?, self.class(*b)?),
            Axiom::EquivalentClasses(v) => Axiom::EquivalentClasses(classes(v, self)?),
            Axiom::DisjointClasses(v) => Axiom::DisjointClasses(classes(v, self)?),
            Axiom::DisjointUnion(c, v) => Axiom::DisjointUnion(self.class(*c)?, classes(v, self)?),
            Axiom::ObjectPropertyDomain(p, c) => Axiom::ObjectPropertyDomain(*p, self.class(*c)?),
            Axiom::ObjectPropertyRange(p, c) => Axiom::ObjectPropertyRange(*p, self.class(*c)?),
            Axiom::DataPropertyDomain(d, c) => Axiom::DataPropertyDomain(*d, self.class(*c)?),
            Axiom::DataPropertyRange(d, r) => Axiom::DataPropertyRange(*d, self.range(*r)?),
            Axiom::DatatypeDefinition(t, r) => Axiom::DatatypeDefinition(*t, self.range(*r)?),
            Axiom::HasKey(c, p, d) => Axiom::HasKey(self.class(*c)?, p.clone(), d.clone()),
            Axiom::ClassAssertion(c, a) => Axiom::ClassAssertion(self.class(*c)?, *a),
            other => {
                #[cfg(test)]
                if let Axiom::DifferentIndividuals(v) = other {
                    test_hooks::record_clone(v.len());
                }
                other.clone()
            }
        })
    }
}

/// The ontology's class expression `expr`, interned.
fn intern(o: &mut Ontology, expr: ClassExpr) -> ExprId {
    ExprId(o.classes.intern(expr))
}

/// The assertion `p(a, b)` for a property expression (an inverse swaps the two).
fn role(p: ObjProp, a: u64, b: u64) -> Axiom {
    match p {
        ObjProp::Named(p) => Axiom::ObjectPropertyAssertion(p, a, b),
        ObjProp::Inverse(p) => Axiom::ObjectPropertyAssertion(p, b, a),
    }
}

fn not_role(p: ObjProp, a: u64, b: u64) -> Axiom {
    match p {
        ObjProp::Named(p) => Axiom::NegativeObjectPropertyAssertion(p, a, b),
        ObjProp::Inverse(p) => Axiom::NegativeObjectPropertyAssertion(p, b, a),
    }
}

/// The test sets whose addition to `o` must each make it inconsistent for `axiom` (of
/// `o`'s interners) to be entailed; `Err` where the axiom kind isn't reduced. `fresh` are
/// individuals `o` doesn't name (at least three, more for long chains).
fn negations(o: &mut Ontology, axiom: &Axiom, fresh: &[u64]) -> Result<Vec<Vec<Axiom>>, String> {
    let [x, y, z] = [fresh[0], fresh[1], fresh[2]];
    let subclass = |o: &mut Ontology, c: ExprId, d: ExprId| {
        let not_d = intern(o, ClassExpr::Not(d));
        let both = intern(o, ClassExpr::And(sorted_pair(c, not_d)));
        vec![Axiom::ClassAssertion(both, x)]
    };
    Ok(match axiom.clone() {
        // Declarations hold no logical content.
        Axiom::Declaration(..) => Vec::new(),
        Axiom::ClassAssertion(c, a) => {
            let not = intern(o, ClassExpr::Not(c));
            vec![vec![Axiom::ClassAssertion(not, a)]]
        }
        Axiom::SubClassOf(c, d) => vec![subclass(o, c, d)],
        Axiom::EquivalentClasses(v) => {
            let mut out = Vec::new();
            for &c in &v {
                for &d in &v {
                    if c != d {
                        out.push(subclass(o, c, d));
                    }
                }
            }
            out
        }
        Axiom::DisjointClasses(v) => {
            let mut out = Vec::new();
            for (i, &c) in v.iter().enumerate() {
                for &d in &v[i + 1..] {
                    let both = intern(o, ClassExpr::And(sorted_pair(c, d)));
                    out.push(vec![Axiom::ClassAssertion(both, x)]);
                }
            }
            out
        }
        Axiom::ObjectPropertyDomain(p, c) => {
            let thing = intern(o, ClassExpr::Thing);
            let some = intern(o, ClassExpr::Some(p, thing));
            vec![subclass(o, some, c)]
        }
        Axiom::ObjectPropertyRange(p, c) => {
            let not = intern(o, ClassExpr::Not(c));
            let some = intern(o, ClassExpr::Some(p, not));
            vec![vec![Axiom::ClassAssertion(some, x)]]
        }
        Axiom::DataPropertyDomain(d, c) => {
            let literal = RangeId(o.ranges.intern(DataRange::Literal));
            let some = intern(o, ClassExpr::DataSome(d, literal));
            vec![subclass(o, some, c)]
        }
        Axiom::DataPropertyRange(d, r) => {
            let not = RangeId(o.ranges.intern(DataRange::Not(r)));
            let some = intern(o, ClassExpr::DataSome(d, not));
            vec![vec![Axiom::ClassAssertion(some, x)]]
        }
        Axiom::ObjectPropertyAssertion(p, a, b) => {
            vec![vec![Axiom::NegativeObjectPropertyAssertion(p, a, b)]]
        }
        Axiom::NegativeObjectPropertyAssertion(p, a, b) => {
            vec![vec![Axiom::ObjectPropertyAssertion(p, a, b)]]
        }
        Axiom::DataPropertyAssertion(p, a, v) => {
            vec![vec![Axiom::NegativeDataPropertyAssertion(p, a, v)]]
        }
        Axiom::NegativeDataPropertyAssertion(p, a, v) => {
            vec![vec![Axiom::DataPropertyAssertion(p, a, v)]]
        }
        Axiom::SameIndividual(v) => pairs(&v)
            .map(|(a, b)| vec![Axiom::DifferentIndividuals(vec![a, b])])
            .collect(),
        Axiom::DifferentIndividuals(v) => pairs(&v)
            .map(|(a, b)| vec![Axiom::SameIndividual(vec![a, b])])
            .collect(),
        Axiom::SubObjectPropertyOf(chain, q) => {
            if chain.len() + 1 > fresh.len() {
                return Err("a property chain longer than the fresh individuals".to_owned());
            }
            let mut test: Vec<Axiom> = chain
                .iter()
                .enumerate()
                .map(|(i, &p)| role(p, fresh[i], fresh[i + 1]))
                .collect();
            test.push(not_role(q, fresh[0], fresh[chain.len()]));
            vec![test]
        }
        Axiom::EquivalentObjectProperties(v) => {
            let mut out = Vec::new();
            for &p in &v {
                for &q in &v {
                    if p != q {
                        out.push(vec![role(p, x, y), not_role(q, x, y)]);
                    }
                }
            }
            out
        }
        Axiom::InverseObjectProperties(p, q) => vec![
            vec![role(p, x, y), not_role(q, y, x)],
            vec![role(q, x, y), not_role(p, y, x)],
        ],
        Axiom::DisjointObjectProperties(v) => pairs(&v)
            .map(|(p, q)| vec![role(p, x, y), role(q, x, y)])
            .collect(),
        Axiom::ObjectCharacteristic(c, p) => vec![match c {
            Characteristic::Transitive => vec![role(p, x, y), role(p, y, z), not_role(p, x, z)],
            Characteristic::Reflexive => vec![not_role(p, x, x)],
            Characteristic::Irreflexive => vec![role(p, x, x)],
            Characteristic::Symmetric => vec![role(p, x, y), not_role(p, y, x)],
            Characteristic::Asymmetric => vec![role(p, x, y), role(p, y, x)],
            Characteristic::Functional => vec![
                role(p, x, y),
                role(p, x, z),
                Axiom::DifferentIndividuals(vec![y, z]),
            ],
            Characteristic::InverseFunctional => vec![
                role(p, y, x),
                role(p, z, x),
                Axiom::DifferentIndividuals(vec![y, z]),
            ],
        }],
        Axiom::FunctionalDataProperty(d) => {
            let literal = RangeId(o.ranges.intern(DataRange::Literal));
            let two = intern(o, ClassExpr::DataMin(2, d, literal));
            vec![vec![Axiom::ClassAssertion(two, x)]]
        }
        other => {
            return Err(format!(
                "entailment of {other:?} isn't reduced to consistency"
            ));
        }
    })
}

/// The individuals a test axiom of [`negations`] names.
fn individuals(axiom: &Axiom) -> Vec<u64> {
    match axiom {
        Axiom::ClassAssertion(_, a) => vec![*a],
        Axiom::ObjectPropertyAssertion(_, a, b)
        | Axiom::NegativeObjectPropertyAssertion(_, a, b) => vec![*a, *b],
        Axiom::DataPropertyAssertion(_, a, _) | Axiom::NegativeDataPropertyAssertion(_, a, _) => {
            vec![*a]
        }
        Axiom::SameIndividual(v) | Axiom::DifferentIndividuals(v) => v.clone(),
        _ => Vec::new(),
    }
}

fn sorted_pair(a: ExprId, b: ExprId) -> Vec<ExprId> {
    let mut v = vec![a, b];
    v.sort_unstable();
    v.dedup();
    v
}

fn pairs<T: Copy>(v: &[T]) -> impl Iterator<Item = (T, T)> + '_ {
    v.iter()
        .enumerate()
        .flat_map(move |(i, &a)| v[i + 1..].iter().map(move |&b| (a, b)))
}

/// A copy of `premise` for tests to extend: compilation scratch, reserved from the
/// request's envelope before it is made and held until it is freed ([`Held`]). What the
/// tests add to it is watched, not charged.
type PremiseCopy = Held<Ontology, CopyScratch>;

/// [`PremiseCopy`] of `premise`; `Unknown` where the envelope has no room, `budget` is
/// cancelled or `deadline` passes. Its charge is counted and the copy made a part at a time,
/// each a unit of a poll of both ([`nrese_exec::POLL_UNITS`]'s rule).
fn copy(premise: &Ontology, budget: &Budget, deadline: Deadline) -> Result<PremiseCopy, Entailed> {
    let scratch = Scratch::new(budget.memory.as_ref());
    #[cfg(test)]
    let scratch = CopyScratch::copy(scratch);
    let cancelled = || {
        budget
            .cancel
            .as_ref()
            .is_some_and(nrese_dl::tableau::Cancel::is_cancelled)
    };
    let stopped = || cancelled() || deadline.passed();
    let copied = (|| -> Result<PremiseCopy, Stop> {
        let mut poll = Poll::new(&stopped)?;
        let bytes = nrese_dl::memory::ontology_bytes_within(premise, &mut poll)?;
        Held::build(scratch, |scratch| -> Result<Ontology, Stop> {
            nrese_exec::Meter::charge(scratch, bytes)?;
            premise.cloned_within(&mut poll)
        })
    })();
    let copied = copied.map_err(|stop| match stop {
        Stop::Memory(_) => exhausted(),
        _ if cancelled() => Entailed::Unknown("cancelled".to_owned()),
        _ => Entailed::Unknown(Limit::Time.reached("the deadline passed")),
    })?;
    #[cfg(test)]
    scratch_lifetime_tests::watch_copy(&copied);
    Ok(copied)
}

/// The answer where the request's envelope has no room.
fn exhausted() -> Entailed {
    Entailed::Unknown(nrese_dl::memory::EXHAUSTED.to_owned())
}

/// `test` in place of the copy's axioms past `base`.
fn put_test(o: &mut Ontology, base: usize, test: Vec<Axiom>) {
    o.axioms.truncate(base);
    o.sources.truncate(base);
    for a in test {
        o.axioms.push(a);
        o.sources.push(Vec::new());
    }
}

/// Whether `premise` (consistent) entails `axiom`, an axiom over `premise`'s interners.
/// `fresh` are individuals the premise doesn't name (three or more).
pub fn entails(premise: &Ontology, axiom: &Axiom, fresh: &[u64], budget: &Budget) -> Entailed {
    entails_within(
        premise,
        axiom,
        fresh,
        budget,
        Deadline::after(budget.timeout),
    )
}

/// [`entails`], each test within what is left of `deadline` when it starts.
pub(crate) fn entails_within(
    premise: &Ontology,
    axiom: &Axiom,
    fresh: &[u64],
    budget: &Budget,
    deadline: Deadline,
) -> Entailed {
    let mut copied = match copy(premise, budget, deadline) {
        Ok(copy) => copy,
        Err(unknown) => return unknown,
    };
    let tests = copied.grow_with(|o, _| {
        let tests = negations(o, axiom, fresh).map_err(Entailed::Unknown)?;
        // ¬α over fresh individuals says that *some* individuals are so: they are unnamed
        // (Direct Semantics §2.3.7). Only a key tells unnamed from named ones (§2.3.5), so
        // where the premise has none they stay as they are, on the routes they had.
        if o.axioms.iter().any(|a| matches!(a, Axiom::HasKey(..))) {
            let witnesses = tests.iter().flatten().flat_map(individuals);
            o.anonymous
                .extend(witnesses.filter(|t| fresh.contains(t)).collect::<Vec<_>>());
        }
        Ok::<_, Entailed>(tests)
    });
    let tests = match tests {
        Ok(tests) => tests,
        Err(unknown) => return unknown,
    };
    let base = copied.axioms.len();
    let mut answer = Entailed::Yes;
    for test in tests {
        copied.grow_with(|o, _| put_test(o, base, test));
        let found = match consistency::check_before(&copied, budget, deadline).verdict {
            Verdict::Inconsistent => Entailed::Yes,
            Verdict::Consistent => Entailed::No,
            Verdict::Unknown(why) => Entailed::Unknown(why),
        };
        answer = answer.and(found);
        if answer == Entailed::No {
            break;
        }
    }
    #[cfg(test)]
    test_hooks::pause(&test_hooks::AFTER_SCALAR_DECISION);
    answer
}

/// Whether `premise` (consistent) entails that some individual is an instance of
/// `class` (of `premise`'s interners): `class ⊑ ⊥` makes it inconsistent.
pub fn nonempty(premise: &Ontology, class: ExprId, budget: &Budget) -> Entailed {
    nonempty_within(premise, class, budget, Deadline::after(budget.timeout))
}

/// [`nonempty`] within what is left of `deadline`.
pub(crate) fn nonempty_within(
    premise: &Ontology,
    class: ExprId,
    budget: &Budget,
    deadline: Deadline,
) -> Entailed {
    let mut copied = match copy(premise, budget, deadline) {
        Ok(copy) => copy,
        Err(unknown) => return unknown,
    };
    let base = copied.axioms.len();
    copied.grow_with(|o, _| {
        let nothing = intern(o, ClassExpr::Nothing);
        put_test(o, base, vec![Axiom::SubClassOf(class, nothing)]);
    });
    match consistency::check_before(&copied, budget, deadline).verdict {
        Verdict::Inconsistent => Entailed::Yes,
        Verdict::Consistent => Entailed::No,
        Verdict::Unknown(why) => Entailed::Unknown(why),
    }
}

/// Whether `premise` (consistent) entails every logical axiom of `conclusion` (an
/// ontology read over the same term ids), within `budget`'s time from the call.
///
/// A conclusion's anonymous individual says that *some* individual is so (*OWL 2 Direct
/// Semantics* §2.3.7–2.4). It is held here as a fresh constant: entailed for every value
/// it may take is entailed for some, but not entailed for one says nothing of the others,
/// so then the answer is undecided.
pub fn entails_ontology(
    premise: &Ontology,
    conclusion: &Ontology,
    fresh: &[u64],
    budget: &Budget,
) -> Entailed {
    entails_ontology_within(
        premise,
        conclusion,
        fresh,
        budget,
        Deadline::after(budget.timeout),
    )
}

enum Stopped {
    Time,
    Memory,
}

impl From<Stopped> for Entailed {
    fn from(s: Stopped) -> Self {
        match s {
            Stopped::Time => Self::Unknown(Limit::Time.reached("the deadline passed")),
            Stopped::Memory => Self::Unknown(nrese_dl::memory::EXHAUSTED.to_owned()),
        }
    }
}

fn charge(s: &mut Scratch, bytes: usize) -> Result<(), Stopped> {
    s.charge(|| bytes).map_err(|_| Stopped::Memory)
}

fn tick(work: &mut u64, units: u64, deadline: Deadline) -> Result<(), Stopped> {
    *work = work.saturating_add(units);
    if *work >= 4_096 {
        *work %= 4_096;
        if deadline.passed() {
            return Err(Stopped::Time);
        }
    }
    Ok(())
}

/// A premise copy and imported conclusion axioms ready for entailment testing.
pub(crate) struct PreparedCheck {
    // The conclusion's axioms over the copy's expressions, which the copy's scratch is
    // charged for; this list itself, one entry per conclusion axiom, is not charged.
    axioms: Vec<Axiom>,
    premise: PremiseCopy,
}

#[derive(Clone, Copy)]
enum Origin {
    Premise,
    Conclusion,
}

fn import_into(
    premise: &Ontology,
    conclusion: &Ontology,
    budget: &Budget,
    deadline: Deadline,
) -> Result<PreparedCheck, Entailed> {
    let mut premise = copy(premise, budget, deadline)?;
    #[cfg(test)]
    let _entry_guard = test_hooks::on_entry(budget.memory.as_ref());
    let mut memo_scratch = Scratch::new(budget.memory.as_ref());
    // The conclusion's expressions grow the copy: the import charges them to its scratch
    // before it starts.
    let axioms = premise.grow_with(|o, scratch| {
        let mut import = Import::new(conclusion, o, scratch, &mut memo_scratch, deadline)?;
        import.to.data.extend(&conclusion.data);
        let (b, cb) = (&mut import.to.builtin, conclusion.builtin);
        b.top_object = b.top_object.or(cb.top_object);
        b.bottom_object = b.bottom_object.or(cb.bottom_object);
        b.top_data = b.top_data.or(cb.top_data);
        b.bottom_data = b.bottom_data.or(cb.bottom_data);
        let mut axioms = Vec::with_capacity(conclusion.axioms.len());
        for a in &conclusion.axioms {
            axioms.push(import.axiom(a)?);
        }
        Ok::<_, Stopped>(axioms)
    })?;
    drop(memo_scratch);
    Ok(PreparedCheck { axioms, premise })
}

/// Copies `premise` once, imports `conclusion` once, checks OWL 2 DL membership over the
/// deduplicated joint union, and restores the premise copy by identity.
pub(crate) fn admit_and_prepare(
    premise: &Ontology,
    conclusion: &Ontology,
    terms: &dyn Terms,
    name: &dyn Fn(u64) -> String,
    budget: &Budget,
    deadline: Deadline,
) -> Result<PreparedCheck, Entailed> {
    let js = Scratch::new(budget.memory.as_ref());
    #[cfg(test)]
    let js = scratch_lifetime_tests::ObservedScratch::joint(js);
    let mut js = js;
    let mut prepared = import_into(premise, conclusion, budget, deadline)?;
    let mut imported = take(&mut prepared.axioms);
    // The copy's axioms are swapped for the joint list and back, each list charged to the
    // joint scratch before it is made.
    let axioms = prepared
        .premise
        .grow_with(|o, _| -> Result<Vec<Axiom>, Entailed> {
            imported.sort_unstable();
            imported.dedup();

            charge(&mut js, imported.len() * size_of::<Axiom>())?;
            let (mut extra, mut already, mut work) =
                (Vec::with_capacity(imported.len()), Vec::new(), 0u64);
            for a in imported {
                tick(&mut work, 1, deadline)?;
                if o.axioms.binary_search(&a).is_ok() {
                    already.push(a);
                } else {
                    extra.push(a);
                }
            }

            let (p_axioms, p_sources) = (take(&mut o.axioms), take(&mut o.sources));
            let (extra_len, total) = (extra.len(), p_axioms.len() + extra.len());
            charge(&mut js, total * (size_of::<Axiom>() + size_of::<Origin>()))?;
            let (mut joint, mut origin) = (Vec::with_capacity(total), Vec::with_capacity(total));
            #[cfg(not(test))]
            let mut p_it = p_axioms.into_iter().peekable();
            #[cfg(test)]
            let mut p_it = test_hooks::track_axioms(p_axioms).peekable();
            let mut c_it = extra.into_iter().peekable();
            while p_it.peek().is_some() || c_it.peek().is_some() {
                tick(&mut work, 1, deadline)?;
                let from_p = match (p_it.peek(), c_it.peek()) {
                    (Some(pa), Some(ca)) => pa <= ca,
                    (Some(_), None) => true,
                    _ => false,
                };
                if from_p {
                    joint.push(p_it.next().unwrap());
                    origin.push(Origin::Premise);
                } else {
                    joint.push(c_it.next().unwrap());
                    origin.push(Origin::Conclusion);
                }
            }
            drop(p_it);
            drop(c_it);

            let saved = (
                take(&mut o.anonymous),
                take(&mut o.annotation_uses),
                take(&mut o.annotation_axioms),
            );
            let n_sets = saved.0.len()
                + conclusion.anonymous.len()
                + saved.1.len()
                + conclusion.annotation_uses.len()
                + saved.2.len()
                + conclusion.annotation_axioms.len();
            charge(&mut js, n_sets * (size_of::<u64>() + 8))?;
            let merge = |a: &std::collections::BTreeSet<u64>,
                         b: &std::collections::BTreeSet<u64>| {
                a.union(b).copied().collect()
            };
            o.anonymous = merge(&saved.0, &conclusion.anonymous);
            o.annotation_uses = merge(&saved.1, &conclusion.annotation_uses);
            o.annotation_axioms = merge(&saved.2, &conclusion.annotation_axioms);
            o.axioms = joint;

            if deadline.passed() {
                return Err(Stopped::Time.into());
            }
            #[cfg(test)]
            scratch_lifetime_tests::watch_joint(o);
            #[cfg(test)]
            let _membership_guard = test_hooks::on_membership(budget.memory.as_ref());
            let memo_bytes = nrese_owl::diagnostics::non_simple_memo_bytes(o.classes.len());
            charge(&mut js, memo_bytes)?;
            // Polled: an admission past the deadline is no admission.
            let passed = || deadline.passed();
            let misplaced = |d: &Diagnostic| {
                matches!(
                    d,
                    Diagnostic::GlobalRestriction {
                        what: MISPLACED_TOP,
                        ..
                    }
                )
            };
            // An expression that both share is visited once, as the premise's, so whether the
            // conclusion misplaces the property too is asked of the conclusion alone.
            let (findings, misplaces) = Poll::new(&passed)
                .and_then(|mut poll| {
                    let joint = nrese_owl::membership_within(o, terms, &mut poll)?;
                    let own = joint.iter().any(misplaced)
                        && nrese_owl::membership_within(conclusion, terms, &mut poll)?
                            .iter()
                            .any(misplaced);
                    Ok((joint, own))
                })
                .map_err(|_| Entailed::from(Stopped::Time))?;
            js.release(memo_bytes);
            let defines = (o.axioms.iter().zip(&origin)).any(|(axiom, from)| {
                matches!(
                    (axiom, from),
                    (Axiom::DatatypeDefinition(..), Origin::Conclusion)
                )
            });
            let blocks_j = |d: &Diagnostic| match *d {
                Diagnostic::AnonymousIndividual { node, axioms, .. } => {
                    // Fresh blank identities make a witnessless finding on a conclusion blank its own.
                    axioms
                        .iter()
                        .flatten()
                        .any(|&k| matches!(origin[k], Origin::Conclusion))
                        || (axioms.iter().all(Option::is_none)
                            && conclusion.anonymous.contains(&node))
                }
                Diagnostic::GlobalRestriction {
                    what: MISPLACED_TOP,
                    ..
                } => misplaces,
                // The premise's own, which its check has weighed. An undefined datatype's axiom is
                // only the first to name it. Any other finding may be a definition's of the
                // conclusion, whichever axiom it gives.
                Diagnostic::GlobalRestriction { term, axiom, what } => {
                    let named = [UNDEFINED, UNJUDGED].contains(&what);
                    !named && (defines || matches!(origin[axiom], Origin::Conclusion))
                        || !premise.diagnostics.iter().any(|p| {
                            matches!(*p, Diagnostic::GlobalRestriction { term: t, what: w, .. }
                                if (t, w) == (term, what))
                        })
                }
                _ => d.is_fatal(),
            };
            o.diagnostics.retain(|d| !consistency::aside(d));
            if let Some(d) = findings
                .iter()
                .find(|d| blocks_j(d))
                .or_else(|| o.diagnostics.iter().find(|d| d.denies_model()))
            {
                return Err(Entailed::Unknown(format!(
                    "the joint ontology isn't well-formed OWL 2 DL: {}",
                    d.describe(name)
                )));
            }
            #[cfg(test)]
            test_hooks::pause(&test_hooks::AFTER_ADMISSION);

            let (mut restored, mut axioms) = (Vec::with_capacity(premise.axioms.len()), already);
            #[cfg(test)]
            test_hooks::on_restore(
                o.axioms.capacity() * size_of::<Axiom>()
                    + restored.capacity() * size_of::<Axiom>()
                    + p_sources.capacity() * size_of::<Vec<nrese_owl::Source>>()
                    + origin.capacity() * size_of::<Origin>(),
                budget.memory.as_ref().map_or(0, |e| e.used()),
            );
            axioms.reserve(extra_len);
            for (a, from) in take(&mut o.axioms).into_iter().zip(origin) {
                match from {
                    Origin::Premise => restored.push(a),
                    Origin::Conclusion => axioms.push(a),
                }
            }
            (o.axioms, o.sources) = (restored, p_sources);
            (o.anonymous, o.annotation_uses, o.annotation_axioms) = saved;
            Ok(axioms)
        })?;
    // Released once the joint lists are freed: on an early return, `prepared` (declared
    // after it) is dropped first.
    drop(js);
    prepared.axioms = axioms;
    Ok(prepared)
}

/// [`entails_ontology`], each test within what is left of `deadline` (a caller's, that
/// began before this check).
pub(crate) fn entails_ontology_within(
    premise: &Ontology,
    conclusion: &Ontology,
    fresh: &[u64],
    budget: &Budget,
    deadline: Deadline,
) -> Entailed {
    match import_into(premise, conclusion, budget, deadline) {
        Ok(p) => {
            entails_prepared_within(p, !conclusion.anonymous.is_empty(), fresh, budget, deadline)
        }
        Err(unknown) => unknown,
    }
}

/// Runs entailment tests on an already-prepared premise copy and imported conclusion axioms.
pub(crate) fn entails_prepared_within(
    mut prepared: PreparedCheck,
    conclusion_has_anonymous: bool,
    fresh: &[u64],
    budget: &Budget,
    deadline: Deadline,
) -> Entailed {
    let tests: Vec<Test> = take(&mut prepared.axioms)
        .into_iter()
        .map(Test::Axiom)
        .collect();
    // The batch's probe classes are added to the copy and taken out again before it is
    // read. Its compile stops at the task's stop.
    let stop = || {
        deadline.passed()
            || (budget.cancel.as_ref()).is_some_and(nrese_dl::tableau::Cancel::is_cancelled)
    };
    let compiled = prepared
        .premise
        .grow_with(|o, _| Batch::new(o, &tests, budget.memory.as_ref(), &stop));
    let o = &*prepared.premise;
    let mut answer = Entailed::Yes;
    for (index, test) in tests.iter().enumerate() {
        answer = answer.and(compiled.check(index, test, o, fresh, budget, deadline));
        if answer == Entailed::No {
            break;
        }
    }
    if answer == Entailed::No && conclusion_has_anonymous {
        return Entailed::Unknown(
            "not entailed for one value of the conclusion's anonymous individual".into(),
        );
    }
    #[cfg(test)]
    test_hooks::pause(&test_hooks::AFTER_TESTS_DECIDED);
    answer
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use std::cell::{Cell, RefCell};

    use nrese_exec::{Envelope, Reservation};

    type VisitHook = Box<dyn Fn()>;
    type EntryHook = Box<dyn Fn(Option<&Envelope>) -> Option<Reservation<Envelope>>>;
    type PauseHook = Box<dyn FnOnce()>;

    thread_local! {
        /// Run once a scalar check ([`super::entails_within`]) has its verdict, before its
        /// premise copy is let go.
        pub(crate) static AFTER_SCALAR_DECISION: Cell<Option<PauseHook>> = const { Cell::new(None) };
        /// Run once [`super::entails_prepared_within`] has its verdict, before its batch, its
        /// tests and its premise copy are let go.
        pub(crate) static AFTER_TESTS_DECIDED: Cell<Option<PauseHook>> = const { Cell::new(None) };
        /// Run once [`super::admit_and_prepare`] has admitted the joint ontology, before it
        /// rebuilds the premise's copy and lets its joint lists and scratch go.
        pub(crate) static AFTER_ADMISSION: Cell<Option<PauseHook>> = const { Cell::new(None) };
        pub(crate) static IMPORT_VISIT: RefCell<Option<VisitHook>> = const { RefCell::new(None) };
        pub(crate) static IMPORT_ENTRY: RefCell<Option<EntryHook>> = const { RefCell::new(None) };
        pub(crate) static MEMBERSHIP_ENTRY: RefCell<Option<EntryHook>> = const { RefCell::new(None) };
        pub(crate) static IMPORT_CLONED_OPERANDS: Cell<usize> = const { Cell::new(0) };
        static LIVE_MERGE_BYTES: Cell<usize> = const { Cell::new(0) };
        static RESTORE_PEAK: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    }

    /// Runs the hook `hook` holds, once.
    pub(crate) fn pause(hook: &'static std::thread::LocalKey<Cell<Option<PauseHook>>>) {
        if let Some(hook) = hook.take() {
            hook();
        }
    }

    pub(crate) struct TrackedAxioms {
        inner: std::vec::IntoIter<crate::dl::entailment::Axiom>,
        bytes: usize,
    }

    impl Iterator for TrackedAxioms {
        type Item = crate::dl::entailment::Axiom;

        fn next(&mut self) -> Option<Self::Item> {
            self.inner.next()
        }
    }

    impl Drop for TrackedAxioms {
        fn drop(&mut self) {
            LIVE_MERGE_BYTES.with(|c| c.set(c.get().saturating_sub(self.bytes)));
        }
    }

    pub(crate) fn track_axioms(v: Vec<crate::dl::entailment::Axiom>) -> TrackedAxioms {
        let bytes = v.capacity() * std::mem::size_of::<crate::dl::entailment::Axiom>();
        LIVE_MERGE_BYTES.with(|c| c.set(c.get() + bytes));
        TrackedAxioms {
            inner: v.into_iter(),
            bytes,
        }
    }

    pub(crate) fn on_restore(other_live_bytes: usize, reserved_bytes: usize) {
        let total = LIVE_MERGE_BYTES.with(Cell::get) + other_live_bytes;
        RESTORE_PEAK.with(|slot| slot.set(Some((total, reserved_bytes))));
    }

    pub(crate) fn take_restore_peak() -> Option<(usize, usize)> {
        RESTORE_PEAK.with(Cell::take)
    }

    pub(crate) fn visit() {
        IMPORT_VISIT.with(|slot| {
            if let Some(f) = slot.borrow().as_ref() {
                f();
            }
        });
    }

    pub(crate) fn on_entry(envelope: Option<&Envelope>) -> Option<Reservation<Envelope>> {
        IMPORT_ENTRY.with(|slot| slot.borrow().as_ref().and_then(|f| f(envelope)))
    }

    pub(crate) fn on_membership(envelope: Option<&Envelope>) -> Option<Reservation<Envelope>> {
        MEMBERSHIP_ENTRY.with(|slot| slot.borrow().as_ref().and_then(|f| f(envelope)))
    }

    pub(crate) fn record_clone(operands: usize) {
        IMPORT_CLONED_OPERANDS.with(|c| c.set(c.get() + operands));
    }
}

#[cfg(test)]
mod import_tests {
    use super::*;

    /// Structural Specification §2.3: set-valued axiom operands remain sorted
    /// and unique after remapping into the premise's expression interner.
    #[test]
    fn import_keeps_set_operands_canonical() {
        let mut from = Ontology::default();
        let from_b = ExprId(from.classes.intern(ClassExpr::Class(20)));
        let from_a = ExprId(from.classes.intern(ClassExpr::Class(10)));
        let from_c = ExprId(from.classes.intern(ClassExpr::Class(30)));
        let eq = Axiom::EquivalentClasses(vec![from_b, from_a]);
        let disj = Axiom::DisjointClasses(vec![from_b, from_a]);
        let union = Axiom::DisjointUnion(from_c, vec![from_b, from_a]);

        let mut to = Ontology::default();
        let to_a = ExprId(to.classes.intern(ClassExpr::Class(10)));
        let to_b = ExprId(to.classes.intern(ClassExpr::Class(20)));
        let to_c = ExprId(to.classes.intern(ClassExpr::Class(30)));
        assert!(to_a < to_b);

        let (mut cs, mut ms) = (Scratch::default(), Scratch::default());
        let mut import = Import::new(&from, &mut to, &mut cs, &mut ms, Deadline::after(None))
            .map_err(Entailed::from)
            .expect("unbounded import");
        assert_eq!(
            import.axiom(&eq).ok(),
            Some(Axiom::EquivalentClasses(vec![to_a, to_b]))
        );
        assert_eq!(
            import.axiom(&disj).ok(),
            Some(Axiom::DisjointClasses(vec![to_a, to_b]))
        );
        assert_eq!(
            import.axiom(&union).ok(),
            Some(Axiom::DisjointUnion(to_c, vec![to_a, to_b]))
        );
    }

    /// Spec (`copy`: polled by the deadline and the budget's cancellation, the reason kept):
    /// a budget already cancelled makes no copy, and the answer is the cancellation, not a
    /// timeout, however far the deadline.
    #[test]
    fn a_cancelled_budget_makes_no_premise_copy() {
        let mut premise = Ontology::default();
        let c = ExprId(premise.classes.intern(ClassExpr::Class(1)));
        premise.axioms.push(Axiom::ClassAssertion(c, 2));
        premise.sources.push(Vec::new());
        let cancel = nrese_dl::tableau::Cancel::default();
        cancel.cancel();
        let budget = Budget {
            cancel: Some(cancel),
            ..test_budget(None)
        };
        let copied = copy(&premise, &budget, Deadline::NONE).err();
        assert_eq!(copied, Some(Entailed::Unknown("cancelled".to_owned())));
    }

    pub(super) struct StubTerms;

    impl Terms for StubTerms {
        fn kind(&self, _term: u64) -> nrese_owl::TermKind {
            nrese_owl::TermKind::Iri
        }
        fn lexical(&self, _term: u64) -> Option<String> {
            None
        }
        fn iri(&self, _iri: &str) -> Option<u64> {
            None
        }
        fn datatype(&self, _term: u64) -> Option<String> {
            None
        }
        fn iri_text(&self, _term: u64) -> Option<String> {
            None
        }
    }

    pub(super) fn test_budget(memory: Option<nrese_exec::Envelope>) -> Budget {
        Budget {
            timeout: None,
            memory_bytes: None,
            memory,
            workers: nrese_exec::workers::Workers::serial(),
            cancel: None,
            max_nodes: None,
            max_branch_points: None,
            max_merges: None,
            max_join: None,
            explanation_tests: None,
        }
    }

    #[cfg(debug_assertions)]
    fn shared_class_fixture(k: usize, n: usize, with_needing: bool) -> (Ontology, Ontology) {
        let mut premise = Ontology::default();
        premise.axioms.push(Axiom::ObjectCharacteristic(
            Characteristic::Transitive,
            ObjProp::Named(1),
        ));
        premise.sources.push(Vec::new());
        if with_needing {
            premise
                .classes
                .intern(ClassExpr::HasSelf(ObjProp::Named(1)));
        }

        let mut conclusion = Ontology::default();
        let mut cur = ExprId(conclusion.classes.intern(ClassExpr::Class(100)));
        for _ in 0..n {
            cur = ExprId(
                conclusion
                    .classes
                    .intern(ClassExpr::Some(ObjProp::Named(2), cur)),
            );
        }
        let root = cur;
        for i in 0..k {
            let sub = ExprId(
                conclusion
                    .classes
                    .intern(ClassExpr::Class(1_000 + i as u64)),
            );
            conclusion.axioms.push(Axiom::SubClassOf(sub, root));
            conclusion.sources.push(Vec::new());
        }
        conclusion.axioms.sort_unstable();
        (premise, conclusion)
    }

    /// Spec (contracts.md, Cancellation and Work admission; Structural Specification §11.2):
    /// the joint non-simple-property check expands each shared class expression at most once
    /// across axioms, so work stays linear when K and N both double, and an already-passed
    /// deadline at membership entry stops with a typed time Unknown before the walk.
    #[cfg(debug_assertions)]
    #[test]
    fn joint_membership_bounds_shared_class_work() {
        use std::time::Duration;

        let terms = StubTerms;
        let name = |t: u64| format!("t{t}");
        let budget = test_budget(None);
        let generous = Deadline::after(Some(Duration::from_secs(60)));

        // Without cardinalities or self restrictions: generous deadline admits both sizes,
        // and expansions stay within a linear bound in K + N.
        for (k, n) in [(64usize, 64usize), (128, 128)] {
            let (premise, conclusion) = shared_class_fixture(k, n, false);
            let before = nrese_owl::diagnostics::non_simple_expansions();
            let res = admit_and_prepare(&premise, &conclusion, &terms, &name, &budget, generous);
            let expansions = nrese_owl::diagnostics::non_simple_expansions() - before;
            assert!(res.is_ok(), "generous control ({k}, {n}) must admit");
            let bound = 4 * (k + n) as u64;
            assert!(
                expansions <= bound,
                "shared class walk ({k}, {n}) expanded {expansions} nodes (bound {bound})"
            );
        }

        // With an unused self-restriction on the non-simple property so the memoised walk runs:
        // doubling both K and N grows expansions linearly (at most 2.5x), not quadratically (4x).
        let mut counts = Vec::new();
        for (k, n) in [(64usize, 64usize), (128, 128)] {
            let (premise, conclusion) = shared_class_fixture(k, n, true);
            let before = nrese_owl::diagnostics::non_simple_expansions();
            let res = admit_and_prepare(&premise, &conclusion, &terms, &name, &budget, generous);
            let expansions = nrese_owl::diagnostics::non_simple_expansions() - before;
            assert!(
                res.is_ok(),
                "non-empty needing control ({k}, {n}) must admit"
            );
            let bound = 2 * (k + n) as u64 + 16;
            assert!(
                expansions > 0 && expansions <= bound,
                "memoised walk ({k}, {n}) expanded {expansions} nodes (bound {bound})"
            );
            counts.push(expansions);
        }
        assert!(
            counts[1] * 2 <= counts[0] * 5,
            "doubling K and N grew expansions super-linearly: {counts:?}"
        );

        // Deadline already passed at membership entry: stops with typed time Unknown before walk.
        let (premise, conclusion) = shared_class_fixture(64, 64, true);
        let expired = Deadline::after(Some(Duration::ZERO));
        let before = nrese_owl::diagnostics::non_simple_expansions();
        let late = admit_and_prepare(&premise, &conclusion, &terms, &name, &budget, expired);
        let after = nrese_owl::diagnostics::non_simple_expansions() - before;
        match late {
            Err(Entailed::Unknown(why)) => {
                assert_eq!(
                    Limit::named_in(&why),
                    Some(Limit::Time),
                    "expected typed time Unknown, got: {why}"
                );
            }
            other => panic!(
                "expected time Unknown at membership entry, got {}",
                match other {
                    Ok(_) => "Ok(PreparedCheck)".to_owned(),
                    Err(e) => format!("Err({e:?})"),
                }
            ),
        }
        assert_eq!(after, 0, "walk must not run past an expired deadline");
    }

    /// Spec (contracts.md, Memory): restoring the premise axioms after the joint check must
    /// not hold three premise-sized axiom buffers against two reservations; without a cap,
    /// restored axioms and sources preserve their exact order.
    #[test]
    fn restoration_respects_the_joint_envelope() {
        const N: usize = 262_144;
        let mut premise = Ontology::default();
        premise.axioms.reserve_exact(N);
        premise.sources.reserve_exact(N);
        for i in 0..N as u64 {
            premise
                .axioms
                .push(Axiom::ObjectPropertyAssertion(1, 10 + i, 10 + i));
            premise.sources.push(Vec::new());
        }
        premise.axioms.sort_unstable();

        let mut conclusion = Ontology::default();
        conclusion
            .axioms
            .push(Axiom::ObjectPropertyAssertion(1, 1, 2));
        conclusion.sources.push(Vec::new());

        let terms = StubTerms;
        let name = |t: u64| format!("t{t}");
        let generous = Deadline::after(Some(std::time::Duration::from_secs(60)));

        // Envelope sized between the two-buffer and three-buffer peaks.
        let two_buffers = nrese_dl::memory::ontology_bytes(&premise)
            + nrese_dl::memory::ontology_bytes(&conclusion) * 2
            + (N + 1) * (size_of::<Axiom>() + size_of::<Origin>())
            + 65_536;
        let env = nrese_exec::Envelope::exact(Some(two_buffers), None);
        let budget = test_budget(Some(env));

        let _ = test_hooks::take_restore_peak();
        let res = admit_and_prepare(&premise, &conclusion, &terms, &name, &budget, generous);
        match res {
            Ok(_) => {
                let (live, reserved) =
                    test_hooks::take_restore_peak().expect("restore hook must run");
                assert!(
                    live <= reserved && live <= two_buffers,
                    "restore held {live} bytes across live vectors against {reserved} reserved (envelope {two_buffers})"
                );
            }
            Err(Entailed::Unknown(why)) => {
                assert_eq!(
                    Limit::named_in(&why),
                    Some(Limit::Envelope),
                    "expected memory Unknown, got: {why}"
                );
            }
            Err(other) => panic!("unexpected admission error: {other:?}"),
        }

        // No-cap control: restored axioms and sources match the premise in order.
        let prepared = admit_and_prepare(
            &premise,
            &conclusion,
            &terms,
            &name,
            &test_budget(None),
            generous,
        )
        .expect("no-cap control");
        assert_eq!(prepared.premise.axioms, premise.axioms);
        assert_eq!(prepared.premise.sources, premise.sources);
        assert_eq!(prepared.axioms, conclusion.axioms);
    }

    /// Spec (contracts.md, Memory; Structural Specification §11.2): the joint membership
    /// check reserves its non-simple-property memo and stack from the request envelope before
    /// allocating them, answering a typed memory Unknown under a tight envelope while a roomy
    /// envelope reports the non-simple-property violation.
    #[test]
    fn joint_membership_reserves_its_non_simple_memo() {
        use nrese_exec::{Envelope, Reservation};
        use std::time::Duration;

        const CLASSES: usize = 262_144;
        let mut premise = Ontology::default();
        for i in 0..CLASSES as u64 {
            premise.classes.intern(ClassExpr::Class(100 + i));
        }
        premise.axioms.push(Axiom::ObjectCharacteristic(
            Characteristic::Transitive,
            ObjProp::Named(1),
        ));
        premise.sources.push(Vec::new());

        let mut conclusion = Ontology::default();
        let c = ExprId(conclusion.classes.intern(ClassExpr::Class(1)));
        let has_self = ExprId(
            conclusion
                .classes
                .intern(ClassExpr::HasSelf(ObjProp::Named(1))),
        );
        conclusion.axioms.push(Axiom::SubClassOf(c, has_self));
        conclusion.sources.push(Vec::new());

        let terms = StubTerms;
        let name = |t: u64| format!("t{t}");
        let generous = Deadline::after(Some(Duration::from_secs(60)));

        // Tight cell: leave 256 KiB at membership entry, far below a 262,144-class memo.
        let tight_env = Envelope::exact(Some(128 << 20), None);
        test_hooks::MEMBERSHIP_ENTRY.replace(Some(Box::new(|envelope| {
            let env = envelope.expect("bounded envelope");
            let take = env.remaining().saturating_sub(256 << 10);
            let mut held = Reservation::new(env.clone());
            held.charge(take).expect("tighten membership headroom");
            Some(held)
        })));
        let tight = admit_and_prepare(
            &premise,
            &conclusion,
            &terms,
            &name,
            &test_budget(Some(tight_env)),
            generous,
        );
        test_hooks::MEMBERSHIP_ENTRY.replace(None);
        match tight {
            Err(Entailed::Unknown(why)) => {
                assert_eq!(
                    Limit::named_in(&why),
                    Some(Limit::Envelope),
                    "tight memo headroom must answer typed memory Unknown, got: {why}"
                );
            }
            other => panic!(
                "expected memory Unknown on tight memo headroom, got {}",
                match other {
                    Ok(_) => "Ok(PreparedCheck)".to_owned(),
                    Err(e) => format!("Err({e:?})"),
                }
            ),
        }

        // Roomy control: reports the non-simple-property finding.
        let roomy_env = Envelope::exact(Some(128 << 20), None);
        let roomy = admit_and_prepare(
            &premise,
            &conclusion,
            &terms,
            &name,
            &test_budget(Some(roomy_env)),
            generous,
        );
        match roomy {
            Err(Entailed::Unknown(why)) => {
                assert!(
                    why.contains("a non-simple property in a self restriction"),
                    "roomy control must report non-simple restriction, got: {why}"
                );
            }
            other => panic!(
                "expected non-simple Unknown on roomy envelope, got {}",
                match other {
                    Ok(_) => "Ok(PreparedCheck)".to_owned(),
                    Err(e) => format!("Err({e:?})"),
                }
            ),
        }
    }

    /// Spec (contracts.md, Memory; Structural Specification §11.2): a dense shared-operand
    /// class DAG in the joint ontology must keep its live non-simple-property scratch within
    /// the advertised memo reservation and remaining envelope headroom.
    #[cfg(debug_assertions)]
    #[test]
    fn joint_membership_bounds_shared_operand_stack() {
        use nrese_exec::{Envelope, Reservation};
        use std::time::Duration;

        let mut premise = Ontology::default();
        premise.axioms.push(Axiom::ObjectCharacteristic(
            Characteristic::Transitive,
            ObjProp::Named(1),
        ));
        premise.sources.push(Vec::new());

        let mut conclusion = Ontology::default();
        let mut leaves = Vec::with_capacity(512);
        for i in 0..512u64 {
            leaves.push(ExprId(conclusion.classes.intern(ClassExpr::Class(100 + i))));
        }
        let mut prev = ExprId(
            conclusion
                .classes
                .intern(ClassExpr::HasSelf(ObjProp::Named(1))),
        );
        for _ in 0..512usize {
            let mut operands = leaves.clone();
            operands.push(prev);
            prev = ExprId(conclusion.classes.intern(ClassExpr::And(operands)));
        }
        let sub = ExprId(conclusion.classes.intern(ClassExpr::Class(1)));
        conclusion.axioms.push(Axiom::SubClassOf(sub, prev));
        conclusion.sources.push(Vec::new());

        let total_classes = premise.classes.len() + conclusion.classes.len();
        let advertised = nrese_owl::diagnostics::non_simple_memo_bytes(total_classes);
        let headroom = advertised + 4_096;
        let terms = StubTerms;
        let name = |t: u64| format!("t{t}");
        let generous = Deadline::after(Some(Duration::from_secs(60)));

        // Tight cell: leave only the advertised headroom at membership entry.
        let tight_env = Envelope::exact(Some(128 << 20), None);
        test_hooks::MEMBERSHIP_ENTRY.replace(Some(Box::new(move |envelope| {
            let env = envelope.expect("bounded envelope");
            let take = env.remaining().saturating_sub(headroom);
            let mut held = Reservation::new(env.clone());
            held.charge(take).expect("tighten membership headroom");
            Some(held)
        })));
        let _ = nrese_owl::diagnostics::take_non_simple_scratch_peak();
        let tight = admit_and_prepare(
            &premise,
            &conclusion,
            &terms,
            &name,
            &test_budget(Some(tight_env)),
            generous,
        );
        test_hooks::MEMBERSHIP_ENTRY.replace(None);
        let tight_peak = nrese_owl::diagnostics::take_non_simple_scratch_peak();
        match tight {
            Err(Entailed::Unknown(why)) if Limit::named_in(&why) == Some(Limit::Envelope) => {
                assert!(
                    tight_peak <= headroom,
                    "refused pass held {tight_peak} scratch bytes past headroom {headroom}"
                );
            }
            Err(Entailed::Unknown(why))
                if why.contains("a non-simple property in a self restriction") =>
            {
                assert!(
                    tight_peak <= advertised && tight_peak <= headroom,
                    "live scratch {tight_peak} exceeded advertised memo {advertised} (headroom {headroom})"
                );
            }
            other => panic!(
                "expected memory or non-simple Unknown, got {}",
                match other {
                    Ok(_) => "Ok(PreparedCheck)".to_owned(),
                    Err(e) => format!("Err({e:?})"),
                }
            ),
        }

        // Roomy control: reports the self-restriction finding within the advertised bound.
        let roomy_env = Envelope::exact(Some(128 << 20), None);
        let _ = nrese_owl::diagnostics::take_non_simple_scratch_peak();
        let roomy = admit_and_prepare(
            &premise,
            &conclusion,
            &terms,
            &name,
            &test_budget(Some(roomy_env)),
            generous,
        );
        let roomy_peak = nrese_owl::diagnostics::take_non_simple_scratch_peak();
        match roomy {
            Err(Entailed::Unknown(why)) => {
                assert!(
                    why.contains("a non-simple property in a self restriction"),
                    "roomy control must report non-simple restriction, got: {why}"
                );
                assert!(
                    roomy_peak <= advertised,
                    "roomy live scratch {roomy_peak} exceeded advertised memo {advertised}"
                );
            }
            other => panic!(
                "expected non-simple Unknown on roomy envelope, got {}",
                match other {
                    Ok(_) => "Ok(PreparedCheck)".to_owned(),
                    Err(e) => format!("Err({e:?})"),
                }
            ),
        }
    }
}
