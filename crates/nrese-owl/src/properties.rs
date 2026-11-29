//! The properties an axiom mentions, object and data alike, in its class expressions too:
//! for the built-in properties ([`crate::mapping::BuiltinProperties`]), which the
//! normalisation must not take for ordinary ones.

use std::collections::HashSet;

use nrese_exec::Stop;

use crate::mapping::Ontology;
use crate::model::{Axiom, ClassExpr, ExprId, ObjProp, Term};
use crate::poll::Poll;

/// Whether `axiom` mentions a property `wanted` holds of (not counting a declaration).
pub(crate) fn mentions(
    ontology: &Ontology,
    axiom: &Axiom,
    wanted: &dyn Fn(Term) -> bool,
    poll: &mut Poll<'_>,
) -> Result<bool, Stop> {
    let mut seen = HashSet::new();
    let mut stack = Vec::new();
    let mut result = Ok(false);
    let found = mentions_with(axiom, wanted, |root| {
        stack.push(root);
        result = in_expr(ontology, wanted, &mut seen, &mut stack, poll);
        !matches!(result, Ok(false))
    });
    result.map(|_| found)
}

/// The built-in object and data properties, in this order: [`Mentions`]'s bits.
pub(crate) const TOP_OBJECT: usize = 0;
pub(crate) const BOTTOM_OBJECT: usize = 1;
pub(crate) const TOP_DATA: usize = 2;
pub(crate) const BOTTOM_DATA: usize = 3;

/// Which built-in properties each class expression of an ontology mentions, at any depth:
/// made once per ontology, for every axiom's question, each expression settled once after
/// its operands, depth first from each in id order with a stack of its own. Where the
/// ontology was read, an expression's operands are interned before it, so each is settled
/// when it is met and the stack holds one expression; an operand interned later (a library
/// caller's interner) is settled first. Each expression and operand a unit of `poll`'s.
pub(crate) struct Mentions {
    terms: [Option<Term>; 4],
    masks: Vec<u8>,
}

/// A mask not settled yet, and one whose expression is being settled: neither has any of
/// the four bits a mask uses.
const UNSETTLED: u8 = u8::MAX;
const SETTLING: u8 = u8::MAX - 1;

impl Mentions {
    pub(crate) fn of(o: &Ontology, poll: &mut Poll<'_>) -> Result<Self, Stop> {
        let b = o.builtin;
        let terms = [b.top_object, b.bottom_object, b.top_data, b.bottom_data];
        let bits = |t: Term| {
            (0..4)
                .filter(|&i| terms[i] == Some(t))
                .fold(0u8, |m, i| m | (1 << i))
        };
        // The bits of the expression itself, without its operands'.
        let own = |x: &ClassExpr| match x {
            ClassExpr::Some(r, _)
            | ClassExpr::All(r, _)
            | ClassExpr::Min(_, r, _)
            | ClassExpr::Max(_, r, _)
            | ClassExpr::Exact(_, r, _)
            | ClassExpr::HasValue(r, _)
            | ClassExpr::HasSelf(r) => bits(r.named()),
            ClassExpr::DataSome(d, _)
            | ClassExpr::DataAll(d, _)
            | ClassExpr::DataHasValue(d, _)
            | ClassExpr::DataMin(_, d, _)
            | ClassExpr::DataMax(_, d, _)
            | ClassExpr::DataExact(_, d, _) => bits(*d),
            _ => 0,
        };
        let mut masks = vec![UNSETTLED; o.classes.len()];
        // Each expression being settled: the next operand to read and its mask so far.
        let mut stack: Vec<(u32, usize, u8)> = Vec::new();
        let mut read = 0;
        for root in 0..o.classes.len() as u32 {
            if masks[root as usize] != UNSETTLED {
                continue;
            }
            poll.tick(1)?;
            masks[root as usize] = SETTLING;
            stack.push((root, 0, own(o.classes.get(root))));
            while let Some((id, next, mask)) = stack.last_mut() {
                let operands = operands(o.classes.get(*id));
                let mut unsettled = None;
                while let Some(&x) = operands.get(*next) {
                    match masks[x.0 as usize] {
                        UNSETTLED => {
                            unsettled = Some(x.0);
                            break;
                        }
                        // On the stack: a cycle, which an interner can't make.
                        SETTLING => {}
                        m => *mask |= m,
                    }
                    *next += 1;
                    read += 1;
                    if read == CHUNK {
                        poll.tick(read)?;
                        read = 0;
                    }
                }
                if let Some(x) = unsettled {
                    poll.tick(1)?;
                    masks[x as usize] = SETTLING;
                    stack.push((x, 0, own(o.classes.get(x))));
                    continue;
                }
                masks[*id as usize] = *mask;
                stack.pop();
            }
        }
        poll.tick(read)?;
        Ok(Self { terms, masks })
    }

    /// Whether `axiom` mentions built-in property `which` ([`TOP_OBJECT`] and the rest).
    pub(crate) fn in_axiom(&self, axiom: &Axiom, which: usize) -> bool {
        let Some(term) = self.terms[which] else {
            return false;
        };
        let bit = 1u8 << which;
        mentions_with(axiom, &|t| t == term, |x: ExprId| {
            (self.masks[x.0 as usize] & bit) != 0
        })
    }
}

