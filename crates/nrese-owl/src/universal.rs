//! The universal object property `owl:topObjectProperty` (U) through a hub: a fresh
//! individual `h` that every element reaches by a fresh role `u` (`⊤ ⊑ ∃u.{h}`). Then
//! `∀U.C ≡ ∀u.∀u⁻.C` and `∃U.C ≡ ∃u.∃u⁻.C`: from any element, `u` leads to `h` and `u⁻`
//! from `h` to every element. A model of the original ontology becomes one of the
//! encoding by `u := Δ × {h}` with `h` any element, and a model of the encoding is one of
//! the original as it is, so consistency and entailments over the original signature
//! are kept (the "nominal hub" form of SROIQ's universal-role elimination, Horrocks,
//! Kutz and Sattler, KR 2006, Lemma 8, where a reflexive, symmetric, transitive superrole
//! of every role plays the hub's part; the hub needs no role hierarchy and keeps `u`
//! simple).
//!
//! `u` and `h` reuse the term of `owl:topObjectProperty` (as a role and as an individual):
//! after the rewriting, nothing else means it.
//!
//! The other axioms over U: an assertion `U(a, b)` holds (left out); `¬U(a, b)` is
//! inconsistent; `R ⊑ U` and the characteristics U has (transitive, symmetric,
//! reflexive) hold; a domain or range of U holds of everything. U in a chain, as the
//! subproperty of `R`, equivalent to `R` or the inverse of `R` is `u ∘ u⁻` in the chain:
//! `R` is then universal (`u ∘ u⁻ ⊑ R`), through `R`'s automaton. U in a key is a
//! condition every pair of named individuals meets (each is U-related to the other), so
//! it is left out of the key.
//!
//! What stays unsupported is what OWL 2 DL rules out: U is composite (*OWL 2 Structural
//! Specification* §11.1), so it isn't simple, and §11.2's restriction on simple roles
//! keeps it out of cardinalities, `Self`, and functional, inverse-functional,
//! irreflexive, asymmetric and disjoint property axioms. (`Self` over U holds of
//! everything and is kept.)

use std::collections::HashMap;

use nrese_exec::Stop;

use crate::mapping::{AssertionEvidence, OntologyData, ReadView};
use crate::model::{Axiom, Characteristic, ClassExpr, ExprId, ObjProp, Term};
use crate::poll::Poll;
use crate::properties::{Mentions, TOP_OBJECT};

/// The rewriting of an ontology that uses `owl:topObjectProperty`.
pub(crate) struct Rewritten<A> {
    /// The ontology with U encoded; axioms keep their indexes (one left out becomes a
    /// declaration-free `⊤ ⊑ ⊤`).
    pub ontology: OntologyData<A>,
    /// The axioms that can't be encoded.
    pub unsupported: Vec<usize>,
    /// The axioms whose encoding goes through the hub, each a source of the hub axiom
    /// (none: no hub).
    pub uses: Vec<usize>,
    /// The hub's role and individual.
    pub hub: Term,
    /// Roles an axiom makes universal beyond its rewritten form (an equivalence of U with
    /// two or more properties keeps their equivalence and makes the first universal):
    /// `u ∘ u⁻ ⊑ R` from the axiom.
    pub universal: Vec<(ObjProp, usize)>,
}

struct Rw<'a, 'p> {
    o: &'a mut ReadView,
    top: Term,
    /// The task's stop, a unit an expression and an operand.
    poll: &'a mut Poll<'p>,
    /// Why the rewrite stopped, once it has: every walk then answers `None`.
    stopped: Option<Stop>,
    /// Each expression encoded so far, by its original id, with whether its encoding goes
    /// through the hub; `None` where it can't be encoded. A shared expression is encoded
    /// once per rewrite, whichever axioms reach it.
    memo: HashMap<ExprId, Option<(ExprId, bool)>>,
    /// The axiom being rewritten went through the hub.
    hubbed: bool,
    /// The roles the axiom being rewritten makes universal beyond its rewritten form.
    universal: Vec<ObjProp>,
}

impl Rw<'_, '_> {
    fn e(&mut self, x: ClassExpr) -> ExprId {
        ExprId(self.o.classes.intern(x))
    }

    fn is_top(&self, r: ObjProp) -> bool {
        r.named() == self.top
    }

    /// Counts `units` of work: false once stopped.
    fn tick(&mut self, units: usize) -> bool {
        if self.stopped.is_none()
            && let Err(stop) = self.poll.tick(units)
        {
            self.stopped = Some(stop);
        }
        self.stopped.is_none()
    }

