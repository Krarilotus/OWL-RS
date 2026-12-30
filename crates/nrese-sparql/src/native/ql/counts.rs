//! How often a row comes that only the rewriting finds (docs/design/ql-rewriting.md, section 3): two rows are two
//! solutions where they differ in a name that both have a value for, and else one.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use nrese_owl::ql::{Atom, Branch, Cq, Part, QTerm};
use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::{Expression, GraphPattern};
use nrese_sparql_syntax::term::TermPattern;

/// What `v` stands for in `branch`: itself, or what it is made one with, if that has a value whichever alternative
/// the branch takes.
fn stands_for(branch: &Branch, v: u32) -> Option<QTerm> {
    let one = |t: QTerm| {
        let to = |(m, _): &&(u32, QTerm)| QTerm::Var(*m) == t;
        branch.merged.iter().find(to).map_or(t, |(_, to)| *to)
    };
    let v = one(QTerm::Var(v));
    let has = |a: &Atom| a.terms().into_iter().any(|t| one(t) == v);
    let held = |p: &Part| match p {
        Part::Atom(a) => has(a),
        Part::Any(any) => any.iter().all(has),
        Part::Top(_) => false,
    };
    (matches!(v, QTerm::Const(_)) || branch.parts.iter().any(held)).then_some(v)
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
/// unnamed, with the one that has them all.
const KINDS: usize = 8;

/// A kind of branches: the names that each has a value for, and the branches.
type Kind<'b> = (Vec<Variable>, Vec<&'b Branch>);

/// `branches` by the names of `terms` that each has a value for, and those that are `read`. Past a few kinds by the
/// names that the last have in common. Whether a row can come too seldom, for it or for two kinds that [`touch`].
///
/// First comes the kind whose names stand for the most different things: a name made one with another, or with a
/// constant, tells no rows apart. Then the one with the most names, then by where they stand in the query. So a kind
/// comes before each whose names it all has: that one leaves more nodes unnamed, and what it leaves unnamed only makes
/// more names one.
pub(super) fn kinds<'b>(
    branches: impl Iterator<Item = &'b Branch>,
    terms: &[TermPattern],
    cq: &Cq,
    read: impl Fn(u32, &Variable) -> bool,
) -> (Vec<Kind<'b>>, bool) {
    let mut kinds: BTreeMap<(usize, usize, Vec<_>), Vec<&Branch>> = BTreeMap::new();
    for b in branches {
        let (mut names, mut things) = (Vec::new(), HashSet::new());
        for (t, v) in terms.iter().zip(0u32..) {
            let thing = stands_for(b, v);
            if let TermPattern::Variable(t) = t
                && (thing.is_some() || read(v, t))
            {
                names.push((v, t));
                things.extend(thing.filter(|t| matches!(t, QTerm::Var(_))));
            }
        }
        let key = (terms.len() - things.len(), terms.len() - names.len(), names);
        kinds.entry(key).or_default().push(b);
    }
    let mut seldom = kinds.len() > KINDS;
    while kinds.len() > KINDS
        && let Some(((things, _, last), more)) = kinds.pop_last()
        && let Some(((_, _, mut names), branches)) = kinds.pop_last()
    {
        names.retain(|n| last.contains(n));
        let key = (things, terms.len() - names.len(), names);
        let kind = kinds.entry(key).or_default();
        kind.extend(branches.into_iter().chain(more));
    }
    let unnamed = |(_, _, names): &(_, _, Vec<(u32, &Variable)>)| {
        let named: HashSet<u32> = names.iter().map(|(v, _)| *v).collect();
        (0..cq.vars).filter(|v| !named.contains(v)).collect()
    };
    let bare: Vec<HashSet<u32>> = kinds.keys().map(unnamed).collect();
    // A kind whose names stand for no thing of their own has one row at most.
    seldom |= kinds.keys().enumerate().any(|(i, (things, ..))| {
        *things < terms.len() && bare[..i].iter().any(|first| touch(cq, first, &bare[i]))
    });
    let names = |names: Vec<(u32, &Variable)>| names.into_iter().map(|(_, v)| v.clone()).collect();
    let kinds = kinds.into_iter().map(|((_, _, own), b)| (names(own), b));
    (kinds.collect(), seldom)
}

/// Whether triples connect a node that only one kind leaves unnamed (`a`: all that it does) with one that only another
/// does (`b`), through nodes that both do. Elsewhere two rows that agree in the names both have are one row of a kind
/// with the names of both, or of the pattern as written, each node by the kind that has it: it comes first and leaves
/// out both.
fn touch(cq: &Cq, a: &HashSet<u32>, b: &HashSet<u32>) -> bool {
    let mut near: HashSet<u32> = a.difference(b).copied().collect();
    loop {
        let before = near.len();
        for atom in &cq.atoms {
            let ends = atom.vars();
            if ends.iter().any(|v| near.contains(v)) {
                if ends.iter().any(|v| b.contains(v) && !a.contains(v)) {
                    return true;
                }
                near.extend(ends.iter().filter(|v| a.contains(v) && b.contains(v)));
            }
        }
        if near.len() == before {
            return false;
        }
    }
}

/// The rows that only the rewriting finds (design §3): of each kind of branches the names it has a value for,
/// and its answers, as [`kinds`] orders them. `there`: the pattern as written, whose rows are left out.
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
