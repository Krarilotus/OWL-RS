//! What the rewriting doesn't follow (docs/design/ql-rewriting.md §7): axioms outside OWL 2
//! QL that can meet the anonymous individuals the rewriting reasons about, and the terms
//! whose answers may then be missing. Conservative: a term may be marked that loses
//! nothing, never the other way round.

use std::collections::{HashMap, HashSet, VecDeque};

use super::tbox::{Basic, Type};
use crate::diagnostics::Diagnostic;
use crate::mapping::{Ontology, ReadView, TermKey};
use crate::model::{Axiom, Characteristic, ClassExpr, ExprId, Term};
use crate::poll::Poll;
use nrese_exec::Stop;

/// An axiom the rewriting doesn't follow, by the property or class it is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hazard {
    Transitive(Term),
    /// In a property chain, as a link or as its result.
    Chain(Term),
    /// Functional or inverse functional.
    Functional(Term),
    /// A class with a key.
    Key(Term),
    /// Under a cardinality restriction with a maximum.
    Cardinality(Term),
    /// Under `allValuesFrom`.
    Universal(Term),
    /// Under `hasValue`.
    Value(Term),
    /// Under `hasSelf`.
    SelfRestriction(Term),
    /// Under a qualified `someValuesFrom` on the left of an axiom.
    LeftExistential(Term),
    /// Under a minimum cardinality on the left of an axiom that isn't read: above 1, or 0
    /// inside a complex left side.
    LeftMinimum(Term),
    /// In an intersection, a filler or a complex expression on the left of an axiom.
    LeftClass(Term),
    /// A class contained in a union or an enumeration.
    Union(Term),
    Enumeration(Term),
    /// The role of an existential whose filler the rewriting reads only in part.
    Filler(Term),
    /// The role of an existential an individual is asserted to be in.
    Asserted(Term),
    /// The role of an existential in a conclusion the TBox doesn't read (under a universal,
    /// a union or a complement, after a left side it doesn't read, a disjoint union's
    /// covering): anonymous individuals no generator types (I24b).
    Untyped(Term),
    /// A term on the right of an axiom whose left side any individual may be in, with
    /// none of that side's classes or properties (`⊤ ⊓ ≥ 0 R.⊤`, `B ⊔ ¬B`), where the
    /// rewriting doesn't read the axiom.
    OpenLeft(Term),
    /// [`Self::OpenLeft`] where the term is an anonymous individual (a blank node) its
    /// conclusion enumerates, which a reason never names.
    OpenLeftAnonymous,
    /// An axiom on the term outside the profile of the closure the rewriting runs over,
    /// and not covered by another hazard ([`crate::profile::covered`]). The closure's rules
    /// are complete only for that profile, so named individuals may miss its conclusions
    /// (I24c).
    OutsideProfile(Term),
    /// [`Self::OutsideProfile`] where the only term to name it by is an anonymous individual
    /// (a blank node), which a reason never names: its label is the store's.
    OutsideProfileAnonymous,
    /// An axiom outside the profile, as [`Self::OutsideProfile`], that equates individuals:
    /// global, named by no term whether or not one could name it.
    Equating,
    /// An axiom the reader leaves out or alters ([`Diagnostic::alters_axioms`]), with its
    /// diagnostic: any term may miss the axiom's conclusions (I24c-2): global.
    LeftOut(Diagnostic),
    /// A data property whose values OWL 2 RL's rules would compare or type
    /// ([`reads_data_values`]), or a property not declared an object property in a key or
    /// a disjointness, which may be one: global.
    DataValues(Term),
    /// What the closure's rules don't read as the RDF mapping does: under OWL 2 RL's, a
    /// restriction whose cardinality isn't spelled as the mapping writes it
    /// ([`Ontology::noncanonical_cardinality`]); under either, an empty intersection or union
    /// ([`Ontology::empty_list`]): global.
    Unread(Term),
    /// [`Self::Unread`] where the term is a blank node (a restriction or a list), which a
    /// reason never names.
    UnreadAnonymous,
}

/// A data property whose values OWL 2 RL's rules would compare or type, where the rule
/// set leaves out dt-eq and dt-type2: one value in two lexical forms (`"1"`, `"01"`) is
/// two terms to it, and a literal has no datatype. A key on it (prp-key), a negative
/// assertion of it (prp-npa2), disjoint data properties (prp-pdw, prp-adp), a hasValue
/// (cls-hv2), a someValuesFrom (cls-svf1) or a qualified maximum (`owl:onDataRange`, which
/// cls-maxqc1-4 don't read: [`Ontology::qualified_data_max`]) on it. `None`: the closure's
/// answers don't rest on these. The property a QL reason names: of several, the least by
/// value ([`ReadView::least`]).
pub fn reads_data_values(ontology: &Ontology) -> Option<Term> {
    data_values(ontology, &mut Poll::unstopped(), true).expect("never stops")
}

/// [`reads_data_values`] for the OWL 2 RL premise, which asks whether there is one: the first
/// found, the scan stopped there, each axiom and class expression a unit of `poll`'s.
pub(crate) fn reads_data_values_within(
    ontology: &ReadView,
    poll: &mut Poll<'_>,
) -> Result<Option<Term>, Stop> {
    data_values(ontology, poll, false)
}

/// The axioms' properties if any, else the qualified maximum's, else the expressions': the
/// least of them by value where `least`, else the first found.
fn data_values(
    ontology: &ReadView,
    poll: &mut Poll<'_>,
    least: bool,
) -> Result<Option<Term>, Stop> {
    let mut found = Vec::new();
    for axiom in &ontology.axioms {
        poll.tick(1)?;
        match axiom {
            Axiom::HasKey(_, _, data) => found.extend(data),
            Axiom::NegativeDataPropertyAssertion(p, ..) => found.push(*p),
            Axiom::DisjointDataProperties(ps) => found.extend(ps),
            _ => {}
        }
        if !least && !found.is_empty() {
            return Ok(found.first().copied());
        }
    }
    if !found.is_empty() {
        return Ok(ontology.least(found));
    }
    if ontology.qualified_data_max.is_some() {
        return Ok(ontology.qualified_data_max);
    }
    let classes = &ontology.classes;
    for e in 0..classes.len() as u32 {
        poll.tick(1)?;
        if let ClassExpr::DataHasValue(p, _) | ClassExpr::DataSome(p, _) = *classes.get(e) {
            if !least {
                return Ok(Some(p));
            }
            found.push(p);
        }
    }
    Ok(ontology.least(found))
}

impl Hazard {
    /// The public group that owns this construct.
    pub fn kind(self) -> &'static str {
        match self {
            Self::LeftOut(_) => "left-out",
            Self::LeftExistential(_) => "left-existential",
            _ => "outside-profile",
        }
    }

    /// The construct itself, independently of the terms on which answers may be missing.
    pub fn construct(self) -> &'static str {
        match self {
            Self::LeftExistential(_) => "qualified someValuesFrom on the left of an axiom",
            Self::LeftOut(_) => "axiom left out or altered by the reader",
            _ => "axiom outside the supported OWL 2 QL fragment",
        }
    }

    /// The profile that can decide conclusions about this construct.
    pub fn decided_by(self) -> &'static str {
        match self {
            Self::LeftOut(_) | Self::Unread(_) | Self::UnreadAnonymous => {
                "owl2-dl where the input is OWL 2 DL"
            }
            _ => "owl2-dl",
        }
    }

    /// The property or class it is about; none for [`Self::Equating`].
    pub fn term(self) -> Option<Term> {
        Some(match self {
            Self::Transitive(t)
            | Self::Chain(t)
            | Self::Functional(t)
            | Self::Key(t)
            | Self::Cardinality(t)
            | Self::Universal(t)
            | Self::Value(t)
            | Self::SelfRestriction(t)
            | Self::LeftExistential(t)
            | Self::LeftMinimum(t)
            | Self::LeftClass(t)
            | Self::Union(t)
            | Self::Enumeration(t)
            | Self::Filler(t)
            | Self::Asserted(t)
            | Self::Untyped(t)
            | Self::OpenLeft(t)
            | Self::OutsideProfile(t)
            | Self::DataValues(t)
            | Self::Unread(t) => t,
            Self::OutsideProfileAnonymous
            | Self::OpenLeftAnonymous
            | Self::UnreadAnonymous
            | Self::Equating
            | Self::LeftOut(_) => return None,
        })
    }

    /// Whether it can make an anonymous individual equal to another: then any fact may
    /// follow.
    pub fn equates(self) -> bool {
        matches!(
            self,
            Self::Functional(_) | Self::Key(_) | Self::Cardinality(_) | Self::Enumeration(_)
        )
    }

    /// What it is, with `name` writing its term.
    pub fn describe(self, name: &dyn Fn(Term) -> String) -> String {
        let t = self.term().map(name).unwrap_or_default();
        match self {
            Self::Transitive(_) => format!("{t} is transitive"),
            Self::Chain(_) => format!("{t} is in a property chain"),
            Self::Functional(_) => format!("{t} is functional or inverse functional"),
            Self::Key(_) => format!("{t} has a key"),
            Self::Cardinality(_) => format!("a maximum cardinality on {t}"),
            Self::Universal(_) => format!("an allValuesFrom restriction on {t}"),
            Self::Value(_) => format!("a hasValue restriction on {t}"),
            Self::SelfRestriction(_) => format!("a hasSelf restriction on {t}"),
            Self::LeftExistential(_) => {
                format!("a qualified someValuesFrom on {t} on the left of an axiom")
            }
            Self::LeftMinimum(_) => {
                format!("a minimum cardinality on {t} on the left of an axiom")
            }
            Self::LeftClass(_) => format!("{t} in a complex class expression on the left"),
            Self::Union(_) => format!("{t} is contained in a union"),
            Self::Enumeration(_) => format!("{t} is contained in an enumeration"),
            Self::Filler(_) => format!("an existential on {t} with a filler beyond OWL 2 QL"),
            Self::Asserted(_) => {
                format!("an individual is asserted to be in an existential on {t}")
            }
            Self::Untyped(_) => {
                format!("an existential on {t} in a conclusion the TBox doesn't read")
            }
            Self::OpenLeft(_) => {
                format!("an axiom on {t} whose left side any individual may be in")
            }
            Self::OpenLeftAnonymous => "an axiom whose left side any individual may be in, on \
                                        an anonymous individual"
                .to_owned(),
            Self::OutsideProfile(_) => {
                format!("an axiom on {t} outside the profile whose rules the closure applies")
            }
            Self::OutsideProfileAnonymous => {
                "an axiom outside the profile whose rules the closure applies, on an anonymous \
                 individual"
                    .to_owned()
            }
            Self::Equating => "an axiom outside the profile equates individuals".to_owned(),
            Self::LeftOut(d) => format!(
                "the reader leaves out or alters an axiom: {}",
                d.describe(name)
            ),
            Self::DataValues(_) => format!(
                "an axiom may compare or type values of {t}, and the rule set leaves out dt-eq \
                 and dt-type2: one value in two lexical forms isn't matched, nor a value's \
                 datatype read"
            ),
            Self::Unread(_) => format!(
                "the rules don't read {t} as the RDF mapping does: a cardinality they read only \
                 in the mapping's spelling (\"0\" or \"1\"^^xsd:nonNegativeInteger), or an \
                 empty intersection or union"
            ),
            Self::UnreadAnonymous => "the rules don't read a blank node as the RDF mapping does: \
                                      a cardinality they read only in the mapping's spelling \
                                      (\"0\" or \"1\"^^xsd:nonNegativeInteger), or an empty \
                                      intersection or union"
                .to_owned(),
        }
    }

    /// Its kind's place in a choice among hazards on one term ([`hazard_key`]): the order of
    /// the variants.
    fn rank(self) -> u8 {
        match self {
            Self::Transitive(_) => 0,
            Self::Chain(_) => 1,
            Self::Functional(_) => 2,
            Self::Key(_) => 3,
            Self::Cardinality(_) => 4,
            Self::Universal(_) => 5,
            Self::Value(_) => 6,
            Self::SelfRestriction(_) => 7,
            Self::LeftExistential(_) => 8,
            Self::LeftMinimum(_) => 9,
            Self::LeftClass(_) => 10,
            Self::Union(_) => 11,
            Self::Enumeration(_) => 12,
            Self::Filler(_) => 13,
            Self::Asserted(_) => 14,
            Self::Untyped(_) => 15,
            Self::OpenLeft(_) => 16,
            Self::OpenLeftAnonymous => 17,
            Self::OutsideProfile(_) => 18,
            Self::OutsideProfileAnonymous => 19,
            Self::Equating => 20,
            Self::LeftOut(_) => 21,
            Self::DataValues(_) => 22,
            Self::Unread(_) => 23,
            Self::UnreadAnonymous => 24,
        }
    }
}