    /// `xs` sorted ([`Poll::sort`]), deduplicated where `dedup`: false once stopped.
    fn sort(&mut self, xs: &mut Vec<ExprId>, dedup: bool) -> bool {
        let sorted = match dedup {
            true => self.poll.canonical(xs),
            false => self.poll.sort(xs),
        };
        if let Err(stop) = sorted {
            self.stopped.get_or_insert(stop);
        }
        self.stopped.is_none()
    }

    /// `∃U.C` or `∀U.C` through the hub.
    fn through_hub(&mut self, some: bool, c: ExprId) -> ExprId {
        let (u, back) = (ObjProp::Named(self.top), ObjProp::Inverse(self.top));
        if some {
            let inner = self.e(ClassExpr::Some(back, c));
            self.e(ClassExpr::Some(u, inner))
        } else {
            let inner = self.e(ClassExpr::All(back, c));
            self.e(ClassExpr::All(u, inner))
        }
    }

    /// `chain` with each U (or its inverse, U again) as `u ∘ u⁻`.
    fn chain(&mut self, chain: &[ObjProp]) -> Vec<ObjProp> {
        let mut out = Vec::with_capacity(chain.len() + 1);
        for &r in chain {
            if self.is_top(r) {
                self.hubbed = true;
                out.extend([ObjProp::Named(self.top), ObjProp::Inverse(self.top)]);
            } else {
                out.push(r);
            }
        }
        out
    }

    /// `u ∘ u⁻ ⊑ r`: `r` is universal.
    fn universal(&mut self, r: ObjProp) -> Axiom {
        let top = ObjProp::Named(self.top);
        Axiom::SubObjectPropertyOf(self.chain(&[top]), r)
    }

    /// `e` with U encoded; `None` where it can't be, or once stopped. Rebuilt from its
    /// operands up, each from the left, with a stack of its own (the nesting depth is no
    /// call depth), each expression read in place and encoded once per rewrite (`memo`).
    fn expr(&mut self, e: ExprId) -> Option<ExprId> {
        // The expressions waiting for their operands, each with those encoded so far and
        // whether one of them goes through the hub.
        let mut open: Vec<(ExprId, Vec<ExprId>, bool)> = Vec::new();
        let mut next = e;
        loop {
            if !self.tick(1) {
                return None;
            }
            let mut done = match self.memo.get(&next).copied() {
                Some(Some(found)) => Some(found),
                Some(None) => return self.unsupported(open),
                None => match *self.o.classes.get(next.0) {
                    // Every element is U-related to every individual and to itself.
                    ClassExpr::HasValue(r, _) | ClassExpr::HasSelf(r) if self.is_top(r) => {
                        Some((self.e(ClassExpr::Thing), false))
                    }
                    ClassExpr::Min(_, r, _)
                    | ClassExpr::Max(_, r, _)
                    | ClassExpr::Exact(_, r, _)
                        if self.is_top(r) =>
                    {
                        self.memo.insert(next, None);
                        return self.unsupported(open);
                    }
                    ClassExpr::And(_)
                    | ClassExpr::Or(_)
                    | ClassExpr::Not(_)
                    | ClassExpr::Some(..)
                    | ClassExpr::All(..)
                    | ClassExpr::Min(..)
                    | ClassExpr::Max(..)
                    | ClassExpr::Exact(..) => {
                        open.push((next, Vec::new(), false));
                        None
                    }
                    _ => Some((next, false)),
                },
            };
            loop {
                let Some((x, encoded, hub)) = open.last_mut() else {
                    let (x, hub) = done.expect("an expression is encoded");
                    self.hubbed |= hub;
                    return Some(x);
                };
                if let Some((y, through)) = done.take() {
                    encoded.push(y);
                    *hub |= through;
                }
                let operand = match self.o.classes.get(x.0) {
                    ClassExpr::And(xs) | ClassExpr::Or(xs) => xs.get(encoded.len()).copied(),
                    ClassExpr::Not(c)
                    | ClassExpr::Some(_, c)
                    | ClassExpr::All(_, c)
                    | ClassExpr::Min(_, _, c)
                    | ClassExpr::Max(_, _, c)
                    | ClassExpr::Exact(_, _, c) => encoded.is_empty().then_some(*c),
                    _ => None,
                };
                if let Some(operand) = operand {
                    next = operand;
                    break;
                }
                let (x, mut xs, hub) = open.pop().expect("an open expression");
                let set = matches!(
                    self.o.classes.get(x.0),
                    ClassExpr::And(_) | ClassExpr::Or(_)
                );
                if set && !self.sort(&mut xs, true) {
                    return None;
                }
                let (id, through) = match *self.o.classes.get(x.0) {
                    ClassExpr::And(_) => (self.e(ClassExpr::And(xs)), false),
                    ClassExpr::Or(_) => (self.e(ClassExpr::Or(xs)), false),
                    ClassExpr::Not(_) => (self.e(ClassExpr::Not(xs[0])), false),
                    ClassExpr::Some(r, _) if self.is_top(r) => {
                        (self.through_hub(true, xs[0]), true)
                    }
                    ClassExpr::All(r, _) if self.is_top(r) => {
                        (self.through_hub(false, xs[0]), true)
                    }
                    ClassExpr::Some(r, _) => (self.e(ClassExpr::Some(r, xs[0])), false),
                    ClassExpr::All(r, _) => (self.e(ClassExpr::All(r, xs[0])), false),
                    ClassExpr::Min(n, r, _) => (self.e(ClassExpr::Min(n, r, xs[0])), false),
                    ClassExpr::Max(n, r, _) => (self.e(ClassExpr::Max(n, r, xs[0])), false),
                    ClassExpr::Exact(n, r, _) => (self.e(ClassExpr::Exact(n, r, xs[0])), false),
                    _ => unreachable!("only an expression with operands waits for them"),
                };
                self.memo.insert(x, Some((id, hub || through)));
                done = Some((id, hub || through));
            }
        }
    }

