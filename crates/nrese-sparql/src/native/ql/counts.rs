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

/// How many kinds of branches are held against one another ([`beside`]): as many as three nodes give that may each be
/// unnamed.
const KINDS: usize = 7;

/// A kind of branches: the names that each has a value for, and the branches.
type Kind<'b> = (Vec<Variable>, Vec<&'b Branch>);

/// `branches` by the names that `own` says each has a value for, those with the most of all `of` first. Past a few
/// kinds by the names that the last have in common: then a row can come too seldom, and with them it says so.
pub(super) fn kinds<'b>(
    branches: impl Iterator<Item = &'b Branch>,
    of: usize,
    own: impl Fn(&Branch) -> Vec<Variable>,
) -> (Vec<Kind<'b>>, bool) {
    let mut kinds: BTreeMap<(usize, Vec<Variable>), Vec<&Branch>> = BTreeMap::new();
    let key = |own: Vec<Variable>| (of - own.len(), own);
    for b in branches {
        kinds.entry(key(own(b))).or_default().push(b);
    }
    let many = kinds.len() > KINDS;
    while kinds.len() > KINDS
        && let Some(((_, last), more)) = kinds.pop_last()
        && let Some(((_, mut own), branches)) = kinds.pop_last()
    {
        own.retain(|v| last.contains(v));
        let kind = kinds.entry(key(own)).or_default();
        kind.extend(branches.into_iter().chain(more));
    }
    let kinds = kinds
        .into_iter()
        .map(|((_, own), branches)| (own, branches));
    (kinds.collect(), many)
}

/// The rows that only the rewriting finds (design §3): of each kind of branches the names it has a value for,
/// and its answers; those with more names first. `there`: the pattern as written, whose rows are left out.
///
/// A row is told apart by the names of its own kind, and left out where one of an earlier kind has the same
/// values in all the names that both have, for the two may be one solution. So any two that stay are two
/// solutions in every model.
pub(super) fn beside(
    kinds: &[(Vec<Variable>, GraphPattern)],
    there: &GraphPattern,
) -> Vec<GraphPattern> {
    // Whether `j` has all the names of `i`, and more: whatever it finds has the row, counted or not.
    let more = |i: usize, j: usize| kinds[i].0.iter().all(|v| kinds[j].0.contains(v));
    // The rows of `i` alone. `within` the exclusion of another kind, a name that only that one has is put in there: what
    // these are held against hands out their own names.
    let alone = |i: usize, within: bool| {
        let (names, answers) = &kinds[i];
        let held = |p: &GraphPattern| match within {
            true => GraphPattern::Project {
                inner: Box::new(p.clone()),
                variables: names.clone(),
            },
            false => p.clone(),
        };
        let rows = without(answers_of(answers.clone(), names.clone()), held(there));
        let above = (0..i).filter(|&j| more(i, j));
        above.fold(rows, |rows, j| without(rows, held(&kinds[j].1)))
    };
    let rows = |i: usize| {
        let others = (0..i).filter(|&j| !more(i, j));
        others.fold(alone(i, false), |rows, j| without(rows, alone(j, true)))
    };
    (0..kinds.len()).map(rows).collect()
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
