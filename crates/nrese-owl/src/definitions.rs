//! Lazy unfolding of definitions (`Options::lazy_definitions`; Horrocks and Tobies, KR
//! 2000): for `A ≡ D`, `A`'s only definition and not cyclic, the clauses keep `A ⊑ D`, and
//! every negative occurrence of `A` is read as `¬D` in its place, instead of `D ⊑ A`
//! holding of every element. That direction is the costly one where `¬D` is a
//! disjunction: `A ≡ ¬B ⊓ ¬C` makes `B ⊔ C ⊔ A` hold everywhere, where unfolded the
//! disjunction only arises where `¬A` is asked for.
//!
//! Only Boolean combinations of names whose reverse `D ⊑ A` isn't Horn are unfolded:
//! there that direction is a disjunction over every element, and `¬D` in each place of
//! `¬A` holds only where the place does. A Horn reverse (`B ⊓ C ⊑ A` is
//! `B(x) ∧ C(x) → A(x)`) is cheaper kept: unfolded, `¬A` would branch over `¬B ⊔ ¬C`.
//! Definitions by restrictions stay as they are: unfolding them too made k_branch (W3C
//! DL-661) eight times slower, while k_grz (DL-204) only needs the Boolean ones.
//!
//! Equisatisfiable; no model of the left-out direction, so a model read off the clauses
//! under-approximates such an `A`: callers that read models keep this off.
//!
//! A class isn't unfolded where the normalisation reads its occurrences into clause bodies
//! without negating them: the class of a key, and anything inside a cardinality's filler.

use std::collections::{HashMap, HashSet};

use nrese_exec::Stop;

use crate::mapping::Ontology;
use crate::model::{Axiom, ClassExpr, ExprId, Term};
use crate::poll::Poll;
use crate::walk::{self, Holds};

/// The unfolded definitions: `A ↦ D`, and by axiom index `(A, D)` as expressions.
#[derive(Debug, Default)]
pub(crate) struct Unfolded {
    pub(crate) by_class: HashMap<Term, ExprId>,
    pub(crate) by_axiom: HashMap<usize, (ExprId, ExprId)>,
}

/// The definitions to unfold, each expression walked once per question and counted on
/// `poll`, or the poll's stop.
pub(crate) fn unfolded(ontology: &Ontology, poll: &mut Poll<'_>) -> Result<Unfolded, Stop> {
    let class = |e: ExprId| match ontology.classes.get(e.0) {
        ClassExpr::Class(a) => Some(*a),
        _ => None,
    };
    let mut definitions: HashMap<Term, usize> = HashMap::new();
    let mut candidates: HashMap<Term, (usize, ExprId, ExprId)> = HashMap::new();
    let mut excluded: HashSet<Term> = HashSet::new();
    // What `in_fillers` has walked, over every axiom: an expression shared between
    // axioms or along a DAG's paths is walked once per side of a filler.
    let mut walked = Walked::default();
    // What the keys' `names` have walked: their classes are excluded alike.
    let mut keyed: HashSet<ExprId> = HashSet::new();
    for (index, axiom) in ontology.axioms.iter().enumerate() {
        match axiom {
            Axiom::EquivalentClasses(xs) => {
                for &x in xs {
                    if let Some(a) = class(x) {
                        *definitions.entry(a).or_default() += 1;
                    }
                }
                if let [x, y] = xs[..] {
                    match (class(x), class(y)) {
                        (Some(a), None) => {
                            candidates.insert(a, (index, x, y));
                        }
                        (None, Some(a)) => {
                            candidates.insert(a, (index, y, x));
                        }
                        _ => {}
                    }
                }
            }
            Axiom::DisjointUnion(a, _) => {
                if let ClassExpr::Class(a) = ontology.class(*a) {
                    excluded.insert(*a);
                }
            }
            Axiom::HasKey(x, _, _) => names(ontology, *x, poll, &mut keyed, &mut |a| {
                excluded.insert(a);
            })?,
            _ => {}
        }
        for e in expressions(axiom) {
            in_fillers(ontology, e, poll, &mut walked, &mut excluded)?;
        }
    }
    // Each test's memo shared by every candidate: a definition shared between them is
    // decided once.
    let (mut boolean, mut horn) = (Memo::default(), Memo::default());
    let mut kept = HashMap::new();
    for (a, entry) in candidates {
        let d = entry.2;
        if definitions.get(&a) == Some(&1)
            && !excluded.contains(&a)
            && propositional(ontology, d, poll, &mut boolean)?
            && !horn_reverse(ontology, d, poll, &mut horn)?
        {
            kept.insert(a, entry);
        }
    }
    let cyclic = cyclic(ontology, &kept, poll)?;
    let mut out = Unfolded::default();
    for (a, (index, x, d)) in kept {
        if !cyclic.contains(&a) {
            out.by_class.insert(a, d);
            out.by_axiom.insert(index, (x, d));
        }
    }
    Ok(out)
}

