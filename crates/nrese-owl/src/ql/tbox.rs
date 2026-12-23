//! The QL part of an ontology, compiled for tree witnesses (docs/design/ql-rewriting.md §2).
//!
//! DL-Lite's view of the axioms: inclusions between basic concepts (`A`, `∃ρ`), generating
//! axioms `B ⊑ ∃ρ.X`, and role inclusions with inverses. Each concept inclusion is marked
//! *base* when the materialisation applies it to named individuals ([`Closure`]); the
//! rewriting adds only what the others give.

use std::collections::{HashMap, HashSet, VecDeque};

use super::hazards::Hazard;
use super::witness::Work;
use super::{Atom, Cq};
use crate::mapping::{BuiltinProperties, Ontology};
use crate::model::{Axiom, Characteristic, ClassExpr, EntityKind, ExprId, ObjProp, Term};

/// A role: a property, or an object property's inverse.
pub type Role = ObjProp;

/// A basic concept: a class, an unqualified existential `∃ρ`, everything, or a concept the
/// compilation introduced for a nested filler (no individual is ever stated to be one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Basic {
    Class(Term),
    Exists(Role),
    Thing,
    Fresh(u32),
}

/// What the materialisation the rewriting runs over applies to named individuals besides
/// the hierarchies, domains, ranges, inverses, symmetry and `∃P.⊤ ⊑ A` (which every
/// ruleset the rewriting runs with applies).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Closure {
    /// The OWL 2 RL list rules: intersections on the right (`cls-int2`) and unions on the
    /// left (`cls-uni`) of a subclass axiom. `owl2-rl` has them, `owl2-ql` doesn't.
    pub lists: bool,
}

impl Closure {
    /// Whether it applies equality between individuals (`eq-*`): `owl2-rl`'s rules do, as
    /// they have the list rules; `owl2-ql`'s have neither.
    pub fn equality(self) -> bool {
        self.lists
    }
}

/// A generating axiom `left ⊑ ∃role.filler` (`filler` `None`: `owl:Thing`, or a data
/// value), with the type of the anonymous element it makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Generator {
    pub left: u32,
    pub ty: usize,
}

/// The type of an anonymous element: the role that reached it, its filler, and what
/// follows for it.
#[derive(Debug, Clone)]
pub(crate) struct Type {
    pub role: Role,
    pub data: bool,
    /// The basic concepts it is an instance of.
    pub concepts: HashSet<u32>,
    /// The types of its successors.
    pub children: Vec<usize>,
}

/// The compiled QL TBox.
#[derive(Debug, Default)]
pub struct Tbox {
    basics: Vec<Basic>,
    ids: HashMap<Basic, u32>,
    /// Concept inclusions `B ⊑ B'` (generating axioms as `B ⊑ ∃ρ`), as edges both ways.
    up: Vec<Vec<u32>>,
    down: Vec<Vec<u32>>,
    /// The inclusions the materialisation applies.
    base_up: Vec<Vec<u32>>,
    base_down: Vec<Vec<u32>>,
    /// Per role, the roles it is included in (itself too).
    sup: HashMap<Role, HashSet<Role>>,
    /// The same by the role inclusions the materialisation applies.
    base_sup: HashMap<Role, HashSet<Role>>,
    reflexive: HashSet<Term>,
    data: HashSet<Term>,
    /// Each universal property, with whether its target domain is data.
    universal: HashMap<Term, bool>,
    pub(crate) generators: Vec<Generator>,
    pub(crate) types: Vec<Type>,
    /// Per role, the types whose incoming role is included in it: the elements an edge of
    /// that role from their parent reaches.
    pub(crate) reaching: HashMap<Role, Vec<usize>>,
    /// Whether some inclusion isn't one the materialisation applies.
    gaps: bool,
    thing: Option<Term>,
    /// The axioms outside QL that meet anonymous individuals, and the terms they reach.
    hazards: super::hazards::Hazards,
    /// The terms an atom of a query may be rewritten for: roles that reach anonymous
    /// individuals, their classes, and classes with alternatives.
    rewritable: HashSet<Term>,
    /// [`Self::class_alternatives`] per class, as queries ask for them.
    alternatives: std::sync::RwLock<HashMap<Term, Alternatives>>,
}

/// A class's alternatives ([`Tbox::class_alternatives`]), with the steps of work computing
/// them took.
type Alternatives = (Option<Vec<Basic>>, usize);

/// What makes an anonymous element's type: the role that reached it, its filler, and
/// whether it is a data value.
type TypeKey = (Role, Option<u32>, bool);

