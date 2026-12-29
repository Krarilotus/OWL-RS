//! The OWL 2 profiles per axiom (W3C *OWL 2 Web Ontology Language Profiles*, second
//! edition): which of EL (§2), QL (§3) and RL (§4) an axiom's grammar admits, and so
//! which profiles an ontology is in. The store routes by it: an RL ontology is answered
//! by the RL rules (complete for it, theorem PR1), EL and Horn parts by the context core,
//! the rest by the hypertableau (docs/design/owl2-dl.md §4).
//!
//! The grammars are checked as written, by position: QL and RL distinguish the class
//! expressions allowed on the left of a subclass axiom (`subClassExpression`), on its
//! right (`superClassExpression`) and in an equivalence (RL's `equivClassExpression`),
//! and each profile has its datatypes. Not checked: the global restrictions beyond the
//! grammar (EL's on property chains and ranges, QL's and RL's on anonymous individuals in
//! assertions); an axiom outside every profile is still OWL 2 DL.

use std::collections::{HashMap, HashSet};

use nrese_exec::Stop;
use nrese_xsd::owl::Datatype;

use crate::model::{Axiom, Characteristic, ClassExpr, DataRange, ExprId, ObjProp, RangeId};
use crate::poll::Poll;
use crate::{ReadView, Term, vocab};

/// The profiles an axiom (or an ontology: each of its axioms) is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Profiles {
    pub el: bool,
    pub ql: bool,
    pub rl: bool,
}

impl Profiles {
    pub const ALL: Self = Self {
        el: true,
        ql: true,
        rl: true,
    };

    pub const NONE: Self = Self {
        el: false,
        ql: false,
        rl: false,
    };

    /// In both.
    pub fn and(self, other: Self) -> Self {
        Self {
            el: self.el && other.el,
            ql: self.ql && other.ql,
            rl: self.rl && other.rl,
        }
    }

    /// The names of the profiles it is in (`EL`, `QL`, `RL`).
    pub fn names(self) -> Vec<&'static str> {
        [(self.el, "EL"), (self.ql, "QL"), (self.rl, "RL")]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect()
    }
}

/// Whether `d` is one of EL's and QL's datatypes (EL §2.2.1, QL §3.2.1). RL's are the
/// datatype map's but `owl:real` and `owl:rational` (§4.2.1), with `rdf:langString`, which the
/// rules judge as the language-tagged part of `rdf:PlainLiteral`.
pub fn el_ql_datatype(d: Datatype) -> bool {
    use Datatype::*;
    matches!(
        d,
        PlainLiteral
            | XmlLiteral
            | Literal
            | Real
            | Rational
            | Decimal
            | Integer
            | NonNegativeInteger
            | String
            | NormalizedString
            | Token
            | Name
            | NcName
            | NmToken
            | HexBinary
            | Base64Binary
            | AnyUri
            | DateTime
            | DateTimeStamp
    )
}

/// Which profiles' datatypes include the datatype `iri`: by the map for its datatypes, none
/// for another name in the standard vocabularies, every one for a datatype the ontology
/// defines itself outside them (whose values nothing fixes).
fn profiles_of(iri: &str) -> Profiles {
    let Some(d) = Datatype::from_iri(iri) else {
        let reserved = [vocab::XSD, vocab::RDF, vocab::RDFS, vocab::OWL];
        let outside = !reserved.iter().any(|ns| iri.starts_with(ns));
        return Profiles {
            el: outside,
            ql: outside,
            rl: outside,
        };
    };
    Profiles {
        el: el_ql_datatype(d),
        ql: el_ql_datatype(d),
        rl: !matches!(d, Datatype::Real | Datatype::Rational),
    }
}

/// Whether OWL 2 RL admits the datatype `iri`: one of its datatypes, or one outside the
/// standard vocabularies (the ontology's own, whose values nothing fixes).
pub fn rl_datatype(iri: &str) -> bool {
    profiles_of(iri).rl
}

/// Which profiles' datatypes include `datatype`.
fn datatype(o: &ReadView, datatype: Term) -> Profiles {
    o.data
        .iris
        .get(&datatype)
        .map_or(Profiles::ALL, |iri| profiles_of(iri))
}

/// Which profiles admit a data range by itself, its operands aside.
fn range_own(o: &ReadView, r: &DataRange) -> Profiles {
    match r {
        DataRange::Literal | DataRange::And(_) => Profiles::ALL,
        DataRange::Datatype(t) => datatype(o, *t),
        // EL: one literal only.
        DataRange::OneOf(xs) => Profiles {
            el: xs.len() == 1,
            ..Profiles::NONE
        },
        DataRange::Or(_) | DataRange::Not(_) | DataRange::Restriction(..) => Profiles::NONE,
    }
}

/// A walk of an ontology's expressions for its profiles and signature, after mapping (the
/// datatype context fixed): each data range decided once ([`Walk::range`]), each class
/// expression once per grammar position ([`Walk::admits`]), each expression visited once
/// per collecting walk, and the task's stop polled by the units the walks do ([`Poll`]).
pub(crate) struct Walk<'o, 'p, 's> {
    o: &'o ReadView,
    poll: &'p mut Poll<'s>,
    /// Why the walk stopped, once it has: every walk then ends at its next step, with an
    /// answer nothing reads.
    stopped: Option<Stop>,
    ranges: HashMap<RangeId, Profiles, foldhash::fast::RandomState>,
    admitted: HashMap<(ExprId, Rule), bool, foldhash::fast::RandomState>,
    /// Whether QL's left data existential is asked for as the closure and the rewriting answer
    /// it, `∃D.Literal` alone, not as the grammar has it, over any of its ranges ([`covered`]).
    answered: bool,
    /// Whether an expression names a built-in property ([`Walk::names_builtin`]).
    builtin: HashMap<(ExprId, ()), bool, foldhash::fast::RandomState>,
}

impl<'o, 'p, 's> Walk<'o, 'p, 's> {
    pub(crate) fn new(o: &'o ReadView, poll: &'p mut Poll<'s>) -> Self {
        Self {
            o,
            poll,
            stopped: None,
            ranges: HashMap::default(),
            admitted: HashMap::default(),
            answered: false,
            builtin: HashMap::default(),
        }
    }

    /// Counts `units` of work: false once the task is stopped.
    fn work(&mut self, units: usize) -> bool {
        if self.stopped.is_none()
            && let Err(stop) = self.poll.tick(units)
        {
            self.stopped = Some(stop);
        }
        self.stopped.is_none()
    }

    /// Which profiles admit the data range `r`: those admitting every range in it. Each
    /// range is decided once, after its operands, with a stack of its own (the nesting
    /// depth is no call depth).
    fn range(&mut self, r: RangeId) -> Profiles {
        let mut stack = vec![(r, false)];
        while let Some((r, expanded)) = stack.pop() {
            if self.ranges.contains_key(&r) {
                continue;
            }
            let range = self.o.range(r);
            match range {
                DataRange::And(rs) if !expanded => {
                    if !self.work(1 + rs.len()) {
                        return Profiles::NONE;
                    }
                    stack.push((r, true));
                    stack.extend(rs.iter().rev().map(|&r| (r, false)));
                }
                DataRange::And(rs) => {
                    let flags = rs
                        .iter()
                        .fold(Profiles::ALL, |acc, r| acc.and(self.ranges[r]));
                    self.ranges.insert(r, flags);
                }
                _ => {
                    if !self.work(1) {
                        return Profiles::NONE;
                    }
                    self.ranges.insert(r, range_own(self.o, range));
                }
            }
        }
        self.ranges[&r]
    }
}

fn named(p: ObjProp) -> bool {
    matches!(p, ObjProp::Named(_))
}

/// `e` through intersections of one operand (an OWL 1 form the reader keeps), which
/// mean their operand, each expression on the way added to `seen`; `None` where one was
/// there already (what it unwraps to is decided, or being).
fn unwrap_unseen(o: &ReadView, mut e: ExprId, seen: &mut HashSet<ExprId>) -> Option<ExprId> {
    loop {
        if !seen.insert(e) {
            return None;
        }
        match o.class(e) {
            ClassExpr::And(es) if es.len() == 1 => e = es[0],
            _ => return Some(e),
        }
    }
}