/// The candidates whose definition reaches a cycle through the candidates it names (their
/// definitions in turn): each expression is visited once, depth first, with a stack of its
/// own, and is done once its operands are, with whether one of them reaches a cycle.
fn cyclic(
    ontology: &Ontology,
    candidates: &HashMap<Term, (usize, ExprId, ExprId)>,
    poll: &mut Poll<'_>,
) -> Result<HashSet<Term>, Stop> {
    // What an expression leads to: its operands, and a candidate's name its definition.
    let next = |e: ExprId| -> Vec<ExprId> {
        match ontology.classes.get(e.0) {
            ClassExpr::Class(b) => candidates
                .get(b)
                .map(|&(_, _, d)| vec![d])
                .unwrap_or_default(),
            ClassExpr::Not(x)
            | ClassExpr::Some(_, x)
            | ClassExpr::All(_, x)
            | ClassExpr::Min(_, _, x)
            | ClassExpr::Max(_, _, x)
            | ClassExpr::Exact(_, _, x) => vec![*x],
            ClassExpr::And(xs) | ClassExpr::Or(xs) => xs.clone(),
            _ => Vec::new(),
        }
    };
    // Per expression: on the walk's path (`None`), or done with whether it reaches a cycle.
    let mut state: HashMap<ExprId, Option<bool>> = HashMap::new();
    let mut out = HashSet::new();
    for (&a, &(_, _, d)) in candidates {
        if !state.contains_key(&d) {
            poll.tick(ontology.classes.get(d.0).units())?;
            state.insert(d, None);
            let mut path = vec![(d, next(d), 0usize, false)];
            while let Some((_, operands, at, reaches)) = path.last_mut() {
                if let Some(&x) = operands.get(*at) {
                    *at += 1;
                    match state.get(&x) {
                        // Back on the path: a cycle.
                        Some(None) => *reaches = true,
                        Some(Some(r)) => *reaches |= *r,
                        None => {
                            poll.tick(ontology.classes.get(x.0).units())?;
                            state.insert(x, None);
                            path.push((x, next(x), 0, false));
                        }
                    }
                    continue;
                }
                let (e, _, _, reaches) = path.pop().expect("the top");
                state.insert(e, Some(reaches));
                if let Some(parent) = path.last_mut() {
                    parent.3 |= reaches;
                }
            }
        }
        if state.get(&d) == Some(&Some(true)) {
            out.insert(a);
        }
    }
    Ok(out)
}

/// What a test over definitions has decided, by expression.
type Memo = HashMap<(ExprId, ()), bool, foldhash::fast::RandomState>;

/// What `in_fillers` has walked, each expression with whether it is inside a filler,
/// hashed fast: it holds an entry per expression of every axiom.
type Walked = HashSet<(ExprId, bool), foldhash::fast::RandomState>;

/// Whether `step` holds of `d`, each expression decided once (over every call with the same
/// `memo`) and counted on `poll`.
fn holds_of<'a>(
    ontology: &'a Ontology,
    d: ExprId,
    poll: &mut Poll<'_>,
    memo: &mut Memo,
    mut step: impl FnMut(&'a ClassExpr) -> Holds<'a, ExprId, ()>,
) -> Result<bool, Stop> {
    let mut stopped = None;
    let holds = walk::holds_once(d, (), memo, |e, ()| {
        let x = ontology.classes.get(e.0);
        match poll.tick(x.units()) {
            Ok(()) => Some(step(x)),
            Err(stop) => {
                stopped = Some(stop);
                None
            }
        }
    });
    holds.ok_or_else(|| stopped.expect("only a stop ends the walk early"))
}