/// The operands of `x`: its list, or its one complement or filler class.
fn operands(x: &ClassExpr) -> &[ExprId] {
    match x {
        ClassExpr::And(xs) | ClassExpr::Or(xs) => xs,
        ClassExpr::Not(x)
        | ClassExpr::Some(_, x)
        | ClassExpr::All(_, x)
        | ClassExpr::Min(_, _, x)
        | ClassExpr::Max(_, _, x)
        | ClassExpr::Exact(_, _, x) => std::slice::from_ref(x),
        _ => &[],
    }
}

/// The most operands [`Mentions::of`] reads before it counts them.
const CHUNK: usize = nrese_exec::POLL_UNITS as usize;

/// [`mentions`], an expression asked of by `in_expr`.
fn mentions_with(
    axiom: &Axiom,
    wanted: &dyn Fn(Term) -> bool,
    mut in_expr: impl FnMut(ExprId) -> bool,
) -> bool {
    let p = |r: &ObjProp| wanted(r.named());
    let ps = |rs: &[ObjProp]| rs.iter().any(p);
    let ds = |ts: &[Term]| ts.iter().any(|&t| wanted(t));
    let mut in_exprs = |xs: &[ExprId]| xs.iter().copied().any(&mut in_expr);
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

fn in_expr(
    ontology: &Ontology,
    wanted: &dyn Fn(Term) -> bool,
    seen: &mut HashSet<ExprId>,
    stack: &mut Vec<ExprId>,
    poll: &mut Poll<'_>,
) -> Result<bool, Stop> {
    while let Some(id) = stack.pop() {
        poll.tick(1)?;
        if !seen.insert(id) {
            continue;
        }
        let expr = ontology.class(id);
        let found = match expr {
            ClassExpr::Some(r, _)
            | ClassExpr::All(r, _)
            | ClassExpr::Min(_, r, _)
            | ClassExpr::Max(_, r, _)
            | ClassExpr::Exact(_, r, _)
            | ClassExpr::HasValue(r, _)
            | ClassExpr::HasSelf(r) => wanted(r.named()),
            ClassExpr::DataSome(d, _)
            | ClassExpr::DataAll(d, _)
            | ClassExpr::DataHasValue(d, _)
            | ClassExpr::DataMin(_, d, _)
            | ClassExpr::DataMax(_, d, _)
            | ClassExpr::DataExact(_, d, _) => wanted(*d),
            _ => false,
        };
        if found {
            return Ok(true);
        }
        poll.extend(stack, operands(expr), |x| x)?;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::hint::black_box;
    use std::time::Instant;

    use super::{Mentions, TOP_OBJECT, mentions};
    use crate::mapping::Ontology;
    use crate::model::{Axiom, ClassExpr, ExprId, ObjProp};
    use crate::poll::Poll;

    fn shared_tail(n: u32) -> (Ontology, Axiom) {
        let mut o = Ontology::default();
        let mut tail = ExprId(o.classes.intern(ClassExpr::Thing));
        for _ in 0..n {
            tail = ExprId(o.classes.intern(ClassExpr::Some(ObjProp::Named(0), tail)));
        }
        let roots = (1..=n)
            .map(|r| {
                ExprId(
                    o.classes
                        .intern(ClassExpr::Some(ObjProp::Named(r.into()), tail)),
                )
            })
            .collect();
        (o, Axiom::EquivalentClasses(roots))
    }

    /// A property absent from a shared expression DAG is tested for once per expression.
    #[test]
    fn an_axioms_roots_share_the_mention_walk() {
        let n = 32;
        let (o, axiom) = shared_tail(n);
        let visits = Cell::new(0);
        assert!(
            !mentions(
                &o,
                &axiom,
                &|_| {
                    visits.set(visits.get() + 1);
                    false
                },
                &mut Poll::unstopped(),
            )
            .unwrap()
        );
        assert_eq!(visits.get(), 2 * n);
    }

    #[test]
    #[ignore = "timed growth cell"]
    fn shared_mention_tail() {
        for n in [2048, 4096, 8192] {
            let (o, axiom) = shared_tail(n);
            for _ in 0..5 {
                let start = Instant::now();
                let answer = black_box(
                    mentions(&o, &axiom, &|r| r == u64::MAX, &mut Poll::unstopped()).unwrap(),
                );
                let elapsed = start.elapsed().as_nanos();
                assert!(!answer);
                println!("growth shared_mention_tail {n} {elapsed} {answer}");
            }
        }
    }

    /// A library caller's interner may hold an expression before the operand it names: the
    /// masks follow the operands, not the ids.
    ///
    /// - Input: `¬#1` interned as #0, `∃topObjectProperty.#2` as #1, classes as #2 and #3.
    /// - Expected: `#3 ⊑ #0` mentions the top object property, through #1; `#3 ⊑ #2` doesn't.
    #[test]
    fn an_operand_interned_after_its_expression_is_settled_first() {
        let mut o = Ontology::default();
        o.builtin.top_object = Some(7);
        let not = o.classes.intern(ClassExpr::Not(ExprId(1)));
        let some = o
            .classes
            .intern(ClassExpr::Some(ObjProp::Named(7), ExprId(2)));
        let a = o.classes.intern(ClassExpr::Class(3));
        let c = o.classes.intern(ClassExpr::Class(4));
        assert_eq!([not, some, a, c], [0, 1, 2, 3]);
        let mentions = Mentions::of(&o, &mut Poll::unstopped()).expect("never stops");
        let through = Axiom::SubClassOf(ExprId(c), ExprId(not));
        assert!(mentions.in_axiom(&through, TOP_OBJECT));
        let plain = Axiom::SubClassOf(ExprId(c), ExprId(a));
        assert!(!mentions.in_axiom(&plain, TOP_OBJECT));
    }
}