/// The axioms read, before the closures are taken.
#[derive(Default)]
struct Builder {
    tbox: Tbox,
    lists: bool,
    /// Role inclusions: (sub, super, applied by the materialisation).
    roles: Vec<(Role, Role, bool)>,
    /// Generating axioms: (left, role, filler, data).
    generating: Vec<(u32, Role, Option<u32>, bool)>,
    fresh: HashMap<ExprId, u32>,
    /// The conclusions, or parts of them, the TBox doesn't read, per axiom, each with its
    /// polarity (`false`: the expression's complement is concluded). They are:
    /// - a right side `superclass` reads as nothing;
    /// - the right side of a left side read only in part ([`Self::subclass`]);
    /// - a disjoint union's parts, as the class's covering;
    /// - every part of a disjointness, negated (`A ⊑ ¬≤0 S.D`).
    ///
    /// This is the ledger the hazards classify, so what the TBox leaves out is never
    /// re-derived there.
    unread: std::collections::BTreeSet<(ExprId, bool)>,
    /// The axioms (their indices in the ontology) the TBox reads only in part or not at all.
    /// One it reads whole the rewriting answers, so the closure's profile doesn't bound it
    /// (I24c). Ascending and without repeats: axioms are read in order ([`Self::mark_partial`]).
    partial: Vec<usize>,
    /// The axiom being read.
    current: usize,
}

/// What [`Builder::superclass`] has still to do: read `left ⊑ expr` (with whether the
/// materialisation applies it), or record that `left` generates successors over a role in a
/// filler.
enum Superclass {
    Read(u32, ExprId, bool),
    Generated(u32, Role, Option<u32>),
}

impl Tbox {
    /// Compiles the QL part of `ontology` for rewriting over data closed under `closure`.
    /// `thing` is the source's id of `owl:Thing`, if it has one.
    pub fn compile(ontology: &Ontology, closure: Closure, thing: Option<Term>) -> Self {
        let mut b = Builder {
            lists: closure.lists,
            ..Builder::default()
        };
        b.tbox.thing = thing;
        b.basic(Basic::Thing);
        for (i, axiom) in ontology.axioms.iter().enumerate() {
            b.current = i;
            b.axiom(ontology, axiom);
        }
        let unread = std::mem::take(&mut b.unread);
        let partial = std::mem::take(&mut b.partial);
        let mut tbox = b.finish(ontology.builtin);
        let read = super::hazards::Read {
            unread: &unread,
            partial: &partial,
            rl: closure.lists,
        };
        tbox.hazards =
            super::hazards::hazards(ontology, &tbox.types, &read, &|id| tbox.basics[id as usize]);
        // An axiom the reader leaves out or alters supports no claim: any term may miss its
        // conclusions (I24c-2). Which diagnostics are one is the reader's rule
        // (`Diagnostic::alters_axioms`), never a list here. An existing global hazard's
        // reason is the more specific; else the least by value (`hazards::least_of`).
        let mut left_out = None;
        for &diagnostic in ontology.diagnostics.iter().filter(|d| d.alters_axioms()) {
            let hazard = Hazard::LeftOut(diagnostic);
            tbox.hazards.constructs.insert(hazard);
            left_out = super::hazards::least_of(ontology, left_out, Some(hazard));
        }
        tbox.hazards.global = tbox.hazards.global.or(left_out);
        // Over RL's closure, an axiom that compares data values: its conclusions may be
        // missing for any term, named individuals included. The Tbox reads no assertions, so
        // it can't see a property's use: a key or a disjointness on a property not declared
        // an object property counts as one on data values. So does a cardinality the rules
        // don't read: spelled otherwise than the mapping writes it.
        if closure.lists {
            let undeclared = |p: &&ObjProp| {
                let declared = Axiom::Declaration(EntityKind::ObjectProperty, p.named());
                matches!(p, ObjProp::Named(_)) && ontology.axioms.binary_search(&declared).is_err()
            };
            // The least such property by value ([`Ontology::least`]).
            let by_use = ontology.least(ontology.axioms.iter().flat_map(|axiom| match axiom {
                Axiom::HasKey(_, ps, _) | Axiom::DisjointObjectProperties(ps) => {
                    ps.iter().filter(undeclared).map(|p| p.named()).collect()
                }
                _ => Vec::new(),
            }));
            let values = super::hazards::reads_data_values(ontology)
                .or(by_use)
                .map(Hazard::DataValues);
            let cardinality = (ontology.noncanonical_cardinality)
                .map(|t| super::hazards::unread_hazard(ontology, t));
            tbox.hazards.constructs.extend(values);
            tbox.hazards.constructs.extend(cardinality);
            tbox.hazards.global = tbox.hazards.global.or(values).or(cardinality);
        }
        // Over either closure: an empty intersection or union, where the rules name
        // `owl:Thing` and `owl:Nothing` themselves (cls-svf2, cls-nothing2).
        let empty = (ontology.empty_list).map(|t| super::hazards::unread_hazard(ontology, t));
        tbox.hazards.constructs.extend(empty);
        tbox.hazards.global = tbox.hazards.global.or(empty);
        tbox.rewritable = tbox.rewritable_terms();
        tbox
    }