/// The grammar rules below, decided over nested expressions by [`Walk::admits`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Rule {
    /// EL's class expressions (EL has one grammar for every position): a class,
    /// intersections of them, `∃R.C` over a named `R`, values, a single nominal, `∃D` over
    /// an EL range.
    El,
    /// QL's `subClassExpression` (§3.2.3): a class, `∃R.⊤`, `∃D` over a QL range.
    QlSub,
    QlSuper,
    /// A class of a QL class assertion: a class only.
    QlClass,
    RlSub,
    RlSuper,
    /// RL's `equivClassExpression`: a class other than `owl:Thing`, intersections, values.
    RlEquiv,
}

impl Walk<'_, '_, '_> {
    /// Whether `rule` admits `e`, with a stack of its own (the nesting depth is no call
    /// depth). Each rule says what an expression needs of itself and of its operands, by
    /// rule; each expression is decided once per rule ([`crate::walk::holds_once`]).
    fn admits(&mut self, e: ExprId, rule: Rule) -> bool {
        use crate::walk::Holds::{All, Is};
        let o = self.o;
        let one = std::slice::from_ref;
        let thing = |f: &ExprId| matches!(o.class(*f), ClassExpr::Thing);
        let mut admitted = std::mem::take(&mut self.admitted);
        let holds = crate::walk::holds_once(e, rule, &mut admitted, |e, rule| {
            let expr = o.class(e);
            if !self.work(expr.units()) {
                return None;
            }
            // `⊓ C` is `C`, one wrapper a step: a chain of them is decided once a level.
            if let ClassExpr::And(es) = expr
                && es.len() == 1
            {
                return Some(All(es, rule));
            }
            Some(match (rule, expr) {
                (Rule::El, expr) => match expr {
                    ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing => Is(true),
                    ClassExpr::And(es) => All(es, Rule::El),
                    ClassExpr::Some(p, f) if named(*p) => All(one(f), Rule::El),
                    ClassExpr::HasValue(p, _) | ClassExpr::HasSelf(p) => Is(named(*p)),
                    ClassExpr::OneOf(xs) => Is(xs.len() == 1),
                    ClassExpr::DataSome(_, r) => Is(self.range(*r).el),
                    ClassExpr::DataHasValue(..) => Is(true),
                    _ => Is(false),
                },
                (Rule::QlSub, expr) => match expr {
                    ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing => Is(true),
                    ClassExpr::Some(_, f) => Is(thing(f)),
                    ClassExpr::DataSome(_, r) if self.answered => {
                        Is(matches!(o.range(*r), DataRange::Literal))
                    }
                    ClassExpr::DataSome(_, r) => Is(self.range(*r).ql),
                    _ => Is(false),
                },
                (Rule::QlClass, expr) => Is(matches!(
                    expr,
                    ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing
                )),
                (Rule::QlSuper, expr) => match expr {
                    ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing => Is(true),
                    ClassExpr::And(es) => All(es, Rule::QlSuper),
                    ClassExpr::Not(e) => All(one(e), Rule::QlSub),
                    ClassExpr::Some(_, f) => Is(matches!(
                        o.class(*f),
                        ClassExpr::Class(_) | ClassExpr::Thing
                    )),
                    ClassExpr::DataSome(_, r) => Is(self.range(*r).ql),
                    _ => Is(false),
                },
                (Rule::RlSub, expr) => match expr {
                    ClassExpr::Class(_) | ClassExpr::Nothing => Is(true),
                    ClassExpr::And(es) | ClassExpr::Or(es) => All(es, Rule::RlSub),
                    ClassExpr::OneOf(_) => Is(true),
                    ClassExpr::Some(_, f) if thing(f) => Is(true),
                    ClassExpr::Some(_, f) => All(one(f), Rule::RlSub),
                    ClassExpr::DataSome(_, r) => Is(self.range(*r).rl),
                    ClassExpr::HasValue(..) | ClassExpr::DataHasValue(..) => Is(true),
                    _ => Is(false),
                },
                (Rule::RlSuper, expr) => match expr {
                    ClassExpr::Class(_) | ClassExpr::Nothing => Is(true),
                    ClassExpr::And(es) => All(es, Rule::RlSuper),
                    ClassExpr::Not(e) => All(one(e), Rule::RlSub),
                    ClassExpr::All(_, f) => All(one(f), Rule::RlSuper),
                    ClassExpr::HasValue(..) | ClassExpr::DataHasValue(..) => Is(true),
                    ClassExpr::Max(n, _, _) if *n > 1 => Is(false),
                    ClassExpr::Max(_, _, f) if thing(f) => Is(true),
                    ClassExpr::Max(_, _, f) => All(one(f), Rule::RlSub),
                    ClassExpr::DataAll(_, r) => Is(self.range(*r).rl),
                    ClassExpr::DataMax(n, _, r) => Is(*n <= 1 && self.range(*r).rl),
                    _ => Is(false),
                },
                (Rule::RlEquiv, expr) => match expr {
                    ClassExpr::Class(_) | ClassExpr::Nothing => Is(true),
                    ClassExpr::And(es) => All(es, Rule::RlEquiv),
                    ClassExpr::HasValue(..) | ClassExpr::DataHasValue(..) => Is(true),
                    _ => Is(false),
                },
            })
        });
        self.admitted = admitted;
        holds.unwrap_or(false)
    }
}