/// The hazards of an ontology and the terms they reach.
#[derive(Debug, Clone, Default)]
pub(crate) struct Hazards {
    /// The constructs before selecting a reason for each answer.
    pub constructs: HashSet<Hazard>,
    /// Terms whose answers may be missing, each with the hazard that reached it.
    pub affected: HashMap<Term, Hazard>,
    /// A hazard that reaches every term (one that can equate individuals).
    pub global: Option<Hazard>,
}

/// Where a class expression stands in an axiom.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The whole left side (a subclass): plain classes, unions and `∃P` are QL.
    LeftTop,
    /// Inside a complex left side.
    Left,
    /// On the right; with the role of the existential it is the filler of, if any.
    Right(Option<Term>),
}

struct Collect<'a> {
    o: &'a Ontology,
    found: Vec<Hazard>,
    /// Terms in each outermost counting restriction's filler, with its [`Hazard::Cardinality`].
    /// This includes nested fillers. A membership missed here misses an equality the
    /// restriction makes.
    counted: Vec<(Term, Hazard)>,
}

impl Collect<'_> {
    /// Walked with a stack of its own (the nesting depth is no call depth): each
    /// expression's hazards, then its operands', from the left.
    fn walk(&mut self, e: ExprId, place: Place) {
        let mut stack = vec![(e, place, false)];
        while let Some((e, place, counted)) = stack.pop() {
            self.walk_one(e, place, counted, &mut stack);
        }
    }

    /// One expression of [`Self::walk`]: its own hazards, and its operands onto `stack`,
    /// the first on top.
    fn walk_one(
        &mut self,
        e: ExprId,
        place: Place,
        counted: bool,
        stack: &mut Vec<(ExprId, Place, bool)>,
    ) {
        let o = self.o;
        let partial = |c: &mut Self| {
            if let Place::Right(Some(role)) = place {
                c.found.push(Hazard::Filler(role));
            }
        };
        match o.class(e) {
            ClassExpr::Class(c) => {
                if place == Place::Left {
                    self.found.push(Hazard::LeftClass(*c));
                }
            }
            ClassExpr::Thing | ClassExpr::Nothing => {}
            ClassExpr::And(parts) => {
                let inner = if place == Place::LeftTop {
                    Place::Left
                } else {
                    place
                };
                stack.extend(parts.iter().rev().map(|&p| (p, inner, counted)));
            }
            ClassExpr::Or(parts) => {
                partial(self);
                let inner = if place == Place::LeftTop {
                    Place::LeftTop
                } else {
                    place
                };
                stack.extend(parts.iter().rev().map(|&p| (p, inner, counted)));
            }
            ClassExpr::Not(inner) => {
                partial(self);
                stack.push((*inner, Place::Left, counted));
            }
            ClassExpr::OneOf(_) => partial(self),
            // On the left, `≥ 0 R.C` is `⊤` and `≥ n R.C` for n ≥ 2 isn't read (`Tbox`'s
            // left sides). `≥ 0 R.C` as a whole left side is read exactly; inside one, it
            // is marked with its filler, as an existential there is.
            ClassExpr::Min(n, p, f) if *n != 1 && matches!(place, Place::LeftTop | Place::Left) => {
                if *n >= 2 || place == Place::Left {
                    self.found.push(Hazard::LeftMinimum(p.named()));
                    stack.push((*f, Place::Left, counted));
                }
            }
            ClassExpr::Some(p, f) | ClassExpr::Min(_, p, f) => {
                let thing = matches!(o.class(*f), ClassExpr::Thing);
                match place {
                    Place::LeftTop if thing => {}
                    Place::LeftTop | Place::Left => {
                        self.found.push(Hazard::LeftExistential(p.named()));
                        stack.push((*f, Place::Left, counted));
                    }
                    Place::Right(_) => stack.push((*f, Place::Right(Some(p.named())), counted)),
                }
            }
            ClassExpr::Exact(_, p, f) | ClassExpr::Max(_, p, f) => {
                partial(self);
                let h = Hazard::Cardinality(p.named());
                self.found.push(h);
                // An outer restriction already recorded every term in this filler.
                // The first equating hazard for each term wins.
                if !counted {
                    let mut filler = Vec::new();
                    terms(o, *f, &mut filler);
                    self.counted.extend(filler.into_iter().map(|t| (t, h)));
                }
                stack.push((*f, Place::Left, true));
            }
            ClassExpr::All(p, f) => {
                partial(self);
                self.found.push(Hazard::Universal(p.named()));
                stack.push((*f, Place::Left, counted));
            }
            ClassExpr::HasValue(p, _) => {
                partial(self);
                self.found.push(Hazard::Value(p.named()));
            }
            ClassExpr::HasSelf(p) => {
                partial(self);
                self.found.push(Hazard::SelfRestriction(p.named()));
            }
            ClassExpr::DataSome(p, _) | ClassExpr::DataMin(_, p, _) => {
                if matches!(place, Place::LeftTop | Place::Left) {
                    self.found.push(Hazard::LeftExistential(*p));
                }
            }
            ClassExpr::DataAll(p, _) => {
                partial(self);
                self.found.push(Hazard::Universal(*p));
            }
            ClassExpr::DataHasValue(p, _) => {
                partial(self);
                self.found.push(Hazard::Value(*p));
            }
            ClassExpr::DataMax(_, p, _) | ClassExpr::DataExact(_, p, _) => {
                partial(self);
                self.found.push(Hazard::Cardinality(*p));
            }
        }
    }
}

/// `on(t)`, or `anonymous` where `t` is an anonymous individual or another blank node
/// ([`TermKey::Anonymous`]), which a reason never names: its label is the store's.
fn naming(o: &Ontology, t: Term, on: fn(Term) -> Hazard, anonymous: Hazard) -> Hazard {
    match o.term_key(t) {
        TermKey::Anonymous(_) => anonymous,
        _ => on(t),
    }
}

/// [`Hazard::OutsideProfile`] on `t`, by [`naming`].
fn outside_profile(o: &Ontology, t: Term) -> Hazard {
    naming(
        o,
        t,
        Hazard::OutsideProfile,
        Hazard::OutsideProfileAnonymous,
    )
}

/// [`Hazard::Unread`] on `t`, by [`naming`].
pub(crate) fn unread_hazard(o: &Ontology, t: Term) -> Hazard {
    naming(o, t, Hazard::Unread, Hazard::UnreadAnonymous)
}

/// [`hazard_key`]'s value.
type HazardKey<'a> = (bool, Option<TermKey<'a>>, u8, Option<(bool, String)>);

/// A hazard's place in a choice among hazards, the same in every load order: the term it
/// names by value ([`Ontology::term_key`]), one that names none after every one that names
/// one; then its kind ([`Hazard::rank`]); then, for a diagnostic, the reader's catch-all
/// ([`Diagnostic::Malformed`]) after every specific kind, and among those of equal rank its
/// text with each term written by value.
fn hazard_key(o: &Ontology, h: Hazard) -> HazardKey<'_> {
    let t = h.term();
    let text = match h {
        Hazard::LeftOut(d) => Some((
            matches!(d, Diagnostic::Malformed { .. }),
            d.describe(&|t| o.term_text(t)),
        )),
        _ => None,
    };
    (t.is_none(), t.map(|t| o.term_key(t)), h.rank(), text)
}

/// The lesser of `current` and `h` by [`hazard_key`]; `current` on a tie, and where they are
/// one hazard (no key is read then).
fn least_hazard(o: &Ontology, current: Option<Hazard>, h: Hazard) -> Hazard {
    match current {
        Some(c) if c == h || hazard_key(o, c) <= hazard_key(o, h) => c,
        _ => h,
    }
}

/// The lesser of `current` and `h` ([`least_hazard`]), either of which may be none.
pub(crate) fn least_of(o: &Ontology, current: Option<Hazard>, h: Option<Hazard>) -> Option<Hazard> {
    match h {
        Some(h) => Some(least_hazard(o, current, h)),
        None => current,
    }
}

/// `seeds` grouped by hazard, the groups in the order of [`hazard_key`]: the order the walks
/// take them in, the same in every load order. Only the distinct hazards are sorted: within
/// a group the walk gives every term it reaches the group's hazard, so which seed goes
/// first doesn't change what it reaches.
fn by_hazard<S>(
    o: &Ontology,
    seeds: impl IntoIterator<Item = (S, Hazard)>,
) -> Vec<(Hazard, Vec<S>)> {
    let mut groups: HashMap<Hazard, Vec<S>> = HashMap::new();
    for (s, h) in seeds {
        groups.entry(h).or_default().push(s);
    }
    let mut groups: Vec<(Hazard, Vec<S>)> = groups.into_iter().collect();
    groups.sort_by_cached_key(|&(h, _)| hazard_key(o, h));
    groups
}