    /// Constructs recorded before choosing per-query reasons.
    pub fn constructs(&self) -> impl Iterator<Item = Hazard> + '_ {
        self.hazards.constructs.iter().copied()
    }

    /// The source holds an equality of individuals (`owl:sameAs`) that isn't among the
    /// axioms compiled. The store's reader reads only whether one exists, in any graph, so no
    /// name of it reaches a reader who can't read it, and no sampled statement can be lost
    /// to the mapping. Where `closure` applies no equality
    /// (owl2-ql), any fact may follow: the hazard is global, [`Hazard::Equating`], unless one
    /// already is.
    pub fn with_equality(mut self, closure: Closure) -> Self {
        if !closure.equality() && self.hazards.global.is_none() {
            self.hazards.global = Some(Hazard::Equating);
        }
        self
    }

    /// Why answers to `cq` through anonymous individuals may be missing
    /// (docs/design/ql-rewriting.md §7): each atom's term reached by a hazard, with the
    /// hazard; a hazard that reaches every term once, under the first atom. Empty: none.
    /// Also where the rewriting has nothing to rewrite ([`Self::is_empty`]): individuals
    /// asserted to be in an existential have anonymous successors of their own.
    pub fn concerns(&self, cq: &Cq) -> Vec<(Term, Hazard)> {
        let mut out: Vec<(Term, Hazard)> = Vec::new();
        for atom in &cq.atoms {
            let term = match atom {
                Atom::Class(_, c) => *c,
                Atom::Role(_, p, _) => *p,
                Atom::Other(..) => continue,
            };
            if let Some(h) = self.concern(term)
                && !out.iter().any(|&(t, _)| t == term)
            {
                out.push((term, h));
            }
        }
        out
    }

    /// The hazard by which answers on `term` (a class or property) through anonymous
    /// individuals may be missing, if any.
    pub fn concern(&self, term: Term) -> Option<Hazard> {
        self.hazards
            .global
            .or_else(|| self.hazards.affected.get(&term).copied())
    }

    /// Whether a query may need a completeness warning even without tree witnesses.
    pub fn has_concerns(&self) -> bool {
        self.hazards.global.is_some()
            || !self.hazards.affected.is_empty()
            || self.has_universal_roles()
    }

    /// Whether any property in the schema relates its entire pair of domains.
    pub fn has_universal_roles(&self) -> bool {
        !self.universal.is_empty()
    }

    /// The kind of a universal property's target, if the property is universal.
    pub fn universal_role_is_data(&self, property: Term) -> Option<bool> {
        self.universal.get(&property).copied()
    }

    /// Whether the rewriting may change an atom on `term` (a class or property): for the
    /// patterns it doesn't enter, which then may miss answers.
    pub fn rewrites_term(&self, term: Term) -> bool {
        self.universal.contains_key(&term) || (!self.is_empty() && self.rewritable.contains(&term))
    }

    /// The hazard that reaches every term, if there is one.
    pub fn global_hazard(&self) -> Option<Hazard> {
        self.hazards.global
    }

    fn rewritable_terms(&self) -> HashSet<Term> {
        let mut out = HashSet::new();
        for ty in &self.types {
            for sigma in self
                .sup
                .get(&ty.role)
                .into_iter()
                .flatten()
                .chain([&ty.role])
            {
                out.insert(sigma.named());
            }
            out.extend(ty.concepts.iter().filter_map(|&id| match self.basic(id) {
                Basic::Class(c) => Some(c),
                _ => None,
            }));
        }
        // Classes above an inclusion the materialisation doesn't apply.
        let seeds: Vec<u32> = self
            .up
            .iter()
            .zip(&self.base_up)
            .flat_map(|(up, base)| up.iter().filter(move |v| !base.contains(v)).copied())
            .collect();
        out.extend(
            reach(&self.up, seeds)
                .into_iter()
                .filter_map(|id| match self.basic(id) {
                    Basic::Class(c) => Some(c),
                    _ => None,
                }),
        );
        out
    }

    /// Whether rewriting can't change any query: no generating axiom, and every concept
    /// inclusion is one the materialisation applies.
    pub fn is_empty(&self) -> bool {
        self.generators.is_empty() && !self.gaps
    }

    /// The number of generating axioms.
    pub fn generating_axioms(&self) -> usize {
        self.generators.len()
    }

    pub(crate) fn basic(&self, id: u32) -> Basic {
        self.basics[id as usize]
    }

    pub(crate) fn id(&self, basic: Basic) -> Option<u32> {
        self.ids.get(&basic).copied()
    }

    /// Whether `rho ⊑ s` (by the role inclusions).
    pub(crate) fn implies(&self, rho: Role, s: Role) -> bool {
        rho == s || self.sup.get(&rho).is_some_and(|sup| sup.contains(&s))
    }

    /// Whether the property is reflexive: some reflexive property is included in it or in
    /// its inverse.
    pub(crate) fn is_reflexive(&self, property: Term) -> bool {
        self.reflexive.iter().any(|&r| {
            [ObjProp::Named(r), ObjProp::Inverse(r)]
                .into_iter()
                .any(|rho| self.implies(rho, ObjProp::Named(property)))
        })
    }

    /// Whether `class` holds of the anonymous elements of type `ty`.
    pub(crate) fn type_has_class(&self, ty: usize, class: Term) -> bool {
        let ty = &self.types[ty];
        if ty.data {
            return false;
        }
        Some(class) == self.thing
            || self
                .id(Basic::Class(class))
                .is_some_and(|id| ty.concepts.contains(&id))
    }

    /// Every class and existential whose instances the materialisation makes instances of
    /// `class` (`class` itself included): what a class atom reads over the closure, before
    /// the rewriting adds what the other inclusions give.
    pub fn entailing(&self, class: Term) -> Vec<Basic> {
        let Some(id) = self.id(Basic::Class(class)) else {
            return vec![Basic::Class(class)];
        };
        let mut out: Vec<Basic> = reach(&self.base_down, [id])
            .into_iter()
            .map(|b| self.basic(b))
            .filter(|b| matches!(b, Basic::Class(_) | Basic::Exists(_)))
            .collect();
        out.sort();
        out
    }

    /// Every role the materialisation includes in `role` (`role` itself included),
    /// inverses as inverses.
    pub fn sub_roles(&self, role: Role) -> Vec<Role> {
        let mut out: Vec<Role> = self
            .base_sup
            .iter()
            .filter(|(_, sup)| sup.contains(&role))
            .map(|(&sub, _)| sub)
            .collect();
        if !out.contains(&role) {
            out.push(role);
        }
        out.sort();
        out
    }

    /// The alternatives an atom `class(t)` gets over the closure: the classes and
    /// existentials below it whose instances the materialisation doesn't already make
    /// instances of another alternative. `None` if there is nothing to add.
    ///
    /// The walks it takes are paid from `work`, the same steps whether the class's
    /// alternatives were memoised or not (so a query's outcome doesn't depend on the ones
    /// before it); `Err(())` once there are none left, and then nothing is memoised. A class
    /// it doesn't know has none, at no step, and isn't memoised: a TBox kept across writes
    /// keeps answers for its own classes only, whatever later data names.
    pub(crate) fn class_alternatives(
        &self,
        class: Term,
        work: &Work,
    ) -> Result<Option<Vec<Basic>>, ()> {
        if self.id(Basic::Class(class)).is_none() {
            return Ok(None);
        }
        let known = self.alternatives.read().unwrap_or_else(|p| p.into_inner());
        if let Some((alternatives, steps)) = known.get(&class) {
            return if work.take(*steps) {
                Ok(alternatives.clone())
            } else {
                Err(())
            };
        }
        drop(known);
        let before = work.left();
        let alternatives = self.compute_class_alternatives(class, work)?;
        self.alternatives
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .insert(class, (alternatives.clone(), before - work.left()));
        Ok(alternatives)
    }

    /// The classes [`Self::class_alternatives`] keeps an answer for.
    #[cfg(test)]
    pub(crate) fn memoised(&self) -> usize {
        self.alternatives
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    fn compute_class_alternatives(
        &self,
        class: Term,
        work: &Work,
    ) -> Result<Option<Vec<Basic>>, ()> {
        if !self.gaps && self.generators.is_empty() {
            return Ok(None);
        }
        let Some(id) = self.id(Basic::Class(class)) else {
            return Ok(None);
        };
        let below = reach_paid(&self.down, [id], work)?;
        // What the materialisation already puts in the class needs no alternative.
        let covered: HashSet<u32> = reach_paid(&self.base_down, [id], work)?
            .into_iter()
            .collect();
        if below.len() == covered.len() {
            return Ok(None);
        }
        let candidates = below
            .into_iter()
            .filter(|b| *b == id || !covered.contains(b))
            .collect();
        let alternatives = self.minimal(candidates, work)?;
        Ok((alternatives != [Basic::Class(class)]).then_some(alternatives))
    }

    /// Whether every instance of `class` generates one of the generating axioms `axioms`:
    /// the class is below one of their left sides. The walk is paid from `work`.
    pub(crate) fn generates(&self, class: Term, axioms: &[usize], work: &Work) -> Result<bool, ()> {
        let Some(id) = self.id(Basic::Class(class)) else {
            return Ok(false);
        };
        let above: HashSet<u32> = reach_paid(&self.up, [id], work)?.into_iter().collect();
        if !work.take(axioms.len()) {
            return Err(());
        }
        Ok(axioms
            .iter()
            .any(|&g| above.contains(&self.generators[g].left)))
    }

    /// The alternatives for a root that generates any of the generating axioms `axioms`:
    /// the basic concepts below their left sides, minimised as in
    /// [`Self::class_alternatives`]. The walks are paid from `work`.
    pub(crate) fn generator_alternatives(
        &self,
        axioms: &[usize],
        work: &Work,
    ) -> Result<Vec<Basic>, ()> {
        if !work.take(axioms.len()) {
            return Err(());
        }
        let lefts: Vec<u32> = axioms.iter().map(|&g| self.generators[g].left).collect();
        let below = reach_paid(&self.down, lefts, work)?;
        self.minimal(below, work)
    }

    /// The members of `set` a named individual can be stated to be (classes and
    /// existentials), leaving out those whose instances the materialisation makes
    /// instances of another member (one of each set of equivalent ones kept). Each
    /// member's walk is paid from `work`, and so is reading what they reach. With
    /// `owl:Thing` in `set`, every individual is a member: `[Basic::Thing]` alone, no walk.
    fn minimal(&self, set: Vec<u32>, work: &Work) -> Result<Vec<Basic>, ()> {
        if set.iter().any(|&id| self.basic(id) == Basic::Thing) {
            return Ok(vec![Basic::Thing]);
        }
        let set: Vec<u32> = set
            .into_iter()
            .filter(|&id| matches!(self.basic(id), Basic::Class(_) | Basic::Exists(_)))
            .collect();
        let members: HashSet<u32> = set.iter().copied().collect();
        let mut above: HashMap<u32, HashSet<u32>> = HashMap::new();
        for &id in &set {
            let reached = reach_paid(&self.base_up, [id], work)?;
            above.insert(id, reached.into_iter().collect());
        }
        let mut kept: Vec<Basic> = set
            .iter()
            .filter(|&&id| {
                !above[&id].iter().any(|&other| {
                    other != id
                        && members.contains(&other)
                        && (!above[&other].contains(&id) || other < id)
                })
            })
            .map(|&id| self.basic(id))
            .collect();
        kept.sort();
        Ok(kept)
    }
}