/// `f` of a walk of `o` that nothing stops: a walk for one question.
fn walked<R>(o: &ReadView, f: impl FnOnce(&mut Walk<'_, '_, '_>) -> R) -> R {
    f(&mut Walk::new(o, &mut Poll::unstopped()))
}

/// `f` in a walk that asks what is answered ([`Walk::answered`]).
fn answered<R>(o: &ReadView, f: impl FnOnce(&mut Walk<'_, '_, '_>) -> R) -> R {
    walked(o, |w| {
        w.answered = true;
        f(w)
    })
}

fn admits(o: &ReadView, e: ExprId, rule: Rule) -> bool {
    answered(o, |w| w.admits(e, rule))
}

fn ql_sub(o: &ReadView, e: ExprId) -> bool {
    admits(o, e, Rule::QlSub)
}

/// QL's `superClassExpression`: a class, an intersection of them, the complement of a
/// `subClassExpression`, `∃R.A`, `∃D.range`.
fn ql_super(o: &ReadView, e: ExprId) -> bool {
    admits(o, e, Rule::QlSuper)
}

/// RL's `subClassExpression` (§4.2.3): a class other than `owl:Thing`, intersections and
/// unions of them, enumerations, `∃R.sub` (or `∃R.⊤`), `∃D.range`, values.
fn rl_sub(o: &ReadView, e: ExprId) -> bool {
    admits(o, e, Rule::RlSub)
}

/// RL's `superClassExpression`: a class other than `owl:Thing`, intersections, the
/// complement of a `subClassExpression`, `∀R.super`, values, `≤ 0/1 R(.sub)`, `∀D.range`,
/// `≤ 0/1 D(.range)`.
pub(crate) fn rl_super(o: &ReadView, e: ExprId) -> bool {
    admits(o, e, Rule::RlSuper)
}

/// The individuals an assertion names.
fn individuals(axiom: &Axiom) -> Vec<Term> {
    match axiom {
        Axiom::ClassAssertion(_, a) => vec![*a],
        Axiom::ObjectPropertyAssertion(_, a, b)
        | Axiom::NegativeObjectPropertyAssertion(_, a, b) => {
            vec![*a, *b]
        }
        Axiom::DataPropertyAssertion(_, a, _) | Axiom::NegativeDataPropertyAssertion(_, a, _) => {
            vec![*a]
        }
        Axiom::SameIndividual(v) | Axiom::DifferentIndividuals(v) => v.clone(),
        _ => Vec::new(),
    }
}

/// The properties an axiom names by itself, given to `out` in order, and the class
/// expressions it holds, whose properties follow.
fn axiom_properties(axiom: &Axiom, out: &mut impl FnMut(Term)) -> Vec<ExprId> {
    let mut exprs: Vec<ExprId> = Vec::new();
    match axiom {
        Axiom::SubClassOf(a, b) => exprs.extend([*a, *b]),
        Axiom::EquivalentClasses(v) | Axiom::DisjointClasses(v) | Axiom::DisjointUnion(_, v) => {
            exprs.extend(v)
        }
        Axiom::SubObjectPropertyOf(chain, q) => {
            chain.iter().for_each(|p| out(p.named()));
            out(q.named());
        }
        Axiom::EquivalentObjectProperties(v) | Axiom::DisjointObjectProperties(v) => {
            v.iter().for_each(|p| out(p.named()))
        }
        Axiom::InverseObjectProperties(p, q) => {
            [p.named(), q.named()].into_iter().for_each(&mut *out)
        }
        Axiom::ObjectPropertyDomain(p, c) | Axiom::ObjectPropertyRange(p, c) => {
            out(p.named());
            exprs.push(*c);
        }
        Axiom::ObjectCharacteristic(_, p) => out(p.named()),
        Axiom::SubDataPropertyOf(a, b) => [*a, *b].into_iter().for_each(&mut *out),
        Axiom::EquivalentDataProperties(v) | Axiom::DisjointDataProperties(v) => {
            v.iter().copied().for_each(&mut *out)
        }
        Axiom::DataPropertyDomain(d, c) => {
            out(*d);
            exprs.push(*c);
        }
        Axiom::DataPropertyRange(d, _) | Axiom::FunctionalDataProperty(d) => out(*d),
        Axiom::HasKey(c, ps, ds) => {
            exprs.push(*c);
            ps.iter().for_each(|p| out(p.named()));
            ds.iter().copied().for_each(&mut *out);
        }
        Axiom::ClassAssertion(c, _) => exprs.push(*c),
        Axiom::ObjectPropertyAssertion(p, ..)
        | Axiom::NegativeObjectPropertyAssertion(p, ..)
        | Axiom::DataPropertyAssertion(p, ..)
        | Axiom::NegativeDataPropertyAssertion(p, ..) => out(*p),
        _ => {}
    }
    exprs
}

/// A set of expression ids, hashed fast (ids aren't chosen by an adversary).
type ExprSet = HashSet<ExprId, foldhash::fast::RandomState>;

impl Walk<'_, '_, '_> {
    /// The properties the expressions `roots` name, with those of their fillers, given to
    /// `out` in the order of a walk from the left, with a stack of its own (the nesting
    /// depth is no call depth). An expression in `seen` is passed over with all it holds:
    /// each is visited once, however many paths reach it, and each property is first given
    /// where a walk of every path would first give it.
    fn expr_properties(
        &mut self,
        roots: &[ExprId],
        seen: &mut ExprSet,
        out: &mut impl FnMut(Term),
    ) {
        let o = self.o;
        let mut stack: Vec<ExprId> = roots.iter().rev().copied().collect();
        while let Some(e) = stack.pop() {
            if !seen.insert(e) {
                continue;
            }
            let expr = o.class(e);
            if !self.work(expr.units()) {
                return;
            }
            match expr {
                ClassExpr::And(es) | ClassExpr::Or(es) => stack.extend(es.iter().rev()),
                ClassExpr::Not(e) => stack.push(*e),
                ClassExpr::Some(p, f)
                | ClassExpr::All(p, f)
                | ClassExpr::Min(_, p, f)
                | ClassExpr::Max(_, p, f)
                | ClassExpr::Exact(_, p, f) => {
                    out(p.named());
                    stack.push(*f);
                }
                ClassExpr::HasValue(p, _) | ClassExpr::HasSelf(p) => out(p.named()),
                ClassExpr::DataSome(d, _)
                | ClassExpr::DataAll(d, _)
                | ClassExpr::DataHasValue(d, _)
                | ClassExpr::DataMin(_, d, _)
                | ClassExpr::DataMax(_, d, _)
                | ClassExpr::DataExact(_, d, _) => out(*d),
                _ => {}
            }
        }
    }

    /// The properties an axiom names, in its expressions too: each once, where it is
    /// first named.
    fn properties(&mut self, axiom: &Axiom) -> Vec<Term> {
        let mut out = Vec::new();
        let mut named = TermSet::default();
        let mut give = |t: Term| {
            if named.insert(t) {
                out.push(t);
            }
        };
        let exprs = axiom_properties(axiom, &mut give);
        self.expr_properties(&exprs, &mut ExprSet::default(), &mut give);
        out
    }

    /// [`of`], in this walk.
    fn of(&mut self, axiom: &Axiom) -> Profiles {
        let o = self.o;
        let mut profiles = self.grammar(axiom);
        if individuals(axiom).iter().any(|a| o.anonymous.contains(a)) {
            profiles.el = false;
            profiles.ql = false;
        }
        if self.names_builtin(axiom) {
            profiles.rl = false;
        }
        profiles
    }

    /// Whether `axiom` names a built-in top or bottom property, in its expressions too:
    /// each expression decided once over the walk ([`crate::walk::holds_once`]), so an
    /// expression shared by many axioms is walked once, not once an axiom.
    fn names_builtin(&mut self, axiom: &Axiom) -> bool {
        use crate::walk::Holds::{Any, Is};
        let o = self.o;
        let is = |t: Term| o.builtin.terms().any(|property| property == t);
        let mut direct = false;
        let exprs = axiom_properties(axiom, &mut |t| direct |= is(t));
        if direct {
            return true;
        }
        let one = std::slice::from_ref;
        let mut memo = std::mem::take(&mut self.builtin);
        let mut found = false;
        for e in exprs {
            let names = crate::walk::holds_once(e, (), &mut memo, |e, ()| {
                let expr = o.class(e);
                if !self.work(expr.units()) {
                    return None;
                }
                Some(match expr {
                    ClassExpr::And(es) | ClassExpr::Or(es) => Any(es, ()),
                    ClassExpr::Not(f) => Any(one(f), ()),
                    ClassExpr::Some(p, f)
                    | ClassExpr::All(p, f)
                    | ClassExpr::Min(_, p, f)
                    | ClassExpr::Max(_, p, f)
                    | ClassExpr::Exact(_, p, f) => match is(p.named()) {
                        true => Is(true),
                        false => Any(one(f), ()),
                    },
                    ClassExpr::HasValue(p, _) | ClassExpr::HasSelf(p) => Is(is(p.named())),
                    ClassExpr::DataSome(d, _)
                    | ClassExpr::DataAll(d, _)
                    | ClassExpr::DataHasValue(d, _)
                    | ClassExpr::DataMin(_, d, _)
                    | ClassExpr::DataMax(_, d, _)
                    | ClassExpr::DataExact(_, d, _) => Is(is(*d)),
                    _ => Is(false),
                })
            });
            if names != Some(false) {
                found = names.unwrap_or(false);
                break;
            }
        }
        self.builtin = memo;
        found
    }
}

/// The properties an axiom names, in its expressions too: each once, where it is first
/// named.
pub(crate) fn properties(o: &ReadView, axiom: &Axiom) -> Vec<Term> {
    walked(o, |w| w.properties(axiom))
}

/// The profiles that admit `axiom` (of `o`'s interners). EL and QL admit no anonymous
/// individual (`Individual := NamedIndividual`); RL admits none of the built-in top and
/// bottom properties (§4.2.1).
pub fn of(o: &ReadView, axiom: &Axiom) -> Profiles {
    walked(o, |w| w.of(axiom))
}

/// The profiles whose grammar admits `axiom`, as far as it is answered ([`Walk::answered`]).
fn grammar(o: &ReadView, axiom: &Axiom) -> Profiles {
    answered(o, |w| w.grammar(axiom))
}

impl Walk<'_, '_, '_> {
    /// Whether `rule` admits every expression of `v`.
    fn all(&mut self, v: &[ExprId], rule: Rule) -> bool {
        v.iter().all(|&e| self.admits(e, rule))
    }

    /// [`grammar`], in this walk: each expression and data range decided once.
    fn grammar(&mut self, axiom: &Axiom) -> Profiles {
        let o = self.o;
        match axiom {
            Axiom::Declaration(..) => Profiles::ALL,
            Axiom::SubClassOf(a, b) => Profiles {
                el: self.admits(*a, Rule::El) && self.admits(*b, Rule::El),
                ql: self.admits(*a, Rule::QlSub) && self.admits(*b, Rule::QlSuper),
                rl: self.admits(*a, Rule::RlSub) && self.admits(*b, Rule::RlSuper),
            },
            Axiom::EquivalentClasses(v) => Profiles {
                el: self.all(v, Rule::El),
                ql: self.all(v, Rule::QlSub),
                rl: self.all(v, Rule::RlEquiv),
            },
            Axiom::DisjointClasses(v) => Profiles {
                el: self.all(v, Rule::El),
                ql: self.all(v, Rule::QlSub),
                rl: self.all(v, Rule::RlSub),
            },
            Axiom::DisjointUnion(..) => Profiles::NONE,
            Axiom::SubObjectPropertyOf(chain, q) => Profiles {
                el: chain.iter().all(|&p| named(p)) && named(*q),
                ql: chain.len() == 1,
                rl: true,
            },
            Axiom::EquivalentObjectProperties(v) => Profiles {
                el: v.iter().all(|&p| named(p)),
                ql: true,
                rl: true,
            },
            Axiom::DisjointObjectProperties(_) | Axiom::InverseObjectProperties(..) => Profiles {
                el: false,
                ql: true,
                rl: true,
            },
            Axiom::ObjectPropertyDomain(p, c) | Axiom::ObjectPropertyRange(p, c) => Profiles {
                el: named(*p) && self.admits(*c, Rule::El),
                ql: self.admits(*c, Rule::QlSuper),
                rl: self.admits(*c, Rule::RlSuper),
            },
            Axiom::ObjectCharacteristic(c, p) => match c {
                Characteristic::Reflexive => Profiles {
                    el: named(*p),
                    ql: true,
                    rl: false,
                },
                Characteristic::Transitive => Profiles {
                    el: named(*p),
                    ql: false,
                    rl: true,
                },
                Characteristic::Symmetric | Characteristic::Asymmetric => Profiles {
                    el: false,
                    ql: true,
                    rl: true,
                },
                Characteristic::Irreflexive => Profiles {
                    el: false,
                    ql: false,
                    rl: true,
                },
                Characteristic::Functional | Characteristic::InverseFunctional => Profiles {
                    el: false,
                    ql: false,
                    rl: true,
                },
            },
            Axiom::SubDataPropertyOf(..) | Axiom::EquivalentDataProperties(_) => Profiles::ALL,
            Axiom::DisjointDataProperties(_) => Profiles {
                el: false,
                ql: true,
                rl: true,
            },
            Axiom::DataPropertyDomain(_, c) => Profiles {
                el: self.admits(*c, Rule::El),
                ql: self.admits(*c, Rule::QlSuper),
                rl: self.admits(*c, Rule::RlSuper),
            },
            Axiom::DataPropertyRange(_, r) => self.range(*r),
            Axiom::FunctionalDataProperty(_) => Profiles {
                el: true,
                ql: false,
                rl: true,
            },
            Axiom::DatatypeDefinition(_, r) => Profiles {
                rl: false,
                ..self.range(*r)
            },
            Axiom::HasKey(c, ps, _) => Profiles {
                el: self.admits(*c, Rule::El) && ps.iter().all(|&p| named(p)),
                ql: false,
                rl: self.admits(*c, Rule::RlSub),
            },
            Axiom::ClassAssertion(c, _) => Profiles {
                el: self.admits(*c, Rule::El),
                ql: self.admits(*c, Rule::QlClass),
                rl: self.admits(*c, Rule::RlSuper),
            },
            Axiom::ObjectPropertyAssertion(..) | Axiom::DifferentIndividuals(_) => Profiles::ALL,
            // RL's rules judge only RL's datatypes. A literal the source didn't give is outside RL;
            // one whose datatype the source doesn't know (`Terms::datatype`'s `None`) is admitted:
            // a source that keeps no datatypes, as the W3C runner's, would otherwise put every
            // data assertion outside RL. The store's and the query compiler's sources give one.
            Axiom::DataPropertyAssertion(_, _, v) => Profiles {
                rl: rl_data_assertion(o, *v),
                ..Profiles::ALL
            },
            Axiom::NegativeObjectPropertyAssertion(..)
            | Axiom::NegativeDataPropertyAssertion(..)
            | Axiom::SameIndividual(_) => Profiles {
                el: true,
                ql: false,
                rl: true,
            },
        }
    }
}

