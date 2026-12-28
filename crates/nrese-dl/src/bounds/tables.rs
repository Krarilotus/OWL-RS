//! What the clauses of many definitions over one role say, said once. `n` classes
//! `Cᵢ ≡ ∃R.Dᵢ` with `R` transitive are `n` rules over the same edges and, where each part
//! is asked for by its own clause, `n` constants more a class: the joins grow with `n³`.
//!
//! - **One rule a role.** `R(x, y) ∧ C(y) → D(x)`, for each of the role's pairs `(C, D)`, is
//!   one rule over a table that holds the pairs as facts.
//! - **One constant a part.** The parts that two clauses ask for over `R` with one filler are
//!   one constant where nothing flows from who asks into the part ([`parts_alike`]): both
//!   constants would get the same facts. Elsewhere it would still give an upper bound, of
//!   more facts.

use std::collections::{BTreeMap, HashMap, HashSet};

use nrese_owl::{
    Axiom, BodyAtom, Characteristic, Clause, Concept, HeadAtom, NormalisedData, ObjProp, ReadView,
    Var,
};

use super::program::{Approximations, Atom, Origin, Provenance, Slot};
use super::upper::Compiler;
use crate::internal::u1;

/// How many pairs of one role are worth a table. The facts are the same on either side of it;
/// below it, a rule a pair joins less.
const ROWS: usize = 16;

/// `clause` as the pair `(C, D)` of `role(x, y) ∧ C(y) → D(x)`.
fn pair(clause: &Clause) -> Option<(ObjProp, Concept, Concept)> {
    let [HeadAtom::Concept(d, x)] = clause.head[..] else {
        return None;
    };
    let (c, y, role, from, to) = match clause.body[..] {
        [BodyAtom::Concept(c, y), BodyAtom::Role(r, from, to)]
        | [BodyAtom::Role(r, from, to), BodyAtom::Concept(c, y)] => (c, y, r, from, to),
        _ => return None,
    };
    match x != y {
        true if (from, to) == (x, y) => Some((ObjProp::Named(role), c, d)),
        true if (from, to) == (y, x) => Some((ObjProp::Inverse(role), c, d)),
        _ => None,
    }
}

impl<A> Compiler<'_, A> {
    /// The tables of the roles with [`ROWS`] pairs or more, and which of their parts are one
    /// constant ([`Compiler::one_part`]). The clauses the tables hold.
    pub(super) fn tables(&mut self, ontology: &ReadView) -> HashSet<usize> {
        let mut roles: BTreeMap<ObjProp, Vec<(usize, Concept, Concept)>> = BTreeMap::new();
        for (index, clause) in self.normalised.clauses.iter().enumerate() {
            if !clause.flags.by_inclusions
                && let Some((role, c, d)) = pair(clause)
                && role.named() != self.top_object
            {
                roles.entry(role).or_default().push((index, c, d));
            }
        }
        roles.retain(|_, pairs| pairs.len() >= ROWS);
        if !roles.is_empty() {
            let asked = roles.keys().flat_map(|r| [*r, r.inverse()]);
            self.one_part = parts_alike(self.normalised, ontology, asked);
        }
        let provenance = |origin, sources| Provenance {
            origin,
            sources,
            approximations: Approximations::default(),
        };
        let (x, y, c, d) = (Slot::Var(0), Slot::Var(1), Slot::Var(2), Slot::Var(3));
        let ty = Slot::Const(self.program.names.rdf_type);
        let mut held = HashSet::new();
        for (role, pairs) in roles {
            let name = u1(format_args!("table-{}", part_name(role)));
            let table = self.skolem(&name);
            for (index, c, d) in pairs {
                held.insert(index);
                let fact = [self.concept(c), table, self.concept(d)];
                let sources = self.normalised.clauses[index].sources.clone();
                let from = provenance(Origin::Clause(index), sources);
                self.program.facts.push((fact, from));
            }
            self.push(
                format!("u1-table-{}", part_name(role)),
                vec![
                    Self::edge(role, x, y),
                    Atom([y, ty, c]),
                    Atom([c, Slot::Const(table), d]),
                ],
                vec![Atom([x, ty, d])],
                provenance(Origin::Builtin, Vec::new()),
            );
        }
        held
    }
}