/// [`reach`], a step of `work` for each element it reaches and each edge it reads from
/// one; `Err(())` once there are none left.
fn reach_paid(
    edges: &[Vec<u32>],
    start: impl IntoIterator<Item = u32>,
    work: &Work,
) -> Result<Vec<u32>, ()> {
    let mut seen = HashSet::new();
    let mut queue: VecDeque<u32> = start.into_iter().filter(|&s| seen.insert(s)).collect();
    let mut out = Vec::new();
    while let Some(id) = queue.pop_front() {
        let next = &edges[id as usize];
        if !work.take(1 + next.len()) {
            return Err(());
        }
        out.push(id);
        for &next in next {
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    Ok(out)
}

/// Everything reachable from `start` along `edges`, `start` included.
fn reach(edges: &[Vec<u32>], start: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut seen = HashSet::new();
    let mut queue: VecDeque<u32> = start.into_iter().filter(|&s| seen.insert(s)).collect();
    let mut out = Vec::new();
    while let Some(id) = queue.pop_front() {
        out.push(id);
        for &next in &edges[id as usize] {
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    out
}

impl Builder {
    /// Records that the axiom being read is read only in part or not at all.
    fn mark_partial(&mut self) {
        if self.partial.last() != Some(&self.current) {
            self.partial.push(self.current);
        }
    }

    fn basic(&mut self, basic: Basic) -> u32 {
        if let Some(&id) = self.tbox.ids.get(&basic) {
            return id;
        }
        let id = self.tbox.basics.len() as u32;
        self.tbox.basics.push(basic);
        self.tbox.ids.insert(basic, id);
        self.tbox.up.push(Vec::new());
        self.tbox.down.push(Vec::new());
        self.tbox.base_up.push(Vec::new());
        self.tbox.base_down.push(Vec::new());
        id
    }

    fn include(&mut self, sub: u32, sup: u32, base: bool) {
        if sub == sup {
            return;
        }
        if !self.tbox.up[sub as usize].contains(&sup) {
            self.tbox.up[sub as usize].push(sup);
            self.tbox.down[sup as usize].push(sub);
        }
        if base && !self.tbox.base_up[sub as usize].contains(&sup) {
            self.tbox.base_up[sub as usize].push(sup);
            self.tbox.base_down[sup as usize].push(sub);
        }
    }

    fn axiom(&mut self, o: &Ontology, axiom: &Axiom) {
        match axiom {
            Axiom::SubClassOf(sub, sup) => self.subclass(o, *sub, *sup),
            Axiom::EquivalentClasses(classes) => {
                for &a in classes {
                    for &b in classes {
                        if a != b {
                            self.subclass(o, a, b);
                        }
                    }
                }
            }
            Axiom::DisjointUnion(class, parts) => {
                // Each part is in the class, read as a right side is: a named class included,
                // `⊤` nothing to read, `⊥` unread as any `A ⊑ ⊥` is (`superclass`).
                let class = match o.class(*class) {
                    ClassExpr::Class(c) => Some(self.basic(Basic::Class(*c))),
                    ClassExpr::Nothing => {
                        self.unread.insert((*class, true));
                        None
                    }
                    _ => None,
                };
                for &part in parts {
                    // A part the TBox reads only in part concludes the class only: nothing to
                    // record.
                    if let Some(class) = class {
                        for (left, _) in self.lefts(o, part, &mut true) {
                            self.include(left, class, false);
                        }
                    }
                    // The direction from the class to the union isn't read:
                    // the union's existentials are each part's.
                    self.unread.insert((part, true));
                }
                self.mark_partial();
                self.disjoint(parts);
            }
            Axiom::DisjointClasses(classes) => self.disjoint(classes),
            Axiom::SubObjectPropertyOf(chain, sup) if chain.len() == 1 => {
                self.role(chain[0], *sup, true);
            }
            Axiom::EquivalentObjectProperties(properties) => {
                for &a in properties {
                    for &b in properties {
                        if a != b {
                            self.role(a, b, true);
                        }
                    }
                }
            }
            Axiom::InverseObjectProperties(a, b) => {
                self.role(*a, b.inverse(), true);
                self.role(b.inverse(), *a, true);
            }
            Axiom::ObjectPropertyDomain(property, class) => {
                let left = self.basic(Basic::Exists(*property));
                self.superclass(o, left, *class, true);
            }
            Axiom::ObjectPropertyRange(property, class) => {
                let left = self.basic(Basic::Exists(property.inverse()));
                self.superclass(o, left, *class, true);
            }
            Axiom::ObjectCharacteristic(Characteristic::Symmetric, property) => {
                self.role(*property, property.inverse(), true);
            }
            // Read for anonymous individuals. Named ones' loops are QL's closure's
            // (`prp-refl-*`), not RL's: under RL its profile decides (DL44).
            Axiom::ObjectCharacteristic(Characteristic::Reflexive, property) => {
                self.tbox.reflexive.insert(property.named());
                if self.lists {
                    self.mark_partial();
                }
            }
            Axiom::SubDataPropertyOf(a, b) => {
                self.tbox.data.extend([*a, *b]);
                self.role(ObjProp::Named(*a), ObjProp::Named(*b), true);
            }
            Axiom::EquivalentDataProperties(properties) => {
                self.tbox.data.extend(properties.iter().copied());
                for &a in properties {
                    for &b in properties {
                        if a != b {
                            self.role(ObjProp::Named(a), ObjProp::Named(b), true);
                        }
                    }
                }
            }
            Axiom::DataPropertyDomain(property, class) => {
                self.tbox.data.insert(*property);
                let left = self.basic(Basic::Exists(ObjProp::Named(*property)));
                self.superclass(o, left, *class, true);
            }
            // Not read: what the closure's profile says of it decides (I24c).
            _ => {
                self.mark_partial();
            }
        }
    }

    /// A role inclusion; `base` if the materialisation applies it (`prp-spo1`,
    /// `prp-inv1/2`, `prp-symp`, `prp-eqp1/2`): every one, through an inverse expression
    /// too, since its facts are generalised triples (`x [owl:inverseOf p] y`).
    /// Disjoint class expressions: each part's members are in every other part's
    /// complement, which the TBox doesn't read. So with two parts or
    /// more, each part is recorded negated.
    fn disjoint(&mut self, parts: &[ExprId]) {
        if parts.len() >= 2 {
            self.unread.extend(parts.iter().map(|&p| (p, false)));
            self.mark_partial();
        }
    }

    fn role(&mut self, sub: Role, sup: Role, base: bool) {
        self.roles.push((sub, sup, base));
    }

    fn subclass(&mut self, o: &Ontology, sub: ExprId, sup: ExprId) {
        let mut whole = true;
        for (left, base) in self.lefts(o, sub, &mut whole) {
            self.superclass(o, left, sup, base);
        }
        // Individuals in the part of `sub` that isn't read are in `sup` unread
        // (`A ⊓ B ⊑ ∃S.D`).
        if !whole {
            self.unread.insert((sup, true));
            self.mark_partial();
        }
    }

    /// The basic concepts a subclass expression is read as, each with whether the
    /// materialisation applies an inclusion from it (`cax-sco`, `cls-svf2`, `cls-uni`).
    /// `whole` is cleared where some part of it isn't read: no basic concept, or a union's
    /// branch without one. A union's branches are read from the left with a stack of its
    /// own (the nesting depth is no call depth).
    fn lefts(&mut self, o: &Ontology, expr: ExprId, whole: &mut bool) -> Vec<(u32, bool)> {
        let mut out = Vec::new();
        // Each expression with whether it is read from a list (a union's branch), whose
        // inclusion the materialisation applies only with the lists read.
        let mut stack = vec![(expr, false)];
        while let Some((expr, branch)) = stack.pop() {
            let (left, base) = match o.class(expr) {
                ClassExpr::Class(a) => (self.basic(Basic::Class(*a)), true),
                ClassExpr::Thing => (self.basic(Basic::Thing), false),
                ClassExpr::Some(property, filler)
                    if matches!(o.class(*filler), ClassExpr::Thing) =>
                {
                    (self.basic(Basic::Exists(*property)), true)
                }
                // `≥ 1 R.⊤` is `∃R`, `≥ 0 R.C` is `⊤`. `≥ n R` for n ≥ 2 is no basic concept,
                // and `∃R` would say more than the axiom: nothing (the hazards mark it).
                ClassExpr::Min(1, property, filler)
                    if matches!(o.class(*filler), ClassExpr::Thing) =>
                {
                    (self.basic(Basic::Exists(*property)), false)
                }
                ClassExpr::Min(0, ..) => (self.basic(Basic::Thing), false),
                // Read over `rdfs:Literal` only: with another range, which OWL 2 QL allows on the
                // left too, having some value isn't enough.
                ClassExpr::DataSome(property, range)
                    if matches!(o.range(*range), crate::model::DataRange::Literal) =>
                {
                    self.tbox.data.insert(*property);
                    (self.basic(Basic::Exists(ObjProp::Named(*property))), false)
                }
                ClassExpr::Or(parts) => {
                    stack.extend(parts.iter().rev().map(|&part| (part, true)));
                    continue;
                }
                // `⊓ C` is `C`, as the profile reads it: an intersection that names it twice.
                ClassExpr::And(parts) if parts.len() == 1 => {
                    stack.push((parts[0], true));
                    continue;
                }
                _ => {
                    *whole = false;
                    continue;
                }
            };
            out.push((left, base && (!branch || self.lists)));
        }
        out
    }

    /// `left ⊑ expr` for a superclass expression. An intersection's parts are read from the
    /// left, and a filler read as a fresh concept is read as its own superclass expression
    /// before the existential that generates it is recorded, with a stack of its own (the
    /// nesting depth is no call depth).
    fn superclass(&mut self, o: &Ontology, left: u32, expr: ExprId, base: bool) {
        let mut stack = vec![Superclass::Read(left, expr, base)];
        while let Some(task) = stack.pop() {
            let (left, expr, base) = match task {
                Superclass::Read(left, expr, base) => (left, expr, base),
                Superclass::Generated(left, role, filler) => {
                    self.generating.push((left, role, filler, false));
                    continue;
                }
            };
            match o.class(expr) {
                ClassExpr::Class(a) => {
                    let sup = self.basic(Basic::Class(*a));
                    self.include(left, sup, base);
                }
                ClassExpr::And(parts) => {
                    let base = base && self.lists;
                    stack.extend(
                        (parts.iter().rev()).map(|&part| Superclass::Read(left, part, base)),
                    );
                }
                ClassExpr::Some(property, filler) => {
                    self.generates(o, left, *property, *filler, &mut stack)
                }
                ClassExpr::Min(n, property, filler) | ClassExpr::Exact(n, property, filler)
                    if *n >= 1 =>
                {
                    self.generates(o, left, *property, *filler, &mut stack);
                }
                ClassExpr::DataSome(property, _) => self.generates_data(left, *property),
                ClassExpr::DataMin(n, property, _) | ClassExpr::DataExact(n, property, _)
                    if *n >= 1 =>
                {
                    self.generates_data(left, *property);
                }
                _ => {
                    self.unread.insert((expr, true));
                    self.mark_partial();
                }
            }
        }
    }

    /// `left` generates `role` successors in `filler`: recorded once a fresh filler is read
    /// ([`Self::superclass`]'s `stack`).
    fn generates(
        &mut self,
        o: &Ontology,
        left: u32,
        role: Role,
        filler: ExprId,
        stack: &mut Vec<Superclass>,
    ) {
        let mut read = None;
        let filler = match o.class(filler) {
            ClassExpr::Thing => None,
            ClassExpr::Class(a) => Some(self.basic(Basic::Class(*a))),
            _ => Some(match self.fresh.get(&filler) {
                Some(&id) => id,
                None => {
                    let id = self.basic(Basic::Fresh(self.fresh.len() as u32));
                    self.fresh.insert(filler, id);
                    read = Some(Superclass::Read(id, filler, false));
                    id
                }
            }),
        };
        stack.push(Superclass::Generated(left, role, filler));
        stack.extend(read);
    }

    fn generates_data(&mut self, left: u32, property: Term) {
        self.tbox.data.insert(property);
        self.generating
            .push((left, ObjProp::Named(property), None, true));
    }

    fn finish(mut self, builtin: BuiltinProperties) -> Tbox {
        let data = self.tbox.data.clone();
        let object = |r: &Role| !data.contains(&r.named());
        // Role inclusions hold between the inverses too.
        let mut edges: HashMap<Role, Vec<(Role, bool)>> = HashMap::new();
        for &(sub, sup, base) in &self.roles {
            edges.entry(sub).or_default().push((sup, base));
            if object(&sub) && object(&sup) {
                edges
                    .entry(sub.inverse())
                    .or_default()
                    .push((sup.inverse(), base));
            }
        }
        let mut roles: HashSet<Role> = edges.keys().copied().collect();
        roles.extend(edges.values().flatten().map(|&(r, _)| r));
        roles.extend(self.generating.iter().map(|&(_, r, _, _)| r));
        roles.extend(self.tbox.basics.iter().filter_map(|b| match b {
            Basic::Exists(r) => Some(*r),
            _ => None,
        }));
        roles.extend(
            self.tbox
                .reflexive
                .iter()
                .flat_map(|&r| [ObjProp::Named(r), ObjProp::Inverse(r)]),
        );
        let closure = |start: Role, base_only: bool| -> HashSet<Role> {
            let mut seen = HashSet::from([start]);
            let mut queue = vec![start];
            while let Some(r) = queue.pop() {
                for &(next, base) in edges.get(&r).into_iter().flatten() {
                    if (base || !base_only) && seen.insert(next) {
                        queue.push(next);
                    }
                }
            }
            seen
        };
        let mut sorted: Vec<Role> = roles.into_iter().filter(object_or_named(&data)).collect();
        sorted.sort();
        for &rho in &sorted {
            let sup = closure(rho, false);
            let base_sup = closure(rho, true);
            let from = self.basic(Basic::Exists(rho));
            let mut targets: Vec<Role> = sup.iter().copied().filter(|&s| s != rho).collect();
            targets.sort();
            for sigma in targets {
                let to = self.basic(Basic::Exists(sigma));
                self.include(from, to, base_sup.contains(&sigma));
            }
            self.tbox.sup.insert(rho, sup);
            self.tbox.base_sup.insert(rho, base_sup);
        }
        // Every individual has an edge of each top role and each role above it.
        // A stored edge is still required for the base domain and range rules.
        let thing = self.basic(Basic::Thing);
        let mut universal = Vec::new();
        for (top, is_data) in [
            (builtin.top_object.map(ObjProp::Named), false),
            (builtin.top_object.map(ObjProp::Inverse), false),
            (builtin.top_data.map(ObjProp::Named), true),
        ] {
            let Some(top) = top else { continue };
            for &role in self.tbox.sup.get(&top).into_iter().flatten() {
                let property = role.named();
                universal.push(self.tbox.ids[&Basic::Exists(role)]);
                if object(&role) != is_data
                    && Some(property) != builtin.top_object
                    && Some(property) != builtin.top_data
                {
                    self.tbox.universal.insert(property, is_data);
                }
            }
        }
        universal.sort_unstable();
        universal.dedup();
        for target in universal {
            self.include(thing, target, false);
        }
        // Generating axioms: `B ⊑ ∃ρ`, never applied by the materialisation.
        let mut types: HashMap<TypeKey, usize> = HashMap::new();
        let generating = std::mem::take(&mut self.generating);
        for &(left, role, filler, data) in &generating {
            let exists = self.basic(Basic::Exists(role));
            self.include(left, exists, false);
            let next = types.len();
            let ty = *types.entry((role, filler, data)).or_insert(next);
            let generator = Generator { left, ty };
            if !self.tbox.generators.contains(&generator) {
                self.tbox.generators.push(generator);
            }
        }
        let mut keyed: Vec<(TypeKey, usize)> = types.into_iter().collect();
        keyed.sort_by_key(|&(_, ty)| ty);
        let reflexive: Vec<u32> = {
            let mut r: Vec<Term> = self.tbox.reflexive.iter().copied().collect();
            r.sort();
            r.into_iter()
                .flat_map(|p| [ObjProp::Named(p), ObjProp::Inverse(p)])
                .map(|rho| self.basic(Basic::Exists(rho)))
                .collect()
        };
        let tbox = &mut self.tbox;
        tbox.types = keyed
            .into_iter()
            .map(|((role, filler, data), _)| {
                let concepts = if data {
                    HashSet::new()
                } else {
                    let mut start = vec![thing];
                    start.extend(filler);
                    if let Some(&inverse) = tbox.ids.get(&Basic::Exists(role.inverse())) {
                        start.push(inverse);
                    }
                    start.extend(reflexive.iter().copied());
                    reach(&tbox.up, start).into_iter().collect()
                };
                Type {
                    role,
                    data,
                    concepts,
                    children: Vec::new(),
                }
            })
            .collect();
        for ty in 0..tbox.types.len() {
            let mut children: Vec<usize> = tbox
                .generators
                .iter()
                .filter(|g| tbox.types[ty].concepts.contains(&g.left))
                .map(|g| g.ty)
                .collect();
            children.sort_unstable();
            children.dedup();
            tbox.types[ty].children = children;
            let role = tbox.types[ty].role;
            let mut sup: Vec<Role> = tbox
                .sup
                .get(&role)
                .map_or_else(|| vec![role], |s| s.iter().copied().collect());
            sup.sort();
            for sigma in sup {
                tbox.reaching.entry(sigma).or_default().push(ty);
            }
        }
        // `⊤ ⊑ B` is a gap too: the closure states no individual to be a Thing, so it
        // applies none of them.
        tbox.gaps = tbox
            .up
            .iter()
            .zip(&tbox.base_up)
            .enumerate()
            .any(|(id, (up, base))| {
                !matches!(tbox.basics[id], Basic::Fresh(_))
                    && up.iter().any(|sup| {
                        !base.contains(sup) && !matches!(tbox.basics[*sup as usize], Basic::Thing)
                    })
            });
        self.tbox
    }
}

/// Roles that exist: data properties only as themselves.
fn object_or_named(data: &HashSet<Term>) -> impl Fn(&Role) -> bool + '_ {
    move |r| matches!(r, ObjProp::Named(_)) || !data.contains(&r.named())
}