/// A superclass expression of QL (`rl` false) or RL, also allowing the existentials the
/// QL rewriting covers where it runs over that profile's closure: `∃R.C` and `≥ n R.C`
/// with n ≥ 1, for any filler, and their data forms. Its generators and the TBox's ledger
/// of unread conclusions seed them (I24b).
///
/// Decided with a stack of its own (the nesting depth is no call depth), each expression
/// once: every expression reached must be covered.
fn super_covered(o: &ReadView, e: ExprId, rl: bool) -> bool {
    let mut seen: HashSet<ExprId> = HashSet::new();
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        // `⊓ C` is `C`: each wrapper of a chain once.
        let Some(e) = unwrap_unseen(o, e, &mut seen) else {
            continue;
        };
        let plain = match rl {
            true => rl_super(o, e),
            false => ql_super(o, e),
        };
        let covered = plain
            || match o.class(e) {
                ClassExpr::And(es) => {
                    stack.extend(es.iter().rev());
                    true
                }
                ClassExpr::Some(..) | ClassExpr::DataSome(..) => true,
                ClassExpr::Min(n, ..) | ClassExpr::DataMin(n, ..) => *n >= 1,
                // `∀R.F` concludes `F` of the successors: what the closure's `cls-avf` gives,
                // where RL has it.
                ClassExpr::All(_, f) => {
                    stack.push(*f);
                    rl
                }
                // Nothing else: a form the grammar doesn't admit as written is answered by
                // neither the TBox nor the rules, which see it as written (`¬¬D`, `¬≥ 2 R`).
                // What it may conclude decides whether it matters
                // ([`concluded_terms`], [`concludes_equality`]).
                _ => false,
            };
        if !covered {
            return false;
        }
    }
    true
}

/// Whether what a rewriting over the closure of QL (`rl` false) or RL can miss of
/// `axiom`'s conclusions is covered: the axiom is in that profile, apart from
/// existentials on the right, which the rewriting covers (I24c, decided on 8 Nov).
/// Uncovered, an answer that reads the axiom's conclusions can't be
/// claimed `complete` under that regime: the profile's rules are complete only for the
/// ontologies of the profile (W3C OWL 2 Profiles, theorem PR1).
///
/// A disjoint union is never covered: its covering direction is a union on the right. The
/// anonymous individuals of assertions aren't checked: only the schema is read.
pub fn covered(o: &ReadView, axiom: &Axiom, rl: bool) -> bool {
    let sub = |e: ExprId| match rl {
        true => rl_sub(o, e),
        false => ql_sub(o, e),
    };
    let sup = |e: ExprId| super_covered(o, e, rl);
    let in_profile = |p: Profiles| match rl {
        true => p.rl,
        false => p.ql,
    };
    match axiom {
        Axiom::SubClassOf(a, b) => sub(*a) && sup(*b),
        // Each direction on its own: `Chair ≡ Person ⊓ ∃headOf.Department` is covered
        // one way under QL and not the other.
        Axiom::EquivalentClasses(v) => {
            // With two distinct operands, each must be covered on both sides.
            v.first().is_none_or(|first| v.iter().all(|e| e == first))
                || v.iter().all(|&e| sub(e) && sup(e))
        }
        Axiom::ObjectPropertyDomain(_, c)
        | Axiom::ObjectPropertyRange(_, c)
        | Axiom::DataPropertyDomain(_, c) => sup(*c),
        Axiom::ClassAssertion(c, _) => sup(*c),
        _ => in_profile(grammar(o, axiom)),
    }
}

