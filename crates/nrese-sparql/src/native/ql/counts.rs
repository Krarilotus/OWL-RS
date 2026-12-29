//! How often a row comes that only the rewriting finds (docs/design/ql-rewriting.md, section 3): two rows are two
//! solutions where they differ in a name that both have a value for, and else one.

use std::borrow::Cow;
use std::collections::BTreeMap;

use nrese_owl::ql::{Atom, Branch, Cq, Part, QTerm};
use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::{Expression, GraphPattern};

/// Whether `branch` gives `v` a value, whichever alternative it takes: a triple holds it, or what it is made
/// one with.
pub(super) fn binds(branch: &Branch, v: u32) -> bool {
    let one = |t: QTerm| {
        let to = |(m, _): &&(u32, QTerm)| QTerm::Var(*m) == t;
        branch.merged.iter().find(to).map_or(t, |(_, to)| *to)
    };
    let v = one(QTerm::Var(v));
    let has = |a: &Atom| a.terms().into_iter().any(|t| one(t) == v);
    matches!(v, QTerm::Const(_))
        || branch.parts.iter().any(|p| match p {
            Part::Atom(a) => has(a),
            Part::Any(any) => any.iter().all(has),
            Part::Top(_) => false,
        })
}

/// The distinct `answers` over `variables`.
fn answers_of(answers: GraphPattern, variables: Vec<Variable>) -> GraphPattern {
    let inner = Box::new(answers);
    let inner = Box::new(GraphPattern::Project { inner, variables });
    GraphPattern::Distinct { inner }
}

/// The rows of `inner` that have no solution of `there`.
pub(super) fn without(inner: GraphPattern, there: GraphPattern) -> GraphPattern {
    GraphPattern::Filter {
        expr: Expression::Not(Box::new(Expression::Exists(Box::new(there)))),
        inner: Box::new(inner),
    }
}

/// How many kinds of branches are held against one another ([`beside`]).
const KINDS: usize = 4;

/// `branches` by the names that `own` says each has a value for, those with the most of all `of` first. Past a few
/// kinds by the names that the last have in common.
pub(super) fn kinds<'b>(
    branches: impl Iterator<Item = &'b Branch>,
    of: usize,
    own: impl Fn(&Branch) -> Vec<Variable>,
) -> impl Iterator<Item = (Vec<Variable>, Vec<&'b Branch>)> {
    let mut kinds: BTreeMap<(usize, Vec<Variable>), Vec<&Branch>> = BTreeMap::new();
    let key = |own: Vec<Variable>| (of - own.len(), own);
    for b in branches {
        kinds.entry(key(own(b))).or_default().push(b);
    }
    while kinds.len() > KINDS
        && let Some(((_, last), more)) = kinds.pop_last()
        && let Some(((_, mut own), branches)) = kinds.pop_last()
    {
        own.retain(|v| last.contains(v));
        let kind = kinds.entry(key(own)).or_default();
        kind.extend(branches.into_iter().chain(more));
    }
    kinds
        .into_iter()
        .map(|((_, own), branches)| (own, branches))
}

/// The rows that only the rewriting finds (design §3): of each kind of branches the names it has a value for,
/// and its answers; those with more names first. `less`: without what the pattern as written has.
///
/// A row is told apart by the names of its own kind, and left out where one of an earlier kind has the same
/// values in all the names that both have, for the two may be one solution. So any two that stay are two
/// solutions in every model.
pub(super) fn beside(
    mut kinds: Vec<(Vec<Variable>, GraphPattern)>,
    less: impl Fn(GraphPattern) -> GraphPattern,
) -> Vec<GraphPattern> {
    if kinds.len() == 1 {
        let once = kinds
            .pop()
            .map(|(names, answers)| less(answers_of(answers, names)));
        return once.into_iter().collect();
    }
    let (mut found, mut rows): (Vec<GraphPattern>, _) = (Vec::new(), Vec::new());
    for (i, (names, answers)) in kinds.iter().enumerate() {
        // All of these names, and more: whatever it finds has the row, counted or not.
        let more = |j: &usize| names.iter().all(|v| kinds[*j].0.contains(v));
        let mut own = less(answers_of(answers.clone(), names.clone()));
        for j in (0..i).filter(more) {
            own = without(own, kinds[j].1.clone());
        }
        let others = (0..i).filter(|j| !more(j));
        rows.push(others.fold(own.clone(), |own, j| without(own, found[j].clone())));
        found.push(own);
    }
    rows
}

/// `branch` without the alternative that makes it `cq` as written, if one does: the pattern itself has those
/// rows, and they aren't looked up again only to be left out.
pub(super) fn beyond<'b>(branch: &'b Branch, cq: &Cq) -> Cow<'b, Branch> {
    let written = |a: &Atom| (branch.parts.iter()).any(|p| matches!(p, Part::Atom(b) if a == b));
    let mut missing = cq.atoms.iter().filter(|a| !written(a));
    let (Some(atom), None) = (missing.next(), missing.next()) else {
        return Cow::Borrowed(branch);
    };
    let other = |p: &Part| !matches!(p, Part::Atom(a) if cq.atoms.contains(a));
    let mut others = branch.parts.iter().enumerate().filter(|(_, p)| other(p));
    if let (Some((at, Part::Any(any))), None) = (others.next(), others.next())
        && branch.merged.is_empty()
        && any.len() > 1
        && any.contains(atom)
    {
        let mut beyond = branch.clone();
        let any = any.iter().filter(|a| *a != atom);
        beyond.parts[at] = Part::Any(any.cloned().collect());
        return Cow::Owned(beyond);
    }
    Cow::Borrowed(branch)
}