/// `role` in the names of U1's own terms.
pub(super) fn part_name(role: ObjProp) -> String {
    match role {
        ObjProp::Named(p) => format!("{p}"),
        ObjProp::Inverse(p) => format!("{p}-inverse"),
    }
}

/// Of `asked`, the roles over which nothing flows from who asks for a part into the part. A
/// clause lets something flow in where it reads more than the part and the edge to it and
/// says something of the part, or meets the part by a second edge; transitivity, where it
/// leads through the part back to one who asks; a chain, a number or a key over the role.
fn parts_alike<A>(
    n: &NormalisedData<A>,
    ontology: &ReadView,
    asked: impl Iterator<Item = ObjProp>,
) -> HashSet<ObjProp> {
    // Each role read towards the part: `R` where the part is its object, else `R⁻`.
    let mut flows: HashSet<ObjProp> = HashSet::new();
    let mut above: HashMap<ObjProp, Vec<ObjProp>> = HashMap::new();
    let ways = |r| [ObjProp::Named(r), ObjProp::Inverse(r)];
    let counted = |body: &[BodyAtom]| -> Vec<ObjProp> {
        let roles = body.iter().filter_map(|atom| match atom {
            BodyAtom::Role(r, ..) => Some(*r),
            _ => None,
        });
        roles.flat_map(ways).collect()
    };
    let says = |head: &HeadAtom, part: Var| match head {
        HeadAtom::Concept(_, v) => *v == part,
        HeadAtom::Role(_, a, b) | HeadAtom::Equal(a, b) => *a == part || *b == part,
        HeadAtom::AtLeast { var, .. } => *var == part,
        _ => true,
    };
    for clause in &n.clauses {
        for head in &clause.head {
            match head {
                HeadAtom::AtMost { role, .. } => flows.extend(ways(role.named())),
                HeadAtom::Equal(..) => flows.extend(counted(&clause.body)),
                _ => {}
            }
        }
        for (i, atom) in clause.body.iter().enumerate() {
            let BodyAtom::Role(r, from, to) = atom else {
                continue;
            };
            let others = || (clause.body.iter().enumerate()).filter(move |(j, _)| *j != i);
            for (role, part) in [(ObjProp::Named(*r), *to), (ObjProp::Inverse(*r), *from)] {
                for head in &clause.head {
                    if let HeadAtom::Role(sup, a, b) = head {
                        let mut leads = |to| above.entry(role).or_default().push(to);
                        if *b == part {
                            leads(ObjProp::Named(*sup));
                        }
                        if *a == part {
                            leads(ObjProp::Inverse(*sup));
                        }
                    }
                }
                let more = others().any(|(_, atom)| match atom {
                    BodyAtom::Concept(_, v) | BodyAtom::Nominal(_, v) => *v != part,
                    _ => true,
                });
                let twice = others().any(
                    |(_, atom)| matches!(atom, BodyAtom::Role(_, a, b) if *a == part || *b == part),
                );
                if from == to || twice || more && clause.head.iter().any(|h| says(h, part)) {
                    flows.insert(role);
                }
            }
        }
    }
    for axiom in &ontology.axioms {
        match axiom {
            Axiom::ObjectCharacteristic(Characteristic::Transitive, r) => {
                flows.insert(ObjProp::Inverse(r.named()));
            }
            // Every role of it, either way round: a chain can end in the part too, and what it
            // gives may lead on.
            Axiom::SubObjectPropertyOf(roles, _) if roles.len() > 1 => {
                flows.extend(roles.iter().flat_map(|r| ways(r.named())));
            }
            // As the bound compiles it, over every element.
            Axiom::HasKey(_, roles, _) => flows.extend(roles.iter().flat_map(|r| ways(r.named()))),
            _ => {}
        }
    }
    let alike = |role: &ObjProp| {
        let (mut seen, mut todo) = (HashSet::from([*role]), vec![*role]);
        while let Some(role) = todo.pop() {
            if flows.contains(&role) {
                return false;
            }
            let sups = above.get(&role).into_iter().flatten();
            todo.extend(sups.copied().filter(|sup| seen.insert(*sup)));
        }
        true
    };
    asked.filter(alike).collect()
}