/// The terms an axiom concludes, where it isn't [`covered`]: those it can add positive
/// facts on (`positive_terms`). They come from both sides of a subclass axiom and of each
/// uncovered direction of an equivalence (the left side negated: `L ⊑ R` is `¬R ⊑ ¬L`, so
/// `≥ 1 R.(≤ 0 R.C) ⊑ ⊥` concludes `R` and `C`, D16-492), the class of a domain or range,
/// every part of a disjointness (negated), a disjoint union's class and parts, and a
/// characteristic's (not irreflexivity's or asymmetry's) or chain's property.
pub(crate) fn concluded_terms(o: &ReadView, axiom: &Axiom, rl: bool) -> Vec<Term> {
    let mut out = Vec::new();
    let sub = |e: ExprId| match rl {
        true => rl_sub(o, e),
        false => ql_sub(o, e),
    };
    match axiom {
        Axiom::SubClassOf(a, b) => {
            positive_terms(o, *a, false, &mut out);
            positive_terms(o, *b, true, &mut out);
        }
        Axiom::EquivalentClasses(v) => {
            let mut seen = ExprSet::default();
            let sides: Vec<_> = v
                .iter()
                .copied()
                .filter(|&e| seen.insert(e))
                .map(|e| (e, sub(e), super_covered(o, e, rl)))
                .collect();
            if sides.len() > 1 {
                let bad_left = sides.iter().filter(|(_, left, _)| !left).count();
                let bad_right = sides.iter().filter(|(_, _, right)| !right).count();
                for (e, left, right) in sides {
                    // A direction is uncovered if either side fails. Exclude the
                    // operand itself when counting potential opposite sides.
                    if !left || bad_right > usize::from(!right) {
                        positive_terms(o, e, false, &mut out);
                    }
                    if !right || bad_left > usize::from(!left) {
                        positive_terms(o, e, true, &mut out);
                    }
                }
            }
        }
        Axiom::ObjectPropertyDomain(_, c)
        | Axiom::ObjectPropertyRange(_, c)
        | Axiom::DataPropertyDomain(_, c)
        | Axiom::ClassAssertion(c, _) => positive_terms(o, *c, true, &mut out),
        // They rule pairs out and add no fact. Irreflexivity is outside the QL grammar
        // (`w3c2012owl2profiles.txt:599`), though the QL feature list includes it.
        Axiom::ObjectCharacteristic(
            Characteristic::Irreflexive | Characteristic::Asymmetric,
            _,
        ) => {}
        Axiom::ObjectCharacteristic(_, p) => out.push(p.named()),
        Axiom::SubObjectPropertyOf(_, q) => out.push(q.named()),
        Axiom::DisjointClasses(v) => {
            for &e in v {
                positive_terms(o, e, false, &mut out);
            }
        }
        Axiom::DisjointUnion(c, v) => {
            // A named class's term; `⊤` and `⊥` none.
            positive_terms(o, *c, true, &mut out);
            for &e in v {
                positive_terms(o, e, true, &mut out);
                positive_terms(o, e, false, &mut out);
            }
        }
        _ => out.extend(properties(o, axiom)),
    }
    nrese_exec::sort::sort_dedup_ids(&mut out);
    out
}