    /// The expressions `open` waited for can't be encoded either, and are kept so.
    fn unsupported(&mut self, open: Vec<(ExprId, Vec<ExprId>, bool)>) -> Option<ExprId> {
        for (x, ..) in open {
            self.memo.insert(x, None);
        }
        None
    }

    /// `xs` rewritten, sorted, repeats kept: two operands of a disjointness that become
    /// one (`∃U.{a}` and `⊤` are both `⊤`) say that it is empty, which dropping the repeat
    /// would lose (the normaliser takes the pair as `X ⊑ ⊥`).
    fn disjoint(&mut self, xs: &[ExprId]) -> Option<Vec<ExprId>> {
        let mut out: Vec<ExprId> = xs.iter().map(|&x| self.expr(x)).collect::<Option<_>>()?;
        self.sort(&mut out, false).then_some(out)
    }

    fn exprs(&mut self, xs: &[ExprId]) -> Option<Vec<ExprId>> {
        let mut out: Vec<ExprId> = xs.iter().map(|&x| self.expr(x)).collect::<Option<_>>()?;
        self.sort(&mut out, true).then_some(out)
    }

    /// `axiom` with U encoded: `Some(None)` where it holds and is left out, `None` where
    /// it can't be encoded.
    fn axiom(&mut self, axiom: &Axiom) -> Option<Option<Axiom>> {
        let thing = self.e(ClassExpr::Thing);
        let nothing = self.e(ClassExpr::Nothing);
        let top_term = self.top;
        let top = |r: &ObjProp| r.named() == top_term;
        Some(Some(match axiom {
            Axiom::SubClassOf(a, b) => Axiom::SubClassOf(self.expr(*a)?, self.expr(*b)?),
            Axiom::EquivalentClasses(xs) => Axiom::EquivalentClasses(self.exprs(xs)?),
            Axiom::DisjointClasses(xs) => Axiom::DisjointClasses(self.disjoint(xs)?),
            Axiom::DisjointUnion(c, xs) => Axiom::DisjointUnion(self.expr(*c)?, self.disjoint(xs)?),
            Axiom::ClassAssertion(c, a) => Axiom::ClassAssertion(self.expr(*c)?, *a),
            Axiom::DataPropertyDomain(d, c) => Axiom::DataPropertyDomain(*d, self.expr(*c)?),
            Axiom::HasKey(c, rs, ds) => {
                let rs: Vec<ObjProp> = rs.iter().copied().filter(|r| !top(r)).collect();
                Axiom::HasKey(self.expr(*c)?, rs, ds.clone())
            }
            Axiom::ObjectPropertyDomain(r, c) | Axiom::ObjectPropertyRange(r, c) => {
                let c = self.expr(*c)?;
                if top(r) {
                    Axiom::SubClassOf(thing, c)
                } else if matches!(axiom, Axiom::ObjectPropertyDomain(..)) {
                    Axiom::ObjectPropertyDomain(*r, c)
                } else {
                    Axiom::ObjectPropertyRange(*r, c)
                }
            }
            Axiom::ObjectPropertyAssertion(p, ..) if *p == self.top => return Some(None),
            Axiom::NegativeObjectPropertyAssertion(p, a, _) if *p == self.top => {
                Axiom::ClassAssertion(nothing, *a)
            }
            Axiom::SubObjectPropertyOf(chain, sup) => {
                if top(sup) {
                    return Some(None);
                }
                Axiom::SubObjectPropertyOf(self.chain(chain), *sup)
            }
            Axiom::ObjectCharacteristic(kind, r) if top(r) => match kind {
                Characteristic::Transitive
                | Characteristic::Symmetric
                | Characteristic::Reflexive => return Some(None),
                _ => return None,
            },
            Axiom::EquivalentObjectProperties(rs) if rs.iter().any(top) => {
                let rest: Vec<ObjProp> = rs.iter().copied().filter(|r| !top(r)).collect();
                match rest[..] {
                    [] => return Some(None),
                    [r] => self.universal(r),
                    _ => {
                        self.hubbed = true;
                        self.universal.push(rest[0]);
                        Axiom::EquivalentObjectProperties(rest)
                    }
                }
            }
            Axiom::DisjointObjectProperties(rs) if rs.iter().any(top) => return None,
            // `R ≡ U⁻ = U`.
            Axiom::InverseObjectProperties(a, b) if top(a) || top(b) => {
                if top(a) && top(b) {
                    return Some(None);
                }
                self.universal(if top(a) { *b } else { *a })
            }
            other => other.clone(),
        }))
    }
}