/// `h` kept for `t` in `map` where it is less ([`least_hazard`]) than the one there.
fn keep_least(o: &Ontology, map: &mut HashMap<Term, Hazard>, t: Term, h: Hazard) {
    let least = least_hazard(o, map.get(&t).copied(), h);
    map.insert(t, least);
}

/// The named classes and properties of an expression, in the order of a walk from the
/// left, with a stack of its own (the nesting depth is no call depth).
fn terms(o: &Ontology, e: ExprId, out: &mut Vec<Term>) {
    terms_where(o, e, out, |_| true);
}

fn terms_where(
    o: &Ontology,
    e: ExprId,
    out: &mut Vec<Term>,
    mut visit: impl FnMut(ExprId) -> bool,
) {
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        if !visit(e) {
            continue;
        }
        match o.class(e) {
            ClassExpr::Class(c) => out.push(*c),
            ClassExpr::Thing | ClassExpr::Nothing | ClassExpr::OneOf(_) => {}
            ClassExpr::And(parts) | ClassExpr::Or(parts) => stack.extend(parts.iter().rev()),
            ClassExpr::Not(inner) => stack.push(*inner),
            ClassExpr::Some(p, f)
            | ClassExpr::All(p, f)
            | ClassExpr::Min(_, p, f)
            | ClassExpr::Max(_, p, f)
            | ClassExpr::Exact(_, p, f) => {
                out.push(p.named());
                stack.push(*f);
            }
            ClassExpr::HasValue(p, _) | ClassExpr::HasSelf(p) => out.push(p.named()),
            ClassExpr::DataSome(p, _)
            | ClassExpr::DataAll(p, _)
            | ClassExpr::DataHasValue(p, _)
            | ClassExpr::DataMin(_, p, _)
            | ClassExpr::DataMax(_, p, _)
            | ClassExpr::DataExact(_, p, _) => out.push(*p),
        }
    }
}

/// The terms a reason of these hazards may name, or choose among by value
/// ([`Ontology::term_key`]), each once: every term of a class expression; every term of an
/// axiom other than an assertion; an assertion's property; every term a diagnostic's text
/// writes; and the terms the reader kept for the hazards ([`Ontology::empty_list`] and the
/// others). Never an assertion's individuals, a list's cells or the vocabulary of the
/// statements: no reason names those, so the read takes the values of these terms only
/// ([`crate::read_with_disjoint_reading`]).
pub(crate) fn nameable(o: &Ontology) -> Vec<Term> {
    let mut out: Vec<Term> = Vec::new();
    for e in 0..o.classes.len() as u32 {
        match o.classes.get(e) {
            ClassExpr::Class(c) => out.push(*c),
            ClassExpr::OneOf(individuals) => out.extend(individuals),
            ClassExpr::HasValue(p, x) => out.extend([p.named(), *x]),
            ClassExpr::Some(p, _)
            | ClassExpr::All(p, _)
            | ClassExpr::Min(_, p, _)
            | ClassExpr::Max(_, p, _)
            | ClassExpr::Exact(_, p, _)
            | ClassExpr::HasSelf(p) => out.push(p.named()),
            ClassExpr::DataSome(p, _)
            | ClassExpr::DataAll(p, _)
            | ClassExpr::DataHasValue(p, _)
            | ClassExpr::DataMin(_, p, _)
            | ClassExpr::DataMax(_, p, _)
            | ClassExpr::DataExact(_, p, _) => out.push(*p),
            ClassExpr::Thing
            | ClassExpr::Nothing
            | ClassExpr::And(_)
            | ClassExpr::Or(_)
            | ClassExpr::Not(_) => {}
        }
    }
    // Every variant spelled out: an axiom added is a choice here, or it doesn't compile. An
    // axiom's expressions are among the class expressions above.
    for axiom in &o.axioms {
        match axiom {
            Axiom::ObjectPropertyAssertion(p, ..)
            | Axiom::NegativeObjectPropertyAssertion(p, ..)
            | Axiom::DataPropertyAssertion(p, ..)
            | Axiom::NegativeDataPropertyAssertion(p, ..) => out.push(*p),
            Axiom::SameIndividual(v) | Axiom::DifferentIndividuals(v) => out.extend(v),
            Axiom::Declaration(_, t)
            | Axiom::FunctionalDataProperty(t)
            | Axiom::DataPropertyDomain(t, _)
            | Axiom::DataPropertyRange(t, _)
            | Axiom::DatatypeDefinition(t, _) => out.push(*t),
            Axiom::SubDataPropertyOf(a, b) => out.extend([*a, *b]),
            Axiom::EquivalentDataProperties(v) | Axiom::DisjointDataProperties(v) => out.extend(v),
            Axiom::SubObjectPropertyOf(chain, q) => {
                out.extend(chain.iter().chain([q]).map(|p| p.named()))
            }
            Axiom::EquivalentObjectProperties(v) | Axiom::DisjointObjectProperties(v) => {
                out.extend(v.iter().map(|p| p.named()))
            }
            Axiom::InverseObjectProperties(p, q) => out.extend([p.named(), q.named()]),
            Axiom::ObjectPropertyDomain(p, _)
            | Axiom::ObjectPropertyRange(p, _)
            | Axiom::ObjectCharacteristic(_, p) => out.push(p.named()),
            Axiom::HasKey(_, ps, ds) => {
                out.extend(ps.iter().map(|p| p.named()).chain(ds.iter().copied()))
            }
            Axiom::SubClassOf(..)
            | Axiom::EquivalentClasses(_)
            | Axiom::DisjointClasses(_)
            | Axiom::DisjointUnion(..)
            | Axiom::ClassAssertion(..) => {}
        }
    }
    // The terms a diagnostic's text writes, as it writes them.
    let written = std::cell::RefCell::new(Vec::new());
    for d in &o.diagnostics {
        d.describe(&|t| {
            written.borrow_mut().push(t);
            String::new()
        });
    }
    out.extend(written.into_inner());
    out.extend(
        [
            o.empty_list,
            o.noncanonical_cardinality,
            o.qualified_data_max,
        ]
        .into_iter()
        .flatten(),
    );
    nrese_exec::sort::sort_dedup_ids(&mut out);
    out
}

/// What the TBox read of an ontology, for its hazards.
pub(crate) struct Read<'a> {
    /// The conclusions it doesn't read, each with its polarity: its ledger.
    pub unread: &'a std::collections::BTreeSet<(ExprId, bool)>,
    /// The axioms it reads only in part or not at all, by index, ascending.
    pub partial: &'a [usize],
    /// Whether the closure is OWL 2 RL's (`Closure::lists`); QL's otherwise.
    pub rl: bool,
}

/// The hazards of `o` and the terms they reach, given the anonymous individuals' types
/// (`types`, with `basics` naming their concepts) and what the TBox `read`.
pub(crate) fn hazards(
    o: &Ontology,
    types: &[Type],
    read: &Read<'_>,
    basic: &dyn Fn(u32) -> Basic,
) -> Hazards {
    hazards_with_rules(o, types, read, basic, WalkMode::Grouped)
}

#[derive(Clone, Copy)]
enum WalkMode {
    Grouped,
    #[cfg(test)]
    Explicit,
}

impl WalkMode {
    fn grouped(self) -> bool {
        matches!(self, Self::Grouped)
    }
}

