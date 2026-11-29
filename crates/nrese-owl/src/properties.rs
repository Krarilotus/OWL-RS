//! The properties an axiom mentions, object and data alike, in its class expressions too:
//! for the built-in properties ([`crate::mapping::BuiltinProperties`]), which the
//! normalisation must not take for ordinary ones.

use std::collections::HashSet;

use nrese_exec::Stop;

use crate::mapping::Ontology;
use crate::model::{Axiom, ClassExpr, ExprId, ObjProp, Term};
use crate::poll::Poll;

/// Whether `axiom` mentions a property `wanted` holds of (not counting a declaration).
pub(crate) fn mentions(ontology: &Ontology, axiom: &Axiom, wanted: &dyn Fn(Term) -> bool) -> bool {
    mentions_with(axiom, wanted, &|x| in_expr(ontology, x, wanted))
}

/// The built-in object and data properties, in this order: [`Mentions`]'s bits.
pub(crate) const TOP_OBJECT: usize = 0;
pub(crate) const BOTTOM_OBJECT: usize = 1;
pub(crate) const TOP_DATA: usize = 2;
pub(crate) const BOTTOM_DATA: usize = 3;

/// Which built-in properties each class expression of an ontology mentions, at any depth:
/// made once per ontology, for every axiom's question, in one pass over its expressions in
/// id order (an expression's operands are interned before it, so theirs are known), each
/// expression and operand a unit of `poll`'s.
pub(crate) struct Mentions {
    terms: [Option<Term>; 4],
    masks: Vec<u8>,
}

impl Mentions {
    pub(crate) fn of(o: &Ontology, poll: &mut Poll<'_>) -> Result<Self, Stop> {
        let b = o.builtin;
        let terms = [b.top_object, b.bottom_object, b.top_data, b.bottom_data];
        let bits = |t: Term| {
            (0..4)
                .filter(|&i| terms[i] == Some(t))
                .fold(0u8, |m, i| m | (1 << i))
        };
        let mut masks: Vec<u8> = Vec::with_capacity(o.classes.len());
        for id in 0..o.classes.len() as u32 {
            poll.tick(1)?;
            let mask = match o.classes.get(id) {
                ClassExpr::And(xs) | ClassExpr::Or(xs) => {
                    let mut mask = 0;
                    for part in xs.chunks(nrese_exec::POLL_UNITS as usize) {
                        poll.tick(part.len())?;
                        mask = part.iter().fold(mask, |m, x| m | masks[x.0 as usize]);
                    }
                    mask
                }
                ClassExpr::Not(x) => masks[x.0 as usize],
                ClassExpr::Some(r, x)
                | ClassExpr::All(r, x)
                | ClassExpr::Min(_, r, x)
                | ClassExpr::Max(_, r, x)
                | ClassExpr::Exact(_, r, x) => bits(r.named()) | masks[x.0 as usize],
                ClassExpr::HasValue(r, _) | ClassExpr::HasSelf(r) => bits(r.named()),
                ClassExpr::DataSome(d, _)
                | ClassExpr::DataAll(d, _)
                | ClassExpr::DataHasValue(d, _)
                | ClassExpr::DataMin(_, d, _)
                | ClassExpr::DataMax(_, d, _)
                | ClassExpr::DataExact(_, d, _) => bits(*d),
                ClassExpr::Class(_)
                | ClassExpr::Thing
                | ClassExpr::Nothing
                | ClassExpr::OneOf(_) => 0,
            };
            masks.push(mask);
        }
        Ok(Self { terms, masks })
    }

    /// Whether `axiom` mentions built-in property `which` ([`TOP_OBJECT`] and the rest).
    pub(crate) fn in_axiom(&self, axiom: &Axiom, which: usize) -> bool {
        let Some(term) = self.terms[which] else {
            return false;
        };
        let bit = 1u8 << which;
        mentions_with(axiom, &|t| t == term, &|x| {
            (self.masks[x.0 as usize] & bit) != 0
        })
    }
}