/// `ontology` with `owl:topObjectProperty` (its term `top`) encoded through the hub, the
/// axioms that mention it found by `mentions` (`ontology`'s): each axiom a unit of
/// `poll`'s, each expression encoded once. Stopped, it is that stop.
pub(crate) fn rewrite<A: AssertionEvidence>(
    ontology: &OntologyData<A>,
    top: Term,
    mentions: &Mentions,
    poll: &mut Poll<'_>,
) -> Result<Rewritten<A>, Stop> {
    let mut o = ontology.cloned_within(poll)?;
    let (mut unsupported, mut uses) = (Vec::new(), Vec::new());
    let mut rw = Rw {
        o: &mut o,
        top,
        poll,
        stopped: None,
        memo: HashMap::new(),
        hubbed: false,
        universal: Vec::new(),
    };
    let mut universal = Vec::new();
    for (index, axiom) in ontology.axioms.iter().enumerate() {
        if !rw.tick(1) {
            break;
        }
        if !mentions.in_axiom(axiom, TOP_OBJECT) {
            continue;
        }
        let thing = rw.e(ClassExpr::Thing);
        rw.hubbed = false;
        let rewritten = rw.axiom(axiom);
        if rw.stopped.is_some() {
            break;
        }
        universal.extend(rw.universal.drain(..).map(|r| (r, index)));
        // Only an axiom that goes through the hub needs it: `R ⊑ U`, a domain of U and
        // the like hold or become plain axioms, and a hub there would only add a nominal
        // to every element (no class of such an ontology could be decided by
        // saturation alone).
        if rw.hubbed {
            uses.push(index);
        }
        // In place: the copy's other axioms are as they were.
        rw.o.axioms[index] = match rewritten {
            Some(Some(a)) => a,
            Some(None) => Axiom::SubClassOf(thing, thing),
            None => {
                unsupported.push(index);
                Axiom::SubClassOf(thing, thing)
            }
        };
    }
    if let Some(stop) = rw.stopped {
        return Err(stop);
    }
    Ok(Rewritten {
        ontology: o,
        unsupported,
        uses,
        hub: top,
        universal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ontology;

    /// `o` rewritten, nothing stopping it.
    fn rewrite(o: &Ontology, top: Term) -> Rewritten<()> {
        let mut poll = Poll::unstopped();
        let mentions = Mentions::of(o, &mut poll).expect("never stops");
        super::rewrite(o, top, &mentions, &mut poll).expect("never stops")
    }

    /// Guard: `R ⊑ U` holds and is left out; with no axiom going through the hub, the
    /// clauses get no hub (a hub's nominal would reach every element: no class could be
    /// decided by saturation alone; ore_ont_2738).
    #[test]
    fn a_subproperty_of_the_universal_property_needs_no_hub() {
        let (r, top) = (1, 2);
        let mut o = Ontology::default();
        o.builtin.top_object = Some(top);
        o.axioms = vec![Axiom::SubObjectPropertyOf(
            vec![ObjProp::Named(r)],
            ObjProp::Named(top),
        )];
        o.sources = vec![Vec::new()];
        assert!(rewrite(&o, top).uses.is_empty());
        // `∀U.C` goes through it.
        let c = ExprId(o.classes.intern(ClassExpr::Class(3)));
        let all = ExprId(o.classes.intern(ClassExpr::All(ObjProp::Named(top), c)));
        let thing = ExprId(o.classes.intern(ClassExpr::Thing));
        o.axioms.push(Axiom::SubClassOf(thing, all));
        o.sources.push(Vec::new());
        assert_eq!(rewrite(&o, top).uses, vec![1]);
    }
}