fn hazards_with_rules(
    o: &Ontology,
    types: &[Type],
    read: &Read<'_>,
    basic: &dyn Fn(u32) -> Basic,
    mode: WalkMode,
) -> Hazards {
    let (unread, rl) = (read.unread, read.rl);
    let mut found: Vec<Hazard> = Vec::new();
    // Properties connected by inclusions, inverses, equivalences and chains.
    let mut links: Vec<(Term, Term)> = Vec::new();
    // Premise terms -> conclusion terms, per axiom.
    let mut edges: Vec<DirectedLink> = Vec::new();
    let expr_terms = |e: ExprId| {
        let mut out = Vec::new();
        terms(o, e, &mut out);
        out
    };
    let mut collect = Collect {
        o,
        found: Vec::new(),
        counted: Vec::new(),
    };
    // What axioms whose left side any individual may be in give every anonymous one
    // unread (`open_axiom`): their right sides' terms, and an enumerated individual.
    let mut open: Vec<Term> = Vec::new();
    let mut open_individual: Option<Term> = None;
    // An individual asserted into an anonymous expression the closure doesn't apply.
    let mut asserted_outside: Option<Hazard> = None;
    let mut asserted_by_expr: HashMap<ExprId, Hazard> = HashMap::new();
    let mut constructs = HashSet::new();
    let mut described = vec![false; o.axioms.len()];
    // Whether such an axiom concludes an existential: anonymous individuals of its own.
    let mut open_generates = false;
    // The terms of expressions individuals are asserted to be in, with an existential.
    let mut asserted: Vec<(Term, Hazard)> = Vec::new();
    for (i, axiom) in o.axioms.iter().enumerate() {
        let (first, first_walked) = (found.len(), collect.found.len());
        match axiom {
            Axiom::SubClassOf(l, r) => {
                open_axiom(
                    o,
                    *l,
                    *r,
                    &mut open,
                    &mut open_individual,
                    &mut open_generates,
                );
                collect.walk(*l, Place::LeftTop);
                collect.walk(*r, Place::Right(None));
                let left = expr_terms(*l);
                if matches!(o.class(*r), ClassExpr::Or(_)) {
                    found.extend(left.iter().map(|&c| Hazard::Union(c)));
                }
                if matches!(o.class(*r), ClassExpr::OneOf(_)) {
                    found.extend(left.iter().map(|&c| Hazard::Enumeration(c)));
                }
                // The right side is read too: `A ⊑ ∀R.B` gives an anonymous `R`-successor
                // of an `A` its `B`.
                let right = expr_terms(*r);
                let premise = left.iter().chain(&right).copied().collect();
                edges.push((premise, right));
            }
            Axiom::EquivalentClasses(classes) => {
                let distinct;
                let classes = match mode {
                    WalkMode::Grouped => {
                        distinct = distinct_operands(classes);
                        distinct.as_slice()
                    }
                    #[cfg(test)]
                    WalkMode::Explicit => classes.as_slice(),
                };
                let all: Vec<Term> = classes.iter().flat_map(|&c| expr_terms(c)).collect();
                let give_open = |rhs| {
                    open_conclusion(o, rhs, &mut open, &mut open_individual, &mut open_generates)
                };
                match mode {
                    WalkMode::Grouped => open_equivalence(
                        classes,
                        |e| open_left(o, e),
                        |e| read_on_right(o, e),
                        give_open,
                    ),
                    #[cfg(test)]
                    WalkMode::Explicit => tests::open_pairs(o, classes, give_open),
                }
                let (mut union, mut enumeration) = (false, false);
                for &c in classes {
                    collect.walk(c, Place::LeftTop);
                    collect.walk(c, Place::Right(None));
                    let hazard: fn(Term) -> Hazard = match o.class(c) {
                        ClassExpr::Or(_)
                            if !std::mem::replace(&mut union, true) || !mode.grouped() =>
                        {
                            Hazard::Union
                        }
                        ClassExpr::OneOf(_)
                            if !std::mem::replace(&mut enumeration, true) || !mode.grouped() =>
                        {
                            Hazard::Enumeration
                        }
                        _ => continue,
                    };
                    found.extend(all.iter().copied().map(hazard));
                }
                edges.push((all.clone(), all));
            }
            Axiom::DisjointUnion(class, parts) => {
                // A named class's term; on `⊤` or `⊥` none, as `⊤ ⊑ A ⊔ B` has none.
                let class = expr_terms(*class);
                found.extend(class.iter().map(|&c| Hazard::Union(c)));
                // A part is a left side of the class, which the TBox reads (a class).
                if parts
                    .iter()
                    .any(|&p| needs_no_term(o, p) && !read_as_top(o, p))
                {
                    open.extend(&class);
                }
                let mut all: Vec<Term> = parts.iter().flat_map(|&c| expr_terms(c)).collect();
                for &p in parts {
                    collect.walk(p, Place::LeftTop);
                    collect.walk(p, Place::Right(None));
                }
                all.extend(class);
                edges.push((all.clone(), all));
            }
            Axiom::SubObjectPropertyOf(chain, sup) => {
                if chain.len() > 1 {
                    found.extend(chain.iter().map(|p| Hazard::Chain(p.named())));
                    found.push(Hazard::Chain(sup.named()));
                }
                for p in chain {
                    links.push((p.named(), sup.named()));
                }
                edges.push((chain.iter().map(|p| p.named()).collect(), vec![sup.named()]));
            }
            Axiom::EquivalentObjectProperties(ps) => {
                let all: Vec<Term> = ps.iter().map(|p| p.named()).collect();
                links.extend(all.windows(2).map(|w| (w[0], w[1])));
                edges.push((all.clone(), all));
            }
            Axiom::InverseObjectProperties(a, b) => {
                links.push((a.named(), b.named()));
                edges.push((vec![a.named(), b.named()], vec![a.named(), b.named()]));
            }
            Axiom::SubDataPropertyOf(a, b) => {
                links.push((*a, *b));
                edges.push((vec![*a], vec![*b]));
            }
            Axiom::EquivalentDataProperties(ps) => {
                links.extend(ps.windows(2).map(|w| (w[0], w[1])));
                edges.push((ps.clone(), ps.clone()));
            }
            // The class is read too, as a subclass axiom's right side is.
            Axiom::ObjectPropertyDomain(p, c) | Axiom::ObjectPropertyRange(p, c) => {
                collect.walk(*c, Place::Right(None));
                let class = expr_terms(*c);
                edges.push((
                    std::iter::once(p.named()).chain(class.clone()).collect(),
                    class,
                ));
            }
            Axiom::DataPropertyDomain(p, c) => {
                collect.walk(*c, Place::Right(None));
                let class = expr_terms(*c);
                edges.push((std::iter::once(*p).chain(class.clone()).collect(), class));
            }
            Axiom::ObjectCharacteristic(Characteristic::Transitive, p) => {
                found.push(Hazard::Transitive(p.named()));
            }
            Axiom::ObjectCharacteristic(
                Characteristic::Functional | Characteristic::InverseFunctional,
                p,
            ) => found.push(Hazard::Functional(p.named())),
            Axiom::FunctionalDataProperty(p) => found.push(Hazard::Functional(*p)),
            Axiom::HasKey(class, ops, dps) => {
                found.extend(expr_terms(*class).into_iter().map(Hazard::Key));
                found.extend(ops.iter().map(|p| Hazard::Key(p.named())));
                found.extend(dps.iter().map(|&p| Hazard::Key(p)));
            }
            Axiom::ClassAssertion(c, _) if !matches!(o.class(*c), ClassExpr::Class(_)) => {
                // OWL 2 QL asserts named classes only (OWL 2 Profiles §3.2.5), and the
                // rewriting answers a class through its named subclasses: where the
                // closure's rules don't apply the expression, any read may miss what it
                // entails, a contradiction included. Named by the expression's least term by
                // value ([`Ontology::least`]), which neither a change of its members alone nor
                // the load order changes; the least such axiom's is the global one.
                if !(rl && crate::profile::rl_super(o, *c)) {
                    // Chosen once per expression: its members share it. An expression with
                    // no class or property names no individual either: which member the
                    // schema read keeps follows the load order.
                    let hazard = *asserted_by_expr.entry(*c).or_insert_with(|| {
                        o.least(expr_terms(*c))
                            .map_or(Hazard::OutsideProfileAnonymous, |t| outside_profile(o, t))
                    });
                    asserted_outside = Some(least_hazard(o, asserted_outside, hazard));
                    constructs.insert(hazard);
                }
                let mut roles = Vec::new();
                existential_roles(o, *c, &mut roles);
                // The anonymous individuals it makes are in its fillers' classes too, named by
                // its least role by value.
                if let Some(role) = o.least(roles.iter().copied()) {
                    let h = Hazard::Asserted(role);
                    asserted.extend(expr_terms(*c).into_iter().map(|t| (t, h)));
                }
                found.extend(roles.into_iter().map(Hazard::Asserted));
                collect.walk(*c, Place::Right(None));
            }
            _ => {}
        }
        let hazards = found[first..].iter().chain(&collect.found[first_walked..]);
        let qualified_left = hazards
            .clone()
            .any(|h| matches!(h, Hazard::LeftExistential(_)));
        constructs
            .extend(hazards.filter(|h| !qualified_left || !matches!(h, Hazard::LeftClass(_))));
        described[i] = found.len() != first || collect.found.len() != first_walked;
    }
    found.extend(collect.found);
    // The ledger: a conclusion the TBox doesn't read leaves the anonymous individuals of
    // its existentials untyped. Each is seeded like an asserted one: its role, and its
    // filler's terms.
    let mut untyped: Vec<(Term, Hazard)> = Vec::new();
    for &(e, positive) in unread {
        let (mut roles, mut fillers) = (Vec::new(), Vec::new());
        generated(o, e, positive, &mut roles, Some(&mut fillers));
        if let Some(role) = o.least(roles.iter().copied()) {
            let h = Hazard::Untyped(role);
            untyped.extend(fillers.into_iter().map(|t| (t, h)));
        }
        found.extend(roles.into_iter().map(Hazard::Untyped));
    }

    // Each term's least hazard by value ([`hazard_key`]): the same in every load order.
    let mut by_term: HashMap<Term, Hazard> = HashMap::new();
    // The hazards that can equate individuals, apart: a term may have several hazards,
    // and one of those must not hide behind another.
    let mut equating: HashMap<Term, Hazard> = HashMap::new();
    // (The walk finds hazards on terms; [`Hazard::Equating`] is only ever global.)
    for (t, h) in found.iter().filter_map(|&h| Some((h.term()?, h))) {
        keep_least(o, &mut by_term, t, h);
        if h.equates() {
            keep_least(o, &mut equating, t, h);
        }
    }
    // A counted filler's terms equate as its property does (kept apart,
    // they reached the walk below anyway through the filler's own hazards).
    for (t, h) in collect.counted {
        keep_least(o, &mut equating, t, h);
    }
    // Connected properties (union-find over the links).
    let mut parent: HashMap<Term, Term> = HashMap::new();
    fn find(parent: &mut HashMap<Term, Term>, t: Term) -> Term {
        let mut root = t;
        while let Some(&next) = parent.get(&root) {
            root = next;
        }
        let mut current = t;
        while current != root {
            current = parent.insert(current, root).expect("path to root");
        }
        root
    }
    for &(a, b) in &links {
        let (ra, rb) = (find(&mut parent, a), find(&mut parent, b));
        if ra != rb {
            parent.insert(ra, rb);
        }
    }
    let mut components: HashMap<Term, Component> = HashMap::new();
    let mut properties: Vec<Term> = links.iter().flat_map(|&(a, b)| [a, b]).collect();
    properties.extend(types.iter().map(|t| t.role.named()));
    nrese_exec::sort::sort_dedup_ids(&mut properties);
    // Each kind of reason a component has is its members' least by value.
    for &p in &properties {
        let root = find(&mut parent, p);
        let component = components.entry(root).or_default();
        component.terms.push(p);
        component.hazard = least_of(o, component.hazard, by_term.get(&p).copied());
        component.equating = least_of(o, component.equating, equating.get(&p).copied());
    }

    // Where the hazards meet anonymous individuals: their terms.
    let mut start: Vec<(Term, Hazard)> = Vec::new();
    // The least equating hazard a type meets: global.
    let mut global: Option<Hazard> = None;
    for ty in types {
        let component = components
            .get_mut(&find(&mut parent, ty.role.named()))
            .expect("all type roles are indexed");
        let classes: Vec<Term> = ty
            .concepts
            .iter()
            .filter_map(|&id| match basic(id) {
                Basic::Class(c) => Some(c),
                _ => None,
            })
            .collect();
        let least_on = |map: &HashMap<Term, Hazard>| {
            (classes.iter()).fold(None, |least, t| least_of(o, least, map.get(t).copied()))
        };
        global = least_of(
            o,
            global,
            component.equating.or_else(|| least_on(&equating)),
        );
        let hazard = component.hazard.or_else(|| least_on(&by_term));
        if let Some(h) = hazard {
            component.offer(o, &mut start, h, mode);
            start.extend(classes.iter().map(|&c| (c, h)));
        }
    }
    // Existentials asserted of individuals, or in a right side the TBox doesn't read, make
    // anonymous individuals of their own.
    for &h in &found {
        if let Hazard::Asserted(p) | Hazard::Untyped(p) = h {
            if let Some(component) = components.get_mut(&find(&mut parent, p)) {
                component.offer(o, &mut start, h, mode);
            } else {
                start.push((p, h));
            }
        }
    }
    // Each component's members, once, with the least hazard offered it.
    for component in components.values() {
        if let Some(h) = component.offered {
            start.extend(component.terms.iter().map(|&t| (t, h)));
        }
    }
    start.extend(asserted);
    start.extend(untyped);
    // Axioms outside the closure's profile that no other hazard covers (I24c): seeded after
    // the walk below, along their own edges.
    let mut outside: Vec<(Term, Hazard, usize)> = Vec::new();
    // An uncovered axiom that equates named individuals: global, unless another hazard
    // already is (that one's reason is the more specific).
    let mut outside_global: Option<Hazard> = None;
    // Taken only where an axiom is outside: a schema without one pays nothing for it.
    let mut equating_properties = None;
    // Read whole, the rewriting answers an axiom; in the closure's profile, its rules do.
    for &i in read.partial {
        let axiom = &o.axioms[i];
        let concluded = match mode {
            WalkMode::Grouped => (!crate::profile::covered(o, axiom, rl))
                .then(|| crate::profile::concluded_terms(o, axiom, rl)),
            #[cfg(test)]
            WalkMode::Explicit => crate::profile::pair_list_conclusions(o, axiom, rl),
        };
        let Some(concluded) = concluded else { continue };
        let equating =
            equating_properties.get_or_insert_with(|| crate::profile::equating_properties(o));
        let equality = crate::profile::concludes_equality(o, axiom, equating);
        // Named by its least concluded term by value ([`Ontology::least`]). A conclusion that
        // equates may name no term of its own (`∀R.{a}`, `C ⊑ {a}`): its hazard is global,
        // named by the least term of the axiom ([`crate::profile::label`]).
        let name = match o.least(concluded.iter().copied()) {
            Some(t) => Some(t),
            None if equality => crate::profile::label(o, axiom),
            None => None,
        };
        // An equating axiom is global whether or not a term names it: a global hazard
        // reaches every term. It is [`Hazard::Equating`] whichever term would name it, so no
        // first by id picks among several; and `Equating` is the cautious reading: the reader
        // takes every predicate, one with no id too, as one whose answers may be missing.
        if equality {
            outside_global = Some(Hazard::Equating);
        }
        let Some(first) = name else {
            if equality {
                constructs.insert(Hazard::Equating);
            }
            continue;
        };
        let h = outside_profile(o, first);
        if !described[i] {
            constructs.insert(h);
        }
        outside.extend(concluded.into_iter().map(|t| (t, h, i)));
    }
    // An axiom whose left side any individual may be in meets every anonymous individual,
    // whether or not it shares a term with the individual's type. Seeded after the others,
    // so a term they reach keeps their reason.
    let anonymous = open_generates
        || types.iter().any(|t| !t.data)
        || found
            .iter()
            .any(|h| matches!(h, Hazard::Asserted(_) | Hazard::Untyped(_)));
    let open: Vec<(Term, Hazard)> = match anonymous {
        true => open.iter().map(|&t| (t, Hazard::OpenLeft(t))).collect(),
        false => Vec::new(),
    };

    // Upward along the axioms. The seeds go by value ([`by_hazard`]), each hazard's walk
    // finished before the next starts, so a term is told by the least hazard that reaches
    // it, whatever the load order; each term is still reached once.
    let mut next = upward_graph(edges, mode);
    let mut affected: HashMap<Term, Hazard> = HashMap::new();
    for seeds in [start, open] {
        for (h, terms) in by_hazard(o, seeds) {
            let mut queue: VecDeque<Term> = VecDeque::new();
            for t in terms {
                if let std::collections::hash_map::Entry::Vacant(e) = affected.entry(t) {
                    e.insert(h);
                    queue.push_back(t);
                }
            }
            while let Some(t) = queue.pop_front() {
                next.visit(t, None, |u| {
                    if let std::collections::hash_map::Entry::Vacant(e) = affected.entry(u) {
                        e.insert(h);
                        queue.push_back(u);
                    }
                });
            }
        }
    }
    // An anonymous individual may be in a term reached unread, and the term's own hazard
    // can equate it with another: any fact may follow, as for the types' terms above. The
    // least such hazard by value.
    if global.is_none() {
        global = (affected.keys()).fold(None, |least, t| {
            least_of(o, least, equating.get(t).copied())
        });
    }
    // An enumeration such an axiom concludes can make every individual one.
    if anonymous && global.is_none() {
        global = open_individual.map(|t| naming(o, t, Hazard::OpenLeft, Hazard::OpenLeftAnonymous));
    }
    if global.is_none() {
        global = outside_global.or(asserted_outside);
    }
    // What named individuals may miss of uncovered axioms' conclusions, along every axiom
    // from premise to conclusion. A seed doesn't follow its own
    // axiom back to its premise, which holds wherever its conclusion is missed. A term
    // reached through another axiom follows every axiom, its seed's included.
    // Built only for seeds to walk from: without an uncovered conclusion, nothing.
    let mut forward = if outside.is_empty() {
        HazardGraph::default()
    } else {
        forward_graph(o, mode)
    };
    // Per term: the axiom whose edges it skips (`Some`), or none (`None`: every edge).
    let mut reached: HashMap<Term, Option<usize>> = HashMap::new();
    // By value as above: each hazard's seeds and walk before the next hazard's. Within a
    // group the seeds' order doesn't change what is reached: a term seeded by two axioms
    // follows every edge whichever came first, and every term reached gets the group's
    // hazard.
    let groups = by_hazard(o, outside.into_iter().map(|(t, h, i)| ((t, i), h)));
    for (h, group) in groups {
        let mut queue: VecDeque<(Term, Hazard, Option<usize>)> = VecDeque::new();
        for (t, i) in group {
            // Seeded by a second axiom: missed with another premise, so every edge.
            let skip = match reached.get(&t) {
                None => Some(i),
                Some(&Some(j)) if j == i => continue,
                Some(_) => None,
            };
            reached.insert(t, skip);
            queue.push_back((t, h, skip));
        }
        while let Some((t, h, skip)) = queue.pop_front() {
            affected.entry(t).or_insert(h);
            forward.visit(t, skip, |u| {
                // Reached through another axiom: every edge from it, once.
                if reached.get(&u) != Some(&None) {
                    reached.insert(u, None);
                    queue.push_back((u, h, None));
                }
            });
        }
    }
    // As for the walk upward: the least equating hazard of a term reached.
    if global.is_none() {
        global = (reached.keys()).fold(None, |least, t| {
            least_of(o, least, equating.get(t).copied())
        });
    }
    Hazards {
        constructs,
        affected,
        global,
    }
}