/// [`mentions`], an expression asked of by `in_expr`.
fn mentions_with(
    axiom: &Axiom,
    wanted: &dyn Fn(Term) -> bool,
    in_expr: &dyn Fn(ExprId) -> bool,
) -> bool {
    let p = |r: &ObjProp| wanted(r.named());
    let ps = |rs: &[ObjProp]| rs.iter().any(p);
    let ds = |ts: &[Term]| ts.iter().any(|&t| wanted(t));
    let in_exprs = |xs: &[ExprId]| xs.iter().any(|&x| in_expr(x));
    match axiom {
        Axiom::Declaration(..) => false,
        Axiom::SubClassOf(a, b) => in_exprs(&[*a, *b]),
        Axiom::EquivalentClasses(xs) | Axiom::DisjointClasses(xs) => in_exprs(xs),
        Axiom::DisjointUnion(_, xs) => in_exprs(xs),
        Axiom::SubObjectPropertyOf(chain, sup) => ps(chain) || p(sup),
        Axiom::EquivalentObjectProperties(rs) | Axiom::DisjointObjectProperties(rs) => ps(rs),
        Axiom::InverseObjectProperties(a, b) => p(a) || p(b),
        Axiom::ObjectPropertyDomain(r, c) | Axiom::ObjectPropertyRange(r, c) => {
            p(r) || in_exprs(&[*c])
        }
        Axiom::ObjectCharacteristic(_, r) => p(r),
        Axiom::SubDataPropertyOf(a, b) => wanted(*a) || wanted(*b),
        Axiom::EquivalentDataProperties(ts) | Axiom::DisjointDataProperties(ts) => ds(ts),
        Axiom::DataPropertyDomain(d, c) => wanted(*d) || in_exprs(&[*c]),
        Axiom::DataPropertyRange(d, _) | Axiom::FunctionalDataProperty(d) => wanted(*d),
        Axiom::DatatypeDefinition(..)
        | Axiom::SameIndividual(_)
        | Axiom::DifferentIndividuals(_) => false,
        Axiom::HasKey(c, rs, ts) => in_exprs(&[*c]) || ps(rs) || ds(ts),
        Axiom::ClassAssertion(c, _) => in_exprs(&[*c]),
        Axiom::ObjectPropertyAssertion(r, ..)
        | Axiom::NegativeObjectPropertyAssertion(r, ..)
        | Axiom::DataPropertyAssertion(r, ..)
        | Axiom::NegativeDataPropertyAssertion(r, ..) => wanted(*r),
    }
}

fn in_expr(ontology: &Ontology, id: ExprId, wanted: &dyn Fn(Term) -> bool) -> bool {
    let mut stack = vec![id];
    let mut seen = HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        match ontology.class(id) {
            ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing | ClassExpr::OneOf(_) => {}
            ClassExpr::And(xs) | ClassExpr::Or(xs) => stack.extend(xs),
            ClassExpr::Not(x) => stack.push(*x),
            ClassExpr::Some(r, x)
            | ClassExpr::All(r, x)
            | ClassExpr::Min(_, r, x)
            | ClassExpr::Max(_, r, x)
            | ClassExpr::Exact(_, r, x) => {
                if wanted(r.named()) {
                    return true;
                }
                stack.push(*x);
            }
            ClassExpr::HasValue(r, _) | ClassExpr::HasSelf(r) => {
                if wanted(r.named()) {
                    return true;
                }
            }
            ClassExpr::DataSome(d, _)
            | ClassExpr::DataAll(d, _)
            | ClassExpr::DataHasValue(d, _)
            | ClassExpr::DataMin(_, d, _)
            | ClassExpr::DataMax(_, d, _)
            | ClassExpr::DataExact(_, d, _) => {
                if wanted(*d) {
                    return true;
                }
            }
        }
    }
    false
}