/// Whether `D ⊑ A` is a Horn clause: `D` holds only of what body atoms say.
fn horn_reverse(
    ontology: &Ontology,
    d: ExprId,
    poll: &mut Poll<'_>,
    memo: &mut Memo,
) -> Result<bool, Stop> {
    holds_of(ontology, d, poll, memo, |x| match x {
        ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::HasValue(..) => Holds::Is(true),
        ClassExpr::OneOf(xs) => Holds::Is(xs.len() == 1),
        ClassExpr::And(xs) => Holds::All(xs, ()),
        ClassExpr::Some(_, x) => Holds::All(std::slice::from_ref(x), ()),
        _ => Holds::Is(false),
    })
}

/// Whether `d` is a Boolean combination of names.
fn propositional(
    ontology: &Ontology,
    d: ExprId,
    poll: &mut Poll<'_>,
    memo: &mut Memo,
) -> Result<bool, Stop> {
    holds_of(ontology, d, poll, memo, |x| match x {
        ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing => Holds::Is(true),
        ClassExpr::Not(x) => Holds::All(std::slice::from_ref(x), ()),
        ClassExpr::And(xs) | ClassExpr::Or(xs) => Holds::All(xs, ()),
        _ => Holds::Is(false),
    })
}

/// The class expressions an axiom holds directly.
fn expressions(axiom: &Axiom) -> Vec<ExprId> {
    match axiom {
        Axiom::SubClassOf(a, b) => vec![*a, *b],
        // A disjoint union's class is no filler, and a named one is excluded above.
        Axiom::EquivalentClasses(xs) | Axiom::DisjointClasses(xs) | Axiom::DisjointUnion(_, xs) => {
            xs.clone()
        }
        Axiom::ObjectPropertyDomain(_, x)
        | Axiom::ObjectPropertyRange(_, x)
        | Axiom::DataPropertyDomain(_, x)
        | Axiom::HasKey(x, _, _)
        | Axiom::ClassAssertion(x, _) => vec![*x],
        _ => Vec::new(),
    }
}

/// Every named class in `e` not under an expression `seen` holds, from the left, each
/// expression once, with a stack of its own (the nesting depth is no call depth).
fn names(
    ontology: &Ontology,
    e: ExprId,
    poll: &mut Poll<'_>,
    seen: &mut HashSet<ExprId>,
    f: &mut dyn FnMut(Term),
) -> Result<(), Stop> {
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        if !seen.insert(e) {
            continue;
        }
        let x = ontology.classes.get(e.0);
        poll.tick(x.units())?;
        match x {
            ClassExpr::Class(a) => f(*a),
            ClassExpr::Not(x)
            | ClassExpr::Some(_, x)
            | ClassExpr::All(_, x)
            | ClassExpr::Min(_, _, x)
            | ClassExpr::Max(_, _, x)
            | ClassExpr::Exact(_, _, x) => stack.push(*x),
            ClassExpr::And(xs) | ClassExpr::Or(xs) => stack.extend(xs.iter().rev()),
            _ => {}
        }
    }
    Ok(())
}

/// Adds every named class inside a cardinality's filler in `e` to `out`, skipping what
/// `walked` holds, with a stack of its own (the nesting depth is no call depth).
fn in_fillers(
    ontology: &Ontology,
    e: ExprId,
    poll: &mut Poll<'_>,
    walked: &mut Walked,
    out: &mut HashSet<Term>,
) -> Result<(), Stop> {
    // Each expression with whether it is inside a cardinality's filler.
    let mut stack = vec![(e, false)];
    while let Some((e, inside)) = stack.pop() {
        let x = ontology.classes.get(e.0);
        // Only an expression with operands is remembered: a name, walked again, is one unit.
        let leaf = matches!(
            x,
            ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing
        );
        if !leaf && !walked.insert((e, inside)) {
            continue;
        }
        poll.tick(x.units())?;
        match x {
            ClassExpr::Class(a) if inside => {
                out.insert(*a);
            }
            ClassExpr::Min(_, _, x) | ClassExpr::Max(_, _, x) | ClassExpr::Exact(_, _, x) => {
                stack.push((*x, true))
            }
            ClassExpr::Not(x) | ClassExpr::Some(_, x) | ClassExpr::All(_, x) => {
                stack.push((*x, inside))
            }
            ClassExpr::And(xs) | ClassExpr::Or(xs) => {
                stack.extend(xs.iter().rev().map(|&x| (x, inside)))
            }
            _ => {}
        }
    }
    Ok(())
}