#[derive(Default)]
struct Component {
    terms: Vec<Term>,
    hazard: Option<Hazard>,
    equating: Option<Hazard>,
    /// The least hazard offered to seed its members, which seeds them once (grouped).
    offered: Option<Hazard>,
}

impl Component {
    /// `hazard` offered to seed every member: grouped, the least offered seeds them once
    /// (after every offer); otherwise each seeds them now.
    fn offer(
        &mut self,
        o: &Ontology,
        start: &mut Vec<(Term, Hazard)>,
        hazard: Hazard,
        mode: WalkMode,
    ) {
        if mode.grouped() {
            self.offered = Some(least_hazard(o, self.offered, hazard));
        } else {
            start.extend(self.terms.iter().map(|&t| (t, hazard)));
        }
    }
}

type DirectedLink = (Vec<Term>, Vec<Term>);

enum DirectedEdges {
    Links(Vec<DirectedLink>),
    DistinctPairs(Vec<DirectedLink>),
}

#[derive(Clone, Copy)]
enum Target {
    Group(usize),
    #[cfg(test)]
    Direct(usize, Term),
}

enum Conclusions {
    Shared(Vec<Term>),
    DistinctPairs(Vec<DirectedLink>),
}

#[derive(Default)]
struct HazardGraph {
    by_term: HashMap<Term, Vec<Target>>,
    groups: Vec<(usize, Option<Conclusions>)>,
}

fn upward_graph(edges: Vec<DirectedLink>, mode: WalkMode) -> HazardGraph {
    let mut graph = HazardGraph::default();
    for (premise, conclusion) in edges {
        graph.add_link(0, premise, conclusion, mode);
    }
    graph
}

fn forward_graph(o: &Ontology, mode: WalkMode) -> HazardGraph {
    let mut graph = HazardGraph::default();
    for (i, axiom) in o.axioms.iter().enumerate() {
        let edges = match mode {
            WalkMode::Grouped => directed_edges(o, axiom),
            #[cfg(test)]
            WalkMode::Explicit => tests::pair_list(o, axiom),
        };
        match edges {
            DirectedEdges::Links(links) => {
                for (premise, conclusion) in links {
                    graph.add_link(i, premise, conclusion, mode);
                }
            }
            DirectedEdges::DistinctPairs(operands) => graph.add_pairs(i, operands),
        }
    }
    graph
}

impl HazardGraph {
    fn add_link(
        &mut self,
        axiom: usize,
        premise: Vec<Term>,
        conclusion: Vec<Term>,
        _mode: WalkMode,
    ) {
        if conclusion.is_empty() {
            return;
        }
        #[cfg(test)]
        if !_mode.grouped() {
            for term in premise {
                self.by_term
                    .entry(term)
                    .or_default()
                    .extend(conclusion.iter().map(|&u| Target::Direct(axiom, u)));
            }
            return;
        }
        let group = self.groups.len();
        for term in premise {
            self.index(term, group);
        }
        self.groups
            .push((axiom, Some(Conclusions::Shared(conclusion))));
    }

    fn add_pairs(&mut self, axiom: usize, operands: Vec<DirectedLink>) {
        if operands.len() < 2 || operands.iter().all(|(_, conclusion)| conclusion.is_empty()) {
            return;
        }
        let group = self.groups.len();
        for (premise, _) in &operands {
            for &term in premise {
                self.index(term, group);
            }
        }
        self.groups
            .push((axiom, Some(Conclusions::DistinctPairs(operands))));
    }

    fn index(&mut self, term: Term, group: usize) {
        let targets = self.by_term.entry(term).or_default();
        if !matches!(targets.last(), Some(Target::Group(last)) if *last == group) {
            targets.push(Target::Group(group));
        }
    }

    fn visit(&mut self, term: Term, skip: Option<usize>, mut reach: impl FnMut(Term)) {
        for &target in self.by_term.get(&term).into_iter().flatten() {
            match target {
                Target::Group(group) => {
                    let (axiom, conclusions) = &mut self.groups[group];
                    if Some(*axiom) == skip {
                        continue;
                    }
                    // The first eligible visit reaches every conclusion. The walk can
                    // then skip this group because reaching the same terms has no effect.
                    match conclusions.take() {
                        Some(Conclusions::Shared(terms)) => terms.into_iter().for_each(&mut reach),
                        Some(Conclusions::DistinctPairs(operands)) => {
                            reach_distinct_pairs(&operands, term, &mut reach);
                        }
                        None => {}
                    }
                }
                #[cfg(test)]
                Target::Direct(axiom, u) if Some(axiom) != skip => reach(u),
                #[cfg(test)]
                Target::Direct(..) => {}
            }
        }
    }
}