#[cfg(test)]
pub(crate) fn pair_list_conclusions(o: &ReadView, axiom: &Axiom, rl: bool) -> Option<Vec<Term>> {
    let Axiom::EquivalentClasses(operands) = axiom else {
        return (!covered(o, axiom, rl)).then(|| concluded_terms(o, axiom, rl));
    };
    let sub = |e| if rl { rl_sub(o, e) } else { ql_sub(o, e) };
    let mut out = Vec::new();
    let mut uncovered = false;
    for &a in operands {
        for &b in operands.iter().filter(|&&b| b != a) {
            if !(sub(a) && super_covered(o, b, rl)) {
                uncovered = true;
                positive_terms(o, a, false, &mut out);
                positive_terms(o, b, true, &mut out);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    uncovered.then_some(out)
}

/// The named classes and properties on which concluding `e` (`positive`), or its
/// complement, can add a positive fact. It is read in negation normal form, so a
/// complement flips the polarity, as the hazards' reading of existentials does:
/// - `∀R.F` adds facts on `F` only, never an `R` edge; `¬∀R.F` adds an
///   `R` edge.
/// - `¬∃R.F` adds no `R` edge, only the negation of `F`.
/// - `≤ n` adds none; `¬≤ n` is `≥ n+1`, which adds `R` and its filler.
/// - A class adds a membership positively only.
///
/// Equality is [`concludes_equality`]'s.
///
/// Walked with a stack of its own (the nesting depth is no call depth), each expression
/// once per polarity, before its operands and the operands from the left.
pub(crate) fn positive_terms(o: &ReadView, e: ExprId, positive: bool, out: &mut Vec<Term>) {
    let mut seen: HashSet<(ExprId, bool)> = HashSet::new();
    let mut stack = vec![(e, positive)];
    while let Some((e, positive)) = stack.pop() {
        if !seen.insert((e, positive)) {
            continue;
        }
        match (o.class(e), positive) {
            (ClassExpr::Class(c), true) => out.push(*c),
            (ClassExpr::And(es) | ClassExpr::Or(es), p) => {
                stack.extend(es.iter().rev().map(|&e| (e, p)));
            }
            (ClassExpr::Not(e), p) => stack.push((*e, !p)),
            (ClassExpr::Some(r, f), true) | (ClassExpr::All(r, f), false) => {
                out.push(r.named());
                stack.push((*f, positive));
            }
            (ClassExpr::Some(_, f), false) | (ClassExpr::All(_, f), true) => {
                stack.push((*f, positive))
            }
            (ClassExpr::Min(n, r, f) | ClassExpr::Exact(n, r, f), true) if *n >= 1 => {
                out.push(r.named());
                stack.push((*f, true));
            }
            // `≤ 0 R.F` (also `= 0`, `¬≥ 1`) puts every successor outside `F`: facts of `¬F`,
            // no `R` edge. A larger bound equates ([`concludes_equality`]).
            (ClassExpr::Max(0, _, f) | ClassExpr::Exact(0, _, f), true)
            | (ClassExpr::Min(1, _, f), false) => stack.push((*f, false)),
            (ClassExpr::Max(_, r, f) | ClassExpr::Exact(_, r, f), false) => {
                out.push(r.named());
                // `¬= 1` may be `≤ 0`: the filler's complement too, after the filler.
                if matches!(o.class(e), ClassExpr::Exact(1, ..)) {
                    stack.push((*f, false));
                }
                stack.push((*f, true));
            }
            (ClassExpr::HasValue(r, _) | ClassExpr::HasSelf(r), true) => out.push(r.named()),
            (ClassExpr::DataSome(d, _) | ClassExpr::DataHasValue(d, _), true)
            | (ClassExpr::DataAll(d, _) | ClassExpr::DataMax(_, d, _), false) => out.push(*d),
            (ClassExpr::DataMin(n, d, _) | ClassExpr::DataExact(n, d, _), true) if *n >= 1 => {
                out.push(*d)
            }
            (ClassExpr::DataExact(_, d, _), false) => out.push(*d),
            _ => {}
        }
    }
}

/// A term to name an axiom's hazard by: the least ([`ReadView::least`]) of its properties,
/// else of the classes and individuals of its expressions (`C ⊑ {a}` names no property).
pub(crate) fn label(o: &ReadView, axiom: &Axiom) -> Option<Term> {
    /// The least class or individual under `roots`, with a stack of its own (the nesting
    /// depth is no call depth), each expression once.
    fn any(o: &ReadView, roots: &[ExprId]) -> Option<Term> {
        let mut seen = ExprSet::default();
        let mut stack: Vec<ExprId> = roots.to_vec();
        let mut found = Vec::new();
        while let Some(e) = stack.pop() {
            if !seen.insert(e) {
                continue;
            }
            match o.class(e) {
                ClassExpr::Class(c) => found.push(*c),
                ClassExpr::OneOf(xs) => found.extend(xs),
                ClassExpr::And(es) | ClassExpr::Or(es) => stack.extend(es),
                ClassExpr::Not(e) => stack.push(*e),
                _ => {}
            }
        }
        o.least(found)
    }
    let exprs: Vec<ExprId> = match axiom {
        Axiom::SubClassOf(a, b) => vec![*a, *b],
        Axiom::EquivalentClasses(v) | Axiom::DisjointClasses(v) => v.clone(),
        // A named class names it; on `⊤` or `⊥`, its parts as for the other class axioms.
        Axiom::DisjointUnion(c, v) => match o.class(*c) {
            ClassExpr::Class(t) => return Some(*t),
            _ => v.clone(),
        },
        // Equality of individuals names no property or class.
        Axiom::SameIndividual(v) => return o.least(v.iter().copied()),
        Axiom::ObjectPropertyDomain(_, c)
        | Axiom::ObjectPropertyRange(_, c)
        | Axiom::DataPropertyDomain(_, c)
        | Axiom::ClassAssertion(c, _) => vec![*c],
        _ => Vec::new(),
    };
    o.least(properties(o, axiom)).or_else(|| any(o, &exprs))
}

/// The properties whose edges can make individuals equal: functional, inverse functional,
/// in a key, functional on data; and, closed downward, every property whose edges are
/// theirs: sub-, equivalent and inverse properties, and a chain's
/// links.
pub(crate) fn equating_properties(o: &ReadView) -> std::collections::HashSet<Term> {
    let mut out = std::collections::HashSet::new();
    for axiom in &o.axioms {
        match axiom {
            Axiom::ObjectCharacteristic(
                Characteristic::Functional | Characteristic::InverseFunctional,
                p,
            ) => {
                out.insert(p.named());
            }
            Axiom::FunctionalDataProperty(d) => {
                out.insert(*d);
            }
            Axiom::HasKey(_, ps, ds) => {
                out.extend(ps.iter().map(|p| p.named()));
                out.extend(ds.iter().copied());
            }
            _ => {}
        }
    }
    loop {
        let before = out.len();
        for axiom in &o.axioms {
            let (subs, sup): (Vec<Term>, Option<Term>) = match axiom {
                Axiom::SubObjectPropertyOf(chain, q) => {
                    (chain.iter().map(|p| p.named()).collect(), Some(q.named()))
                }
                Axiom::SubDataPropertyOf(a, b) => (vec![*a], Some(*b)),
                // Linked both ways: either one's edges are the other's.
                Axiom::EquivalentObjectProperties(_)
                | Axiom::InverseObjectProperties(..)
                | Axiom::EquivalentDataProperties(_) => (properties(o, axiom), None),
                _ => continue,
            };
            let reached = match sup {
                Some(q) => out.contains(&q),
                None => subs.iter().any(|t| out.contains(t)),
            };
            if reached {
                out.extend(subs);
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

/// Whether an uncovered axiom's conclusion (of a subclass axiom, either side's, as for an
/// equivalence) can make individuals equal, fail-closed by construction: it can when it
/// contains, in either polarity, a nominal (also `hasValue`), `Self`, a counting
/// restriction that bounds from above in one of its polarities (`≤ n` and `= n` for
/// n ≥ 1, `≥ n` for n ≥ 2), or a property of `equating` ([`equating_properties`]). No
/// witness or polarity reading: a conjunction of nominals on one witness is as equating
/// as one nominal. `≥ 0` holds of everything and its complement of nothing, so it
/// concludes nothing.
///
/// Then any fact may follow, and its hazard reaches every term.
pub(crate) fn concludes_equality(
    o: &ReadView,
    axiom: &Axiom,
    equating: &std::collections::HashSet<Term>,
) -> bool {
    /// Whether `e` or an expression in it equates, with a stack of its own (the nesting
    /// depth is no call depth), each expression once.
    fn contains(o: &ReadView, e: ExprId, equating: &std::collections::HashSet<Term>) -> bool {
        let p = |r: &ObjProp| equating.contains(&r.named());
        let mut seen: HashSet<ExprId> = HashSet::new();
        let mut stack = vec![e];
        while let Some(e) = stack.pop() {
            if !seen.insert(e) {
                continue;
            }
            // Whether `e` equates by itself, its operands aside.
            let equates = match o.class(e) {
                ClassExpr::OneOf(_) | ClassExpr::HasValue(..) | ClassExpr::HasSelf(_) => true,
                ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing => false,
                ClassExpr::And(es) | ClassExpr::Or(es) => {
                    stack.extend(es.iter().rev());
                    false
                }
                ClassExpr::Not(f) => {
                    stack.push(*f);
                    false
                }
                ClassExpr::Min(0, ..) | ClassExpr::DataMin(0, ..) => false,
                ClassExpr::Max(n, r, f) | ClassExpr::Exact(n, r, f) => {
                    stack.push(*f);
                    *n >= 1 || p(r)
                }
                ClassExpr::Min(n, r, f) => {
                    stack.push(*f);
                    *n >= 2 || p(r)
                }
                ClassExpr::Some(r, f) | ClassExpr::All(r, f) => {
                    stack.push(*f);
                    p(r)
                }
                ClassExpr::DataSome(d, _)
                | ClassExpr::DataAll(d, _)
                | ClassExpr::DataHasValue(d, _)
                | ClassExpr::DataMin(_, d, _)
                | ClassExpr::DataMax(_, d, _)
                | ClassExpr::DataExact(_, d, _) => equating.contains(d),
            };
            if equates {
                return true;
            }
        }
        false
    }
    let any = |v: &[ExprId]| v.iter().any(|&e| contains(o, e, equating));
    match axiom {
        // Both sides: `L ⊑ R` is `¬R ⊑ ¬L`, so `≥ 2 R ⊑ ⊥` is `⊤ ⊑ ≤ 1 R`.
        Axiom::SubClassOf(a, b) => contains(o, *a, equating) || contains(o, *b, equating),
        Axiom::EquivalentClasses(v) | Axiom::DisjointClasses(v) | Axiom::DisjointUnion(_, v) => {
            any(v.as_slice())
        }
        Axiom::ObjectPropertyDomain(_, c)
        | Axiom::ObjectPropertyRange(_, c)
        | Axiom::DataPropertyDomain(_, c)
        | Axiom::ClassAssertion(c, _) => contains(o, *c, equating),
        Axiom::ObjectCharacteristic(
            Characteristic::Functional | Characteristic::InverseFunctional,
            _,
        )
        | Axiom::FunctionalDataProperty(_)
        | Axiom::HasKey(..)
        | Axiom::SameIndividual(_) => true,
        // Any other conclusion on an equating property (a chain into a functional one).
        _ => properties(o, axiom).iter().any(|t| equating.contains(t)),
    }
}

/// The TBox signature as the reader typed it, the individuals left out: the reader types
/// terms by use, assertions included, so an assertion whose terms already have these kinds
/// changes nothing it reads.
#[derive(Debug, Clone, Default)]
pub struct Signature {
    /// Every class and property name, an annotation's property among them.
    pub names: TermSet,
    pub classes: TermSet,
    /// The properties declared, or asserted, as object, as data, as annotation properties.
    pub objects: TermSet,
    pub data: TermSet,
    pub annotations: TermSet,
    /// The data properties declared so: the others' kind is [`crate::mapping::use_kind`]'s.
    pub declared_data: TermSet,
    /// The datatypes declared: none of [`Self::names`], which a pun is asked of.
    pub datatypes: TermSet,
}

/// A set of term ids, hashed fast (ids aren't chosen by an adversary).
pub type TermSet = HashSet<Term, foldhash::fast::RandomState>;

/// [`Signature`] of `o`. O(axioms + class expressions); an assertion of a property or a
/// named class costs a lookup or two, no walk.
pub fn signature(o: &ReadView) -> Signature {
    signature_within(o, &mut Poll::unstopped()).expect("never stops")
}

/// [`signature`], the task's stop polled by the units of its walk: one walk of every
/// axiom's expressions, each visited once.
pub fn signature_within(o: &ReadView, poll: &mut Poll<'_>) -> Result<Signature, Stop> {
    use crate::model::EntityKind::{
        AnnotationProperty, Class, DataProperty, Datatype, ObjectProperty,
    };
    let mut w = Walk::new(o, poll);
    let mut s = Signature::default();
    if let Some(folded) = o.folded_assertions() {
        for property in folded.object_properties() {
            w.poll.tick(1)?;
            s.objects.insert(property);
        }
        for property in folded.data_properties() {
            w.poll.tick(1)?;
            s.data.insert(property);
        }
    }
    // The named classes, a chunk of expressions at a time ([`nrese_exec::POLL_UNITS`]'s rule).
    let (count, chunk) = (o.classes.len() as u32, nrese_exec::POLL_UNITS);
    for start in (0..count).step_by(chunk as usize) {
        let end = start.saturating_add(chunk).min(count);
        if !w.work((end - start) as usize) {
            break;
        }
        for e in start..end {
            if let ClassExpr::Class(c) = o.classes.get(e) {
                s.classes.insert(*c);
            }
        }
    }
    let mut seen = ExprSet::default();
    for axiom in &o.axioms {
        if !w.work(1) {
            break;
        }
        let _ = match axiom {
            Axiom::Declaration(Class, t) => s.classes.insert(*t),
            Axiom::Declaration(ObjectProperty, t) | Axiom::ObjectPropertyAssertion(t, ..) => {
                s.objects.insert(*t)
            }
            Axiom::Declaration(DataProperty, t) => {
                s.declared_data.insert(*t);
                s.data.insert(*t)
            }
            Axiom::DataPropertyAssertion(t, ..) => s.data.insert(*t),
            Axiom::Declaration(AnnotationProperty, t) => s.annotations.insert(*t),
            Axiom::Declaration(Datatype, t) => s.datatypes.insert(*t),
            Axiom::ClassAssertion(c, _) if matches!(o.class(*c), ClassExpr::Class(_)) => false,
            _ => {
                let mut name = |t: Term| {
                    s.names.insert(t);
                };
                let exprs = axiom_properties(axiom, &mut name);
                w.expr_properties(&exprs, &mut seen, &mut name);
                false
            }
        };
    }
    if let Some(stop) = w.stopped {
        return Err(stop);
    }
    // A property declared and never used is a name too, and so are an annotation's property,
    // declared or not, and a SHACL term read as SHACL content: its use as an individual puns.
    let declared = [&s.classes, &s.annotations, &s.objects, &s.data];
    let read_past = o.shacl.iter().chain(&o.annotation_uses);
    for &name in declared.into_iter().flatten().chain(read_past) {
        poll.tick(1)?;
        s.names.insert(name);
    }
    Ok(s)
}

/// The names `o` puns (OWL 2 Structural Specification §5.9): each read both as a named
/// individual and as a class or a property ([`Signature::names`]), and the blank nodes read
/// both as an individual and as the description of one
/// ([`crate::mapping::OntologyData::described_individuals`]). Theorem PR1 (OWL 2
/// Profiles §4.3) needs none, and an equality the RL rules carry to such a name (eq-rep-p,
/// eq-rep-o) equates the class or property, which the Direct Semantics doesn't. Sorted.
fn punned_within(o: &ReadView, poll: &mut Poll<'_>) -> Result<Vec<Term>, Stop> {
    let names = signature_within(o, poll)?.names;
    let mut punned = o.named_individuals_within(&|t| names.contains(&t), poll)?;
    if !o.described_individuals.is_empty() {
        punned.extend_from_slice(&o.described_individuals);
        poll.canonical(&mut punned)?;
    }
    Ok(punned)
}

/// Whether the OWL 2 RL rules over the source read what OWL 2 DL reads of the ontology read:
/// the premise of their closure (theorem PR1, OWL 2 Profiles §4.3: the graph is exactly the
/// RDF mapping of that ontology), per way it breaks ([`premise`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Premise {
    /// A diagnostic past which no model of the read ontology speaks of the source
    /// ([`crate::Diagnostic::is_fatal`]).
    pub fatal: bool,
    /// The rules may read the source otherwise than OWL 2 DL reads the ontology, so a
    /// conclusion of theirs, a clash too, may not be entailed ([`rules_read_differently`]).
    pub reads_otherwise: bool,
    /// The rules read less than the ontology says: what they conclude holds, but not all of it.
    pub reads_less: bool,
}

impl Premise {
    /// The graph is exactly the mapping of what the reader read: the rules decide it.
    pub fn exact(self) -> bool {
        !self.fatal && !self.reads_otherwise && !self.reads_less
    }
}

/// [`Premise`] of `o`: the one place that tells it, from every diagnostic (each kind decided
/// by [`crate::Diagnostic::is_fatal`] and [`crate::Diagnostic::reads_otherwise`], with no
/// catch-all arm) and every part of `o`, each given its verdict below, so that a part added
/// to [`crate::Ontology`] doesn't compile here until it has one. Otherwise: annotation-property axioms
/// or puns (`punned_within`), which PR1 excludes; an empty intersection or union, where a rule
/// naming `owl:Thing` sees a blank node; a list's cell used outside its list, which the rules
/// may equate with another and so read sequences the graph doesn't write. Less: a cardinality
/// spelled otherwise than the rules name it, a statement the rules don't read that was read as
/// axioms they would, or an axiom whose rules would compare or type data values
/// ([`crate::ql::reads_data_values`]: the rule set has no dt-eq or dt-type2).
pub fn premise(o: &ReadView) -> Premise {
    premise_within(o, &mut Poll::unstopped()).expect("never stops")
}

/// [`premise`], its walks polled by `poll`: a stop is its own answer.
pub fn premise_within(o: &ReadView, poll: &mut Poll<'_>) -> Result<Premise, Stop> {
    let ReadView {
        // The axioms read and their parts: what the checks below and the profile read.
        classes: _,
        ranges: _,
        axioms: _,
        sources: _,
        assertions: _,
        diagnostics,
        // Read past: no axiom (an annotation-property axiom is in `annotation_schema`).
        annotations: _,
        // Read by `rules_read_differently`, as are `empty_list` and `list_cell_outside`.
        annotation_schema: _,
        // A name of two kinds among them is a `Diagnostic::TwoKinds` (`crate::typing`).
        annotation_uses: _,
        annotation_axioms: _,
        // SHACL content has no OWL meaning; copies across an equality are the status's own.
        shacl: _,
        // Ids, of the built-in properties and of the data axioms' literals.
        builtin: _,
        data: _,
        // Each in a nominal or `hasValue` is a `Diagnostic::AnonymousIndividual`.
        anonymous: _,
        // Each is a `Diagnostic::Rule`, fatal.
        rules: _,
        // Read by `reads_less`, as is `rules_unread`.
        noncanonical_cardinality: _,
        empty_list: _,
        // Read by `reads_data_values`.
        qualified_data_max: _,
        rules_unread: _,
        list_cell_outside: _,
        // Among the puns, which `rules_read_differently` reads.
        described_individuals: _,
        // Values that name a hazard's term, not axioms.
        values: _,
    } = o;
    Ok(Premise {
        fatal: diagnostics.iter().any(crate::Diagnostic::is_fatal),
        reads_otherwise: rules_read_differently_within(o, poll)?,
        reads_less: reads_less(o, poll)?.is_some(),
    })
}

/// The first part of `o` the OWL 2 RL rules read less of than the ontology says
/// ([`Premise::reads_less`]): a cardinality spelled otherwise than they name it, a statement
/// they don't read that was read as axioms they would, or a data value they would compare.
fn reads_less(o: &ReadView, poll: &mut Poll<'_>) -> Result<Option<Outside>, Stop> {
    let term = match o.noncanonical_cardinality.or(o.rules_unread) {
        Some(term) => Some(term),
        None => crate::ql::reads_data_values_within(o, poll)?,
    };
    Ok(term.map(Outside::Term))
}

/// Why an ontology is off the RL rules' route ([`outside_rl_within`]): what must stand for it
/// to stay off, the reader's typing of its terms as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outside {
    /// The statements an axiom outside OWL 2 RL was read from, in each of its graphs and forms,
    /// or the statement that uses OWL's vocabulary outside the mapping
    /// ([`crate::Diagnostic::NotOwl`]); sorted. While they stand, the reader reads the same.
    Statements(Vec<[Term; 3]>),
    /// A folded data assertion's literal outside RL's datatypes, or a part the premise
    /// ([`premise`]) is decided on by a term and its uses: a pun, a name of two kinds, an
    /// annotation property given a schema, an empty list, a list's cell used outside its list,
    /// a cardinality spelled otherwise, a statement the rules don't read, a data value they
    /// would compare, or a fatal diagnostic's node. It stands while no statement naming the
    /// term is deleted.
    Term(Term),
    /// Stated by no statement or term: a DL-safe rule ([`crate::Diagnostic::Rule`]), text
    /// the functional-syntax reader can't read, an axiom read from no statement.
    Any,
}

impl Outside {
    /// Whether the reason stands once `triple` is deleted, all else as it was.
    pub fn stands_without(&self, triple: [Term; 3]) -> bool {
        match self {
            Self::Statements(triples) => triples.binary_search(&triple).is_err(),
            Self::Term(term) => !triple.contains(term),
            Self::Any => false,
        }
    }

    fn of(diagnostic: &crate::Diagnostic) -> Self {
        use crate::Diagnostic::{NotOwl, RepeatedOperand, Rule, Syntax};
        match *diagnostic {
            NotOwl { triple } => Self::Statements(vec![triple]),
            Rule { .. } | Syntax { .. } | RepeatedOperand => Self::Any,
            // Every other kind is reported by one term (`Diagnostic::key`).
            _ => Self::Term(diagnostic.key().0[0]),
        }
    }
}

/// Why the RL rules don't decide `o` (theorem PR1): a folded data assertion's literal outside
/// OWL 2 RL's datatypes, by the literal (the least, so the same one each read); else the first
/// axiom outside OWL 2 RL, by the statements it was read from; else the first part that
/// breaks the rules' premise ([`premise`]). `None` where they decide it, which is
/// [`of_ontology`]'s `rl` and an [`exact`](Premise::exact) premise. One reason is enough: a
/// route carried to a new revision stays off while it stands ([`Outside::stands_without`]).
/// Its walks polled by `poll`.
pub fn outside_rl_within(o: &ReadView, poll: &mut Poll<'_>) -> Result<Option<Outside>, Stop> {
    if let Some(folded) = o.folded_assertions() {
        let mut least = None;
        for &literal in &folded.literals {
            poll.tick(1)?;
            if !rl_data_assertion(o, literal) && least.is_none_or(|l| literal < l) {
                least = Some(literal);
            }
        }
        if let Some(literal) = least {
            return Ok(Some(Outside::Term(literal)));
        }
    }
    let first = {
        let mut w = Walk::new(o, poll);
        let found = (o.axioms.iter()).position(|axiom| !w.work(1) || !w.of(axiom).rl);
        if let Some(stop) = w.stopped {
            return Err(stop);
        }
        found
    };
    if let Some(i) = first {
        let sources = o.sources.get(i).into_iter().flatten();
        let mut triples: Vec<[Term; 3]> = sources.flat_map(|s| s.triples.clone()).collect();
        triples.sort_unstable();
        triples.dedup();
        let read_from = if triples.is_empty() {
            Outside::Any
        } else {
            Outside::Statements(triples)
        };
        return Ok(Some(read_from));
    }
    if let Some(fatal) = o.diagnostics.iter().find(|d| d.is_fatal()) {
        return Ok(Some(Outside::of(fatal)));
    }
    if let Some(otherwise) = reads_otherwise(o, poll)? {
        return Ok(Some(otherwise));
    }
    reads_less(o, poll)
}

/// Whether the OWL 2 RL rules may read `o` otherwise than OWL 2 DL does
/// ([`Premise::reads_otherwise`], as [`premise`] says): what a clash of theirs needs to be a
/// verdict.
pub fn rules_read_differently(o: &ReadView) -> bool {
    rules_read_differently_within(o, &mut Poll::unstopped()).expect("never stops")
}

fn rules_read_differently_within(o: &ReadView, poll: &mut Poll<'_>) -> Result<bool, Stop> {
    Ok(reads_otherwise(o, poll)?.is_some())
}

/// The first part the OWL 2 RL rules may read otherwise than OWL 2 DL does
/// ([`rules_read_differently`]), the puns' walk last.
fn reads_otherwise(o: &ReadView, poll: &mut Poll<'_>) -> Result<Option<Outside>, Stop> {
    let named = (o.annotation_schema.first().copied())
        .or(o.empty_list)
        .or(o.list_cell_outside);
    if let Some(term) = named {
        return Ok(Some(Outside::Term(term)));
    }
    if let Some(d) = o.diagnostics.iter().find(|d| d.reads_otherwise()) {
        return Ok(Some(Outside::of(d)));
    }
    Ok(punned_within(o, poll)?.first().copied().map(Outside::Term))
}

/// The profiles every axiom of `o` is in.
pub fn of_ontology(o: &ReadView) -> Profiles {
    of_ontology_within(o, &mut Poll::unstopped()).expect("never stops")
}

/// [`of_ontology`], the task's stop polled by the units of its walk: one walk for every
/// axiom, each expression decided once per grammar position and each data range once.
pub fn of_ontology_within(o: &ReadView, poll: &mut Poll<'_>) -> Result<Profiles, Stop> {
    let mut w = Walk::new(o, poll);
    let mut profiles = Profiles::ALL;
    if let Some(folded) = o.folded_assertions() {
        for &literal in &folded.literals {
            w.poll.tick(1)?;
            profiles.rl &= rl_data_assertion(o, literal);
        }
    }
    for axiom in &o.axioms {
        if !w.work(1) {
            break;
        }
        profiles = profiles.and(w.of(axiom));
    }
    match w.stopped {
        Some(stop) => Err(stop),
        None => Ok(profiles),
    }
}

fn rl_data_assertion(o: &ReadView, literal: Term) -> bool {
    o.data
        .literals
        .get(&literal)
        .is_some_and(|l| l.datatype.as_deref().is_none_or(rl_datatype))
}

#[cfg(test)]
mod tests {
    use super::rl_datatype;

    /// OWL 2 RL's datatypes are the datatype map's but `owl:real` and `owl:rational`
    /// (Profiles §4.2.1); a datatype the ontology names outside the reserved namespaces fixes
    /// no values, and one inside them that isn't the map's isn't RL's.
    #[test]
    fn rl_takes_the_map_and_names_outside_the_reserved_namespaces() {
        let xsd = |local: &str| format!("http://www.w3.org/2001/XMLSchema#{local}");
        for (iri, rl) in [
            (xsd("integer"), true),
            (xsd("unsignedByte"), true),
            (xsd("language"), true),
            (
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString".into(),
                true,
            ),
            ("http://www.w3.org/2000/01/rdf-schema#Literal".into(), true),
            ("http://www.w3.org/2002/07/owl#real".into(), false),
            ("http://www.w3.org/2002/07/owl#rational".into(), false),
            (xsd("date"), false),
            ("http://www.w3.org/2002/07/owl#Thing".into(), false),
            ("http://example.com/T".into(), true),
        ] {
            assert_eq!(rl_datatype(&iri), rl, "{iri}");
        }
    }
}