/// Reach each conclusion in the order specified by ordered pairs of distinct operands.
/// A pair reads the terms of both operands and concludes the terms of its second operand.
fn reach_distinct_pairs(operands: &[DirectedLink], term: Term, mut reach: impl FnMut(Term)) {
    let Some(((first, _), rest)) = operands.split_first() else {
        return;
    };
    // Give priority to conclusions from pairs whose first operand is first in the axiom.
    let in_first = first.contains(&term);
    for (premise, conclusion) in rest {
        if in_first || premise.contains(&term) {
            conclusion.iter().copied().for_each(&mut reach);
        }
    }
    // If the term is in the first operand, only its conclusions are new. Otherwise
    // the first operand containing the term can reach all operands in order: its own
    // conclusions were already reached above.
    for (_, conclusion) in operands {
        conclusion.iter().copied().for_each(&mut reach);
    }
}

fn distinct_operands(operands: &[ExprId]) -> Vec<ExprId> {
    let mut seen = HashSet::new();
    operands
        .iter()
        .copied()
        .filter(|&e| seen.insert(e))
        .collect()
}

/// An axiom's links from terms it reads to terms it can add positive facts on.
/// Class equivalence and disjointness keep one record per distinct operand.
fn directed_edges(o: &Ontology, axiom: &Axiom) -> DirectedEdges {
    // Premises by every term they read, the conclusion's own included: `A ⊑ ∀R.B`
    // reads `R`, so an `R` edge missed misses a `B`. Conclusions by the terms they
    // can add positive facts on (`profile::positive_terms`: `∀R.D` adds none on
    // `R`).
    let t = |es: &[ExprId]| {
        let mut out = Vec::new();
        for &e in es {
            terms(o, e, &mut out);
        }
        out
    };
    let c = |e: ExprId, positive: bool| {
        let mut out = Vec::new();
        crate::profile::positive_terms(o, e, positive, &mut out);
        out
    };
    let with = |mut premise: Vec<Term>, e: ExprId| {
        premise.extend(t(&[e]));
        premise
    };
    DirectedEdges::Links(match axiom {
        Axiom::SubClassOf(l, r) => vec![(t(&[*l, *r]), c(*r, true))],
        Axiom::EquivalentClasses(v) | Axiom::DisjointClasses(v) => {
            let positive = matches!(axiom, Axiom::EquivalentClasses(_));
            return DirectedEdges::DistinctPairs(
                distinct_operands(v)
                    .into_iter()
                    .map(|e| (t(&[e]), c(e, positive)))
                    .collect(),
            );
        }
        Axiom::DisjointUnion(class, parts) => parts
            .iter()
            .flat_map(|&p| {
                [
                    (t(&[p]), c(*class, true)),
                    (with(t(&[*class]), p), c(p, true)),
                ]
            })
            .collect(),
        Axiom::ObjectPropertyDomain(p, e) | Axiom::ObjectPropertyRange(p, e) => {
            vec![(with(vec![p.named()], *e), c(*e, true))]
        }
        Axiom::DataPropertyDomain(p, e) => vec![(with(vec![*p], *e), c(*e, true))],
        Axiom::SubObjectPropertyOf(chain, sup) => {
            vec![(chain.iter().map(|p| p.named()).collect(), vec![sup.named()])]
        }
        Axiom::EquivalentObjectProperties(ps) => {
            let all: Vec<Term> = ps.iter().map(|p| p.named()).collect();
            vec![(all.clone(), all)]
        }
        Axiom::InverseObjectProperties(a, b) => {
            vec![
                (vec![a.named()], vec![b.named()]),
                (vec![b.named()], vec![a.named()]),
            ]
        }
        Axiom::SubDataPropertyOf(a, b) => vec![(vec![*a], vec![*b])],
        Axiom::EquivalentDataProperties(ps) => vec![(ps.clone(), ps.clone())],
        _ => Vec::new(),
    })
}

/// Visit each right side in the order of its first eligible open inclusion. A left side
/// read as top can only open an unread right side. Among left sides of either kind,
/// the first two suffice because a right side excludes only itself.
fn open_equivalence(
    classes: &[ExprId],
    mut left_kind: impl FnMut(ExprId) -> Option<bool>,
    mut read_on_right: impl FnMut(ExprId) -> bool,
    mut open: impl FnMut(ExprId),
) {
    let mut candidates = [(0, false); 4];
    let mut count = [0; 2];
    let mut len = 0;
    for (i, &left) in classes.iter().enumerate() {
        if let Some(top) = left_kind(left) {
            let count = &mut count[usize::from(top)];
            if *count < 2 {
                candidates[len] = (i, top);
                len += 1;
                *count += 1;
            }
        }
    }
    let mut by_left: [Vec<ExprId>; 4] = Default::default();
    for (i, &right) in classes.iter().enumerate() {
        let mut read = None;
        if let Some(first) = candidates[..len].iter().position(|&(left, top)| {
            left != i && (!top || !*read.get_or_insert_with(|| read_on_right(right)))
        }) {
            by_left[first].push(right);
        }
    }
    by_left.into_iter().flatten().for_each(&mut open);
}

fn open_left(o: &Ontology, e: ExprId) -> Option<bool> {
    needs_no_term(o, e).then(|| read_as_top(o, e))
}

/// For an axiom `l ⊑ r` whose left side any individual may be in with none of its terms,
/// unless the TBox reads it exactly (`l` as `⊤`, `r` whole): `r`'s terms into `terms`, an
/// individual `r` may make every individual equal to into `individual`, and whether `r`
/// has an existential (anonymous individuals the TBox doesn't type) into `generates`.
fn open_axiom(
    o: &Ontology,
    l: ExprId,
    r: ExprId,
    terms_out: &mut Vec<Term>,
    individual: &mut Option<Term>,
    generates: &mut bool,
) {
    if !open_left(o, l).is_some_and(|top| !top || !read_on_right(o, r)) {
        return;
    }
    open_conclusion(o, r, terms_out, individual, generates);
}

fn open_conclusion(
    o: &Ontology,
    r: ExprId,
    terms_out: &mut Vec<Term>,
    individual: &mut Option<Term>,
    generates: &mut bool,
) {
    terms(o, r, terms_out);
    // The least over every such axiom by value, whichever is read first.
    if let Some(x) = enumerated(o, r) {
        *individual = o.least(individual.iter().copied().chain([x]));
    }
    let mut roles = Vec::new();
    existential_roles(o, r, &mut roles);
    *generates |= !roles.is_empty();
}

/// Whether an individual may be in `e` with none of `e`'s classes or properties holding of
/// it: no membership of its classes, no edge of its properties. Conservative: a part that
/// is negative or bounded above may hold without either.
fn needs_no_term(o: &Ontology, e: ExprId) -> bool {
    use crate::walk::Holds::{All, Any, Is};
    crate::walk::holds(e, (), |e, ()| match o.class(e) {
        ClassExpr::Thing
        | ClassExpr::Not(_)
        | ClassExpr::All(..)
        | ClassExpr::Max(..)
        | ClassExpr::DataAll(..)
        | ClassExpr::DataMax(..) => Is(true),
        ClassExpr::Min(n, ..)
        | ClassExpr::Exact(n, ..)
        | ClassExpr::DataMin(n, ..)
        | ClassExpr::DataExact(n, ..) => Is(*n == 0),
        ClassExpr::And(parts) => All(parts, ()),
        ClassExpr::Or(parts) => Any(parts, ()),
        ClassExpr::Nothing
        | ClassExpr::Class(_)
        | ClassExpr::OneOf(_)
        | ClassExpr::Some(..)
        | ClassExpr::HasValue(..)
        | ClassExpr::HasSelf(_)
        | ClassExpr::DataSome(..)
        | ClassExpr::DataHasValue(..) => Is(false),
    })
}

/// Whether the TBox reads left side `e` as `⊤` (`Tbox`'s left sides: `⊤`, `≥ 0 R.C`, and a
/// union with such a part).
fn read_as_top(o: &Ontology, e: ExprId) -> bool {
    use crate::walk::Holds::{Any, Is};
    crate::walk::holds(e, (), |e, ()| match o.class(e) {
        ClassExpr::Thing | ClassExpr::Min(0, ..) => Is(true),
        ClassExpr::Or(parts) => Any(parts, ()),
        _ => Is(false),
    })
}

/// Whether the TBox reads right side `e` whole: no hazard in it, and no union, enumeration
/// or complement outside an existential.
fn read_on_right(o: &Ontology, e: ExprId) -> bool {
    fn plain(o: &Ontology, e: ExprId) -> bool {
        use crate::walk::Holds::{All, Is};
        crate::walk::holds(e, (), |e, ()| match o.class(e) {
            ClassExpr::Or(_) | ClassExpr::OneOf(_) | ClassExpr::Not(_) => Is(false),
            ClassExpr::And(parts) => All(parts, ()),
            _ => Is(true),
        })
    }
    let mut collect = Collect {
        o,
        found: Vec::new(),
        counted: Vec::new(),
    };
    collect.walk(e, Place::Right(None));
    collect.found.is_empty() && plain(o, e)
}

/// An individual of an enumeration in `e` outside an existential, if there is one: the
/// least by value ([`Ontology::least`]), found with a stack of its own (the nesting depth is
/// no call depth).
fn enumerated(o: &Ontology, e: ExprId) -> Option<Term> {
    let mut stack = vec![e];
    let mut found = Vec::new();
    while let Some(e) = stack.pop() {
        match o.class(e) {
            ClassExpr::OneOf(individuals) => found.extend(individuals),
            ClassExpr::And(parts) | ClassExpr::Or(parts) => stack.extend(parts),
            _ => {}
        }
    }
    o.least(found)
}

/// The roles of the existentials (`∃`, `≥ n`) in an expression ([`generated`]).
fn existential_roles(o: &Ontology, e: ExprId, out: &mut Vec<Term>) {
    generated(o, e, true, out, None);
}

/// The existentials concluded by `e` (`positive`) or by its complement: their roles into
/// `roles`, their fillers' terms into `fillers` where given (a caller without them reads
/// no filler's terms: #155's count). Every `≥ 1`-form of the expression's
/// negation normal form is collected, at any depth:
/// - A restriction makes a successor where it reads as `≥ n` for n ≥ 1: `∃R.F`, `≥ n` and
///   `= n` for n ≥ 1, `¬∀R.F` (`∃R.¬F`), `¬≤ n` (`≥ n+1`) and `¬= n` (it may be `≥ n+1`).
///   `∀`, `≤` and `= 0` make none, nor do `¬∃` and `¬≥ n`, which are `∀` and `≤ n−1`.
/// - Its filler is read where it holds of a successor, made or already there: `F` under
///   `∃`, `∀` and `≥`; `¬F` under `¬∃` and `¬∀`; both under `≤` and `=`, which put each
///   successor in `F` or in `¬F` (`≤ 0 R.¬∃S.D` is `∀R.∃S.D`).
/// - Conjunctions and unions are read part by part, complements flip the polarity.
/// - Nothing is inside a class, `⊤`, `⊥`, a nominal, `hasValue` or `hasSelf`: they make no
///   anonymous individual (the `Enumeration`, `Value` and `SelfRestriction` hazards
///   mark them). A data range has no class expression either: datatypes, facets and their
///   combinations make a data value at most.
///
/// Inverses give the named property, its role component. Conservative: it may name a
/// role no individual is made for, never miss one. Under a bound, whose filler is read both
/// ways, each (expression, polarity) is walked once, so nested bounds don't double the walk
/// at each level; elsewhere the walk follows the expression as before and allocates
/// only its stack (#155's count: a set per walk cost 3.9 % of a compile over 1,000 asserted
/// restrictions). When collecting filler terms, scan each expression in those fillers once,
/// in first-visit order.
fn generated(
    o: &Ontology,
    e: ExprId,
    positive: bool,
    roles: &mut Vec<Term>,
    fillers: Option<&mut Vec<Term>>,
) {
    nnf(o, e, positive, false, &mut HashSet::new(), roles, fillers);
}

/// [`generated`]'s walk; `bounded` where it is inside a filler read both ways.
fn nnf(
    o: &Ontology,
    e: ExprId,
    positive: bool,
    bounded: bool,
    seen: &mut HashSet<(ExprId, bool)>,
    roles: &mut Vec<Term>,
    mut fillers: Option<&mut Vec<Term>>,
) {
    use ClassExpr as C;
    // Its own stack, operands from the left (the nesting depth is no call depth).
    let mut stack = vec![(e, positive, bounded)];
    let mut collected = HashSet::new();
    while let Some((e, positive, bounded)) = stack.pop() {
        if bounded && !seen.insert((e, positive)) {
            continue;
        }
        // An object restriction: its role and filler, whether it makes a successor, and
        // whether its filler (`inside`) or the filler's complement (`outside`) holds of one.
        let (p, f, makes, inside, outside) = match (o.class(e), positive) {
            (
                C::Thing
                | C::Nothing
                | C::Class(_)
                | C::OneOf(_)
                | C::HasValue(..)
                | C::HasSelf(_)
                | C::DataHasValue(..),
                _,
            ) => continue,
            (C::And(parts) | C::Or(parts), _) => {
                stack.extend(parts.iter().rev().map(|&part| (part, positive, bounded)));
                continue;
            }
            (C::Not(inner), _) => {
                stack.push((*inner, !positive, bounded));
                continue;
            }
            (C::DataSome(p, _), true)
            | (C::DataAll(p, _), false)
            | (C::DataMax(_, p, _), false)
            | (C::DataExact(_, p, _), false) => {
                roles.push(*p);
                continue;
            }
            (C::DataMin(n, p, _) | C::DataExact(n, p, _), true) => {
                if *n >= 1 {
                    roles.push(*p);
                }
                continue;
            }
            (C::DataSome(..), false)
            | (C::DataAll(..), true)
            | (C::DataMin(..), false)
            | (C::DataMax(..), true) => continue,
            (C::Some(p, f), true) => (p, f, true, true, false),
            (C::Some(p, f), false) => (p, f, false, false, true),
            (C::All(p, f), true) => (p, f, false, true, false),
            (C::All(p, f), false) => (p, f, true, false, true),
            (C::Min(n, p, f), true) => (p, f, *n >= 1, true, false),
            (C::Min(_, p, f), false) | (C::Max(_, p, f), true) => (p, f, false, true, true),
            (C::Max(_, p, f), false) => (p, f, true, true, false),
            (C::Exact(n, p, f), true) => (p, f, *n >= 1, true, true),
            (C::Exact(_, p, f), false) => (p, f, true, true, true),
        };
        if makes {
            roles.push(p.named());
            // All these terms seed the same hazard. An earlier visit already emitted
            // every term of the skipped subtree, including through the other polarity.
            if let Some(fillers) = fillers.as_deref_mut()
                && !collected.contains(f)
            {
                terms_where(o, *f, fillers, |e| collected.insert(e));
            }
        }
        let bounded = bounded || (inside && outside);
        // The filler's complement after the filler itself.
        if outside {
            stack.push((*f, false, bounded));
        }
        if inside {
            stack.push((*f, true, bounded));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ObjProp;

    fn graph_records(graph: &HazardGraph) -> usize {
        let memberships: usize = graph.by_term.values().map(Vec::len).sum();
        memberships
            + graph
                .groups
                .iter()
                .map(|(_, group)| match group {
                    Some(Conclusions::Shared(terms)) => terms.len(),
                    Some(Conclusions::DistinctPairs(operands)) => operands
                        .iter()
                        .map(|(premise, conclusion)| premise.len() + conclusion.len())
                        .sum(),
                    None => 0,
                })
                .sum::<usize>()
    }

    #[test]
    fn equivalence_edges_grow_linearly() {
        let size: Term = 10_000;
        let mut ontology = Ontology::default();
        let axiom = Axiom::EquivalentClasses(
            (0..size)
                .map(|term| ExprId(ontology.classes.intern(ClassExpr::Class(term))))
                .collect(),
        );
        let DirectedEdges::DistinctPairs(records) = directed_edges(&ontology, &axiom) else {
            panic!("class equivalence must retain its ordered operands");
        };
        assert!(
            records.len() <= size as usize,
            "expected at most {size} equivalence edge records, got {}",
            records.len()
        );
        let stored: usize = records.iter().map(|(p, c)| p.len() + c.len()).sum();
        assert!(stored <= 2 * size as usize, "stored {stored} operand terms");
    }

    #[test]
    fn upward_graph_stores_conclusions_once_per_link() {
        let size: Term = 10_000;
        let terms: Vec<_> = (0..size).collect();
        let graph = upward_graph(vec![(terms.clone(), terms)], WalkMode::Grouped);
        let records = graph_records(&graph);
        assert!(
            records <= 2 * size as usize,
            "stored {records} upward records"
        );
    }

    #[test]
    fn open_equivalence_classifies_each_operand_at_most_once_per_side() {
        let size = 10_000;
        let operands: Vec<_> = (0..size).map(ExprId).collect();
        let (mut left, mut right, mut open) = (0, 0, 0);
        open_equivalence(
            &operands,
            |_| {
                left += 1;
                Some(true)
            },
            |_| {
                right += 1;
                false
            },
            |_| open += 1,
        );
        assert!(left <= size, "classified {left} left sides");
        assert!(right <= size, "classified {right} right sides");
        assert_eq!(open, size, "each right side has an eligible left side");
    }

    #[test]
    fn disjointness_and_property_equivalence_store_one_group() {
        let size: Term = 10_000;
        let mut ontology = Ontology::default();
        let negated = (0..size)
            .map(|t| {
                let class = ExprId(ontology.classes.intern(ClassExpr::Class(t)));
                ExprId(ontology.classes.intern(ClassExpr::Not(class)))
            })
            .collect();
        for (axiom, bound) in [
            (Axiom::DisjointClasses(negated), 3 * size),
            (
                Axiom::EquivalentObjectProperties((0..size).map(ObjProp::Named).collect()),
                2 * size,
            ),
            (
                Axiom::EquivalentDataProperties((0..size).collect()),
                2 * size,
            ),
        ] {
            ontology.axioms = vec![axiom];
            let graph = forward_graph(&ontology, WalkMode::Grouped);
            let records = graph_records(&graph);
            assert!(
                records <= bound as usize,
                "stored {records} forward records, bound {bound}"
            );
        }
    }

    #[test]
    fn wide_profile_conclusions_keep_numeric_order() {
        let mut ontology = Ontology::default();
        let mut operands: Vec<_> = (1..=64)
            .map(|i: Term| {
                let term = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                ExprId(ontology.classes.intern(ClassExpr::Class(term)))
            })
            .collect();
        operands.push(ExprId(ontology.classes.intern(ClassExpr::Not(operands[0]))));
        let axiom = Axiom::EquivalentClasses(operands);
        for rl in [false, true] {
            let expected = crate::profile::pair_list_conclusions(&ontology, &axiom, rl).unwrap();
            assert_eq!(expected.len(), 64);
            assert_eq!(
                crate::profile::concluded_terms(&ontology, &axiom, rl),
                expected
            );
        }
    }

    pub(super) fn open_pairs(o: &Ontology, operands: &[ExprId], mut open: impl FnMut(ExprId)) {
        for &left in operands {
            for &right in operands.iter().filter(|&&r| r != left) {
                if needs_no_term(o, left) && (!read_as_top(o, left) || !read_on_right(o, right)) {
                    open(right);
                }
            }
        }
    }

    pub(super) fn pair_list(o: &Ontology, axiom: &Axiom) -> DirectedEdges {
        let (operands, positive) = match axiom {
            Axiom::EquivalentClasses(operands) => (operands, true),
            Axiom::DisjointClasses(operands) => (operands, false),
            _ => return directed_edges(o, axiom),
        };
        DirectedEdges::Links(
            operands
                .iter()
                .flat_map(|&a| {
                    operands
                        .iter()
                        .filter(move |&&b| b != a)
                        .map(move |&b| (a, b))
                })
                .map(|(a, b)| {
                    let (mut premise, mut conclusion) = (Vec::new(), Vec::new());
                    terms(o, a, &mut premise);
                    terms(o, b, &mut premise);
                    crate::profile::positive_terms(o, b, positive, &mut conclusion);
                    (premise, conclusion)
                })
                .collect(),
        )
    }

    #[test]
    fn component_hazards_choose_the_lowest_term() {
        let (p, q, r, s) = (
            ObjProp::Named(10),
            ObjProp::Named(11),
            ObjProp::Named(12),
            ObjProp::Named(13),
        );
        let mut members = vec![q, r, s, p];
        let mut ontology = Ontology::default();
        let types = [Type {
            role: p,
            data: false,
            concepts: Default::default(),
            children: Vec::new(),
        }];
        let unread = Default::default();
        let read = Read {
            unread: &unread,
            partial: &[],
            rl: false,
        };
        let reason = Hazard::Functional(p.named());
        let affected = HashMap::from([p, q, r, s].map(|role| (role.named(), reason)));
        for _ in 0..members.len() {
            members.rotate_left(1);
            ontology.axioms = vec![
                Axiom::ObjectCharacteristic(Characteristic::Functional, q),
                Axiom::EquivalentObjectProperties(members.clone()),
                Axiom::ObjectCharacteristic(Characteristic::Functional, p),
            ];
            for reverse in [false, true] {
                if reverse {
                    ontology.axioms.reverse();
                }
                for _ in 0..8 {
                    let result = hazards(&ontology, &types, &read, &|_| unreachable!());
                    assert_eq!(
                        result.global,
                        Some(reason),
                        "property component global reason"
                    );
                    assert_eq!(
                        result.affected, affected,
                        "property component affected terms"
                    );
                }
            }
        }
    }

    #[test]
    fn equivalence_groups_preserve_hazards_from_ordered_pairs() {
        use Axiom::*;
        let mut ontology = Ontology::default();
        let mut class = |expr| ExprId(ontology.classes.intern(expr));
        let [a, b, c, d, e, f, g] =
            std::array::from_fn(|term| class(ClassExpr::Class(term as Term)));
        let (p, q, r, s) = (
            ObjProp::Named(10),
            ObjProp::Named(11),
            ObjProp::Named(12),
            ObjProp::Named(13),
        );
        let thing = class(ClassExpr::Thing);
        let nothing = class(ClassExpr::Nothing);
        let first = class(ClassExpr::Some(p, thing));
        let shared = class(ClassExpr::Some(q, a));
        let read_only = class(ClassExpr::All(r, a));
        let not_c = class(ClassExpr::Not(c));
        let individual = class(ClassExpr::OneOf(vec![23]));
        let other_individual = class(ClassExpr::OneOf(vec![24]));
        let seed = class(ClassExpr::Or(vec![a, nothing]));
        let other_seed = class(ClassExpr::Or(vec![b, nothing]));
        let (u, v) = (ObjProp::Named(31), ObjProp::Named(32));
        let asserted_u = class(ClassExpr::Some(u, a));
        let asserted_v = class(ClassExpr::Some(v, b));

        // With only the first seed, the walk reaches both p and q (the pair from the
        // first operand to the shared operand reaches q first); the global reason is the
        // least of their equating hazards by value, not the first reached: p (by id here,
        // as no IRIs are read).
        ontology.axioms = vec![
            EquivalentClasses(vec![first, shared, a]),
            SubClassOf(d, seed),
            ObjectCharacteristic(Characteristic::Functional, p),
            ObjectCharacteristic(Characteristic::Functional, q),
        ];
        let unread = Default::default();
        let read = Read {
            unread: &unread,
            partial: &[1],
            rl: false,
        };
        let basic = |_| unreachable!("the test has no anonymous types");
        assert_eq!(
            hazards(&ontology, &[], &read, &basic).global,
            Some(Hazard::Functional(p.named()))
        );

        // Mix overlapping equivalences with all the other forward edge forms.
        // Vary operand and axiom order, and whether the equivalence is itself a seed.
        let mut operands = vec![
            first,
            shared,
            a,
            read_only,
            thing,
            individual,
            not_c,
            other_individual,
            seed,
            other_seed,
        ];
        let types = [Type {
            role: ObjProp::Named(30),
            data: false,
            concepts: Default::default(),
            children: Vec::new(),
        }];
        for _ in 0..operands.len() {
            operands.rotate_left(1);
            ontology.axioms = vec![
                SubClassOf(d, seed),
                EquivalentClasses(operands.clone()),
                EquivalentClasses(vec![a, b, not_c]),
                EquivalentClasses(vec![f, f]),
                EquivalentClasses(vec![e, e, a, g, e]),
                DisjointClasses(vec![c, not_c, f]),
                DisjointUnion(d, vec![e, f]),
                SubClassOf(e, g),
                ObjectPropertyDomain(q, b),
                ObjectPropertyRange(r, c),
                DataPropertyDomain(20, a),
                SubObjectPropertyOf(vec![p, q], r),
                EquivalentObjectProperties(vec![q, s]),
                InverseObjectProperties(r, s),
                SubDataPropertyOf(20, 21),
                EquivalentDataProperties(vec![21, 22]),
                ObjectCharacteristic(Characteristic::Functional, p),
                ObjectCharacteristic(Characteristic::Functional, q),
                // Both assertions seed one component. Its roles carry no competing
                // equality reasons, so the comparison isolates seed deduplication.
                EquivalentObjectProperties(vec![u, v]),
                ClassAssertion(asserted_u, 40),
                ClassAssertion(asserted_v, 41),
                SubClassOf(d, other_seed),
            ];
            for reverse in [false, true] {
                if reverse {
                    ontology.axioms.reverse();
                }
                let last = ontology.axioms.len() - 1;
                let equivalence = if reverse { last - 1 } else { 1 };
                for rl in [false, true] {
                    for partial in [&[0][..], &[equivalence][..], &[0, equivalence, last][..]] {
                        let read = Read {
                            unread: &unread,
                            partial,
                            rl,
                        };
                        let expected = hazards_with_rules(
                            &ontology,
                            &types,
                            &read,
                            &basic,
                            WalkMode::Explicit,
                        );
                        let actual = hazards(&ontology, &types, &read, &basic);
                        assert_eq!(
                            actual.constructs, expected.constructs,
                            "{operands:?} {reverse} {rl} {partial:?}"
                        );
                        assert_eq!(
                            actual.affected, expected.affected,
                            "{operands:?} {reverse} {rl} {partial:?}"
                        );
                        assert_eq!(
                            actual.global, expected.global,
                            "{operands:?} {reverse} {rl} {partial:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn nested_counting_records_filler_terms_once() {
        let depth = 4_000;
        let mut o = Ontology::default();
        let mut expr = ExprId(o.classes.intern(ClassExpr::Class(1)));
        for _ in 0..depth {
            expr = ExprId(o.classes.intern(ClassExpr::Max(1, ObjProp::Named(2), expr)));
        }
        let mut collect = Collect {
            o: &o,
            found: Vec::new(),
            counted: Vec::new(),
        };
        collect.walk(expr, Place::Right(None));
        assert_eq!(
            collect.counted.len(),
            depth,
            "each term occurrence in the outer filler is recorded once"
        );
    }

    // The original walk recorded the terms of every counted filler, even inside another one.
    fn walk_all_counted_fillers(collect: &mut Collect<'_>, expr: ExprId, place: Place) {
        let mut stack = vec![(expr, place, false)];
        while let Some((expr, place, _)) = stack.pop() {
            collect.walk_one(expr, place, false, &mut stack);
        }
    }

    #[test]
    fn nested_counting_preserves_first_hazards() {
        let read = Read {
            unread: &Default::default(),
            partial: &[0],
            rl: false,
        };
        let basic = |id| Basic::Class(Term::from(id));
        for seed in 1..=128_u64 {
            let mut state = seed;
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let mut o = Ontology::default();
            let mut add = |expr| ExprId(o.classes.intern(expr));
            let shared = add(ClassExpr::Class(1));
            let second_only = add(ClassExpr::Class(2));
            let other_side = add(ClassExpr::Class(3));
            let mut nested = add(ClassExpr::Class(4));
            for _ in 0..1 + next() % 48 {
                let role = ObjProp::Named(20 + next() % 5);
                let expr = match next() % 10 {
                    0 => ClassExpr::Exact(1, role, nested),
                    1 => ClassExpr::Max(1, role, nested),
                    2 => ClassExpr::Some(role, nested),
                    3 => ClassExpr::All(role, nested),
                    4 => ClassExpr::And(vec![shared, nested]),
                    5 => ClassExpr::Or(vec![shared, nested]),
                    6 => {
                        let leaf = add(ClassExpr::OneOf(vec![30]));
                        ClassExpr::And(vec![nested.min(leaf), nested.max(leaf)])
                    }
                    7 => {
                        let leaf = add(ClassExpr::HasValue(role, 30));
                        ClassExpr::Or(vec![nested.min(leaf), nested.max(leaf)])
                    }
                    8 => ClassExpr::Not(nested),
                    _ => ClassExpr::Min(0, role, nested),
                };
                nested = add(expr);
            }
            let first_filler = add(ClassExpr::And(vec![shared, nested]));
            let second_filler = add(ClassExpr::And(vec![shared, second_only]));
            let first = add(ClassExpr::Max(1, ObjProp::Named(10), first_filler));
            let second = add(ClassExpr::Exact(1, ObjProp::Named(11), second_filler));
            let counted = add(ClassExpr::And(vec![first, second]));
            o.axioms.push(Axiom::SubClassOf(other_side, counted));

            let mut filler_terms = Vec::new();
            terms(&o, first_filler, &mut filler_terms);
            terms(&o, second_filler, &mut filler_terms);
            for place in [Place::LeftTop, Place::Right(None)] {
                let mut current = Collect {
                    o: &o,
                    found: Vec::new(),
                    counted: Vec::new(),
                };
                let mut original = Collect {
                    o: &o,
                    found: Vec::new(),
                    counted: Vec::new(),
                };
                current.walk(counted, place);
                walk_all_counted_fillers(&mut original, counted, place);
                assert_eq!(current.found, original.found, "seed {seed}");
                assert_eq!(current.counted.len(), filler_terms.len(), "seed {seed}");
                let first_occurrences = |entries: Vec<(Term, Hazard)>| {
                    let mut seen = HashSet::new();
                    entries
                        .into_iter()
                        .filter(|(term, _)| seen.insert(*term))
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    first_occurrences(current.counted),
                    first_occurrences(original.counted),
                    "seed {seed}"
                );
            }

            // Probe each filler with its own anonymous type so the chosen reason is visible.
            for (concept, hazard) in [
                (1, Hazard::Cardinality(10)),
                (2, Hazard::Cardinality(11)),
                (4, Hazard::Cardinality(10)),
            ] {
                let types = [Type {
                    role: ObjProp::Named(40),
                    data: false,
                    concepts: HashSet::from([concept]),
                    children: Vec::new(),
                }];
                let actual = hazards(&o, &types, &read, &basic);
                assert_eq!(actual.global, Some(hazard), "seed {seed}, class {concept}");
            }
        }
    }

    #[test]
    fn generated_fillers_visit_nested_expressions_once() {
        let depth = 4_000_u64;
        let mut o = Ontology::default();
        let terminal = ExprId(o.classes.intern(ClassExpr::Class(0)));
        let (mut some, mut max) = (terminal, terminal);
        for role in 1..=depth {
            let property = ObjProp::Named(role);
            some = ExprId(o.classes.intern(ClassExpr::Some(property, some)));
            max = ExprId(o.classes.intern(ClassExpr::Max(1, property, max)));
        }
        let cases = [
            (
                some,
                (1..=depth).rev().collect::<Vec<_>>(),
                (0..depth).rev().collect::<Vec<_>>(),
            ),
            (max, (1..depth).collect(), (0..depth - 1).collect()),
        ];
        for (expr, expected_roles, expected_fillers) in cases {
            let (mut roles, mut fillers) = (Vec::new(), Vec::new());
            generated(&o, expr, true, &mut roles, Some(&mut fillers));
            assert_eq!(
                fillers.len(),
                expected_fillers.len(),
                "each nested filler expression is visited once"
            );
            assert_eq!(fillers, expected_fillers);
            assert_eq!(roles, expected_roles);
        }
    }
}
