//! The hypertableau's program: `nrese-owl`'s DL-clauses compiled once into HT-clauses over
//! dense ids (Motik, Shearer and Horrocks, JAIR 2009, Definition 5), with a join plan per
//! body atom (docs/design/owl2-dl.md §6, "compiled clause triggers").
//!
//! How the clauses map onto HT-clauses:
//! - variables: `x` is variable 0, each `y(i)` and `v(i)` the next free one;
//! - data properties are roles whose successors are data values (concrete nodes), data
//!   ranges are concepts of those ([`ConceptName::Range`]), data equalities equalities:
//!   the datatype theory checks the values (`data.rs`);
//! - `Nominal(a, v)` in a body is the nominal guard `O_a(v)` with the assertion `O_a(a)`
//!   (Definition 5); in a head it is the equality `v ≈ a`, resolved to `a`'s node when
//!   the clause fires, which is what the guard construction amounts to;
//! - negative object property assertions over simple properties become the clause
//!   `R(x, y) ∧ O_a(x) ∧ O_b(y) → ⊥`.
//!
//! - negative data property assertions `¬p(a, v)` become `p(x, w) ∧ O_a(x) → ¬{v}(w)`;
//! - keys (DL-safe rules) become [`KeyRule`]s, applied to named individuals (`keys.rs`).
//!
//! What the engine can't take is left out and recorded in [`Program::weakened`]: the
//! axioms the normalisation reports unsupported (but keys and datatype definitions, which
//! the engine reads from the rules and definitions), the axioms the reader couldn't read
//! (its fatal diagnostics), and negative assertions over non-simple properties. Leaving
//! clauses out only weakens the ontology, so "inconsistent" stays a sound answer and
//! "consistent" becomes `unsupported`.

use std::collections::BTreeSet;

use hashbrown::HashMap;

use super::graph::NONE;
use crate::datatypes::Ranges;
use nrese_exec::Stop;
use nrese_owl::{
    Axiom, BodyAtom, Characteristic, Clause, Concept, DataRange, Filler as OwlFiller, HeadAtom,
    Normalised, ObjProp, Ontology, Poll, RangeId, SafeRule, Term, Unsupported, Var,
};

/// A dense concept id.
pub type ConceptId = u32;
/// A dense role (named object property) id.
pub type RoleId = u32;

/// The most variables a clause may have (`x` and the `y`s).
pub const MAX_VARS: usize = 24;

/// The most atoms a clause body may have: a join plan names them by `u8` position.
const MAX_BODY: usize = u8::MAX as usize + 1;

/// What a concept id stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConceptName {
    Clause(Concept),
    /// The nominal guard `O_a` of the individual with this index.
    Guard(u32),
    /// A data range, as a concept of data values.
    Range(RangeId),
}

/// The filler of a number restriction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Filler {
    Top,
    Is(ConceptId),
    Not(ConceptId),
}

/// A role expression: a role or its inverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoleExpr {
    pub role: RoleId,
    pub inverse: bool,
}

/// `≥ n R.F` or `≤ n R.F`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Number {
    pub n: u32,
    pub role: RoleExpr,
    pub filler: Filler,
}

/// A body atom over variable indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Body {
    Concept(ConceptId, u8),
    Role(RoleId, u8, u8),
}

/// A head atom over variable indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Head {
    Concept(ConceptId, u8),
    Role(RoleId, u8, u8),
    /// An at-least restriction (by its index in [`Program::at_least`]) on the variable.
    AtLeast(u32, u8),
    /// An at-most restriction (by its index in [`Program::at_most`]).
    AtMost(u32, u8),
    Equal(u8, u8),
    /// Two data values differ (`DisjointDataProperties`): the datatype theory decides.
    Unequal(u8, u8),
    /// The variable is the individual with this index.
    Nominal(u32, u8),
}

/// An HT-clause.
#[derive(Debug, Clone)]
pub struct HtClause {
    pub body: Vec<Body>,
    pub head: Vec<Head>,
    pub vars: u8,
    /// The index of the DL-clause it came from in [`Normalised::clauses`] (its proof).
    pub source: u32,
    /// The at-most restriction its equalities stand for (an index into
    /// [`Program::annotations`]: the annotation `@x ≤ n R.B` of JAIR 2009, Definition 5),
    /// or `NONE`.
    pub annotation: u32,
}

/// One step of a join plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The atom (all of whose variables are bound) holds.
    Check(u8),
    /// Bind `to` along the role atom's edges from the bound `from`; `forward` says
    /// whether `from` is the atom's first argument.
    Extend {
        atom: u8,
        from: u8,
        to: u8,
        forward: bool,
    },
}

/// The join of a clause triggered by one of its body atoms.
#[derive(Debug, Clone)]
pub struct Plan {
    pub clause: u32,
    pub trigger: u8,
    pub steps: Vec<Step>,
    /// Per step, the head atoms whose variables it binds last: if one of them holds, the
    /// instance is satisfied and the join stops there (for the at-most clauses, this
    /// cuts every binding of two successors to one node).
    pub heads_after: Vec<Vec<u8>>,
}

/// The initial assertions, over individual indexes.
#[derive(Debug, Clone, Default)]
pub struct Assertions {
    pub concepts: Vec<(ConceptId, u32)>,
    pub roles: Vec<(RoleId, u32, u32)>,
    pub same: Vec<(u32, u32)>,
    pub different: Vec<(u32, u32)>,
    /// `(data property, individual, literal)`, the literal by its index in
    /// [`DataProgram::literals`].
    pub data: Vec<(RoleId, u32, u32)>,
}

/// The datatype part of a program (where it has data clauses or assertions).
#[derive(Debug, Clone, Default)]
pub struct DataProgram {
    pub ranges: Ranges,
    /// Per literal of the data assertions (one node each): the concept of its singleton.
    pub literals: Vec<ConceptId>,
    literal_ids: HashMap<Term, u32>,
    /// The filler of an at-most data restriction, as a range concept: its complement's.
    pub complement: HashMap<ConceptId, ConceptId>,
}

/// A key: named individuals in `class` (any, if `None`) that share a named neighbour by
/// each object property and a value by each data property are equal.
#[derive(Debug, Clone)]
pub struct KeyRule {
    /// What both individuals must be: the key's class (a name, or the normalisation's
    /// fresh name of a complex one).
    pub classes: Vec<ConceptId>,
    pub objects: Vec<RoleExpr>,
    pub data: Vec<RoleId>,
    /// Per non-simple property, the names of reaching each named individual along it:
    /// both individuals must have one of them (`SafeRule::reach`).
    pub reach: Vec<Vec<ConceptId>>,
    pub source: u32,
}

/// The compiled program.
#[derive(Debug, Clone, Default)]
pub struct Program {
    pub concepts: Vec<ConceptName>,
    concept_ids: HashMap<ConceptName, ConceptId>,
    pub roles: Vec<Term>,
    role_ids: HashMap<Term, RoleId>,
    pub individuals: Vec<Term>,
    individual_ids: HashMap<Term, u32>,
    pub at_least: Vec<Number>,
    pub at_most: Vec<Number>,
    numbers: HashMap<(bool, Number), u32>,
    /// The at-most restrictions equalities are annotated with (the NI rule's `≤ n R.B`).
    pub annotations: Vec<Number>,
    annotation_ids: HashMap<Number, u32>,
    /// By at-most atom (index into `at_most`): its annotation.
    pub at_most_annotation: Vec<u32>,
    pub clauses: Vec<HtClause>,
    /// Plans by the concept and by the role of their trigger atom; a role's plans whose
    /// first step checks a concept of an end of the edge apart (`keyed`).
    pub by_concept: Vec<Vec<Plan>>,
    pub by_role: Vec<Vec<Plan>>,
    /// A role's keyed plans, and where each is by `(role, concept, end)` (`end`: the
    /// edge's target). An edge looks them up through its ends' labels where those are
    /// fewer than the role's keyed plans (Sequoia's keyed slots, §5.3.2): with a
    /// universal's automaton per axiom, a role has a transition per axiom, and nearly
    /// every one fails its first check.
    pub keyed: Vec<Vec<Plan>>,
    pub keyed_by: HashMap<(RoleId, ConceptId, bool), Vec<u32>>,
    /// Clauses with an empty body: they apply to every node.
    pub everywhere: Vec<u32>,
    pub assertions: Assertions,
    /// What was left out, and why.
    pub weakened: Vec<String>,
    /// Why the clauses' class sizes contradict each other, if they do ([`crate::numbers`]).
    pub refuted: Option<String>,
    /// Whether every clause is simple (Definition 10: no edge towards `x`, no inverse in a
    /// number restriction), so that single blocking is complete.
    pub simple: bool,
    pub nominals: bool,
    /// The datatype part, if the program has data values.
    pub data: Option<Box<DataProgram>>,
    /// By role: whether it is a data property (its successors are data values).
    pub data_roles: Vec<bool>,
    pub keys: Vec<KeyRule>,
    /// By individual: whether it is anonymous (keys don't apply to it).
    pub anonymous: Vec<bool>,
    /// Pairs of concepts no node may have together: `C(x) ∧ D(x) → ⊥` (each pair both
    /// ways; `C` with itself for `C(x) → ⊥`). The ≤-rule skips merges they would refute.
    pub disjoint: hashbrown::HashSet<(ConceptId, ConceptId)>,
}

/// Whether an axiom the normalisation left out for `cause` leaves the engines' answers a
/// lower bound: every cause but datatype definitions, which the datatype theory reads, and
/// keys, which are rules. The one place that decides it; a new cause is decided here.
pub(crate) fn leaves_out(cause: Unsupported) -> bool {
    match cause {
        Unsupported::DatatypeDefinitions | Unsupported::Keys => false,
        Unsupported::UniversalDataProperty
        | Unsupported::UniversalObjectProperty
        | Unsupported::UncountedNegation
        | Unsupported::TooWide
        | Unsupported::IrregularRoleHierarchy
        | Unsupported::RoleAutomatonOutsideRegularClass => true,
    }
}

/// A cause the DL engines left out, as their reports name it: the normalisation's own text,
/// except for an automaton it could not build, named as the engine's (whether the hierarchy
/// is outside OWL 2 DL is the reader's finding, [`Omissions::irregular_hierarchy`]).
pub fn left_out_label(cause: Unsupported) -> &'static str {
    match cause {
        Unsupported::IrregularRoleHierarchy => "a role automaton the engine could not build",
        other => other.as_str(),
    }
}

/// What every program of an ontology leaves out ([`left_out`]): the normalisation's causes
/// that leave answers a lower bound (`leaves_out`), and how many reader diagnostics
/// weren't OWL 2 DL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Omissions {
    /// Each cause once, in the order first met.
    causes: Vec<Unsupported>,
    fatal: usize,
    role_regularity: usize,
    /// Its caller's: why what is found may not hold, names of two kinds read as one.
    pub joined_kinds: Option<String>,
    /// Its caller's: an axiom holds a literal of no value (OWL 2 Structural Specification §5.7),
    /// which nothing here reads where no value is compared with it. The lists stand; that the
    /// ontology has a model doesn't.
    pub ill_typed: bool,
}

impl Omissions {
    /// Nothing left out.
    pub fn is_empty(&self) -> bool {
        self.causes.is_empty() && self.fatal == 0
    }

    /// Whether `cause` is all that is left out: no other cause, no reader diagnostic.
    pub fn only(&self, cause: Unsupported) -> bool {
        self.fatal == 0 && self.causes == [cause]
    }

    /// The normalisation's causes that leave answers a lower bound, each once, in the order
    /// first met.
    pub fn causes(&self) -> &[Unsupported] {
        &self.causes
    }

    /// Whether the reader found the role hierarchy outside OWL 2 DL's global restrictions
    /// (*Structural Specification* §11.2): its `IrregularPropertyHierarchy` diagnostics.
    pub fn irregular_hierarchy(&self) -> bool {
        self.role_regularity > 0
    }

    /// The EL fallback can cover role automata and literal role regularity omissions.
    pub fn only_role_automata_and_regularity(&self) -> bool {
        use Unsupported::{IrregularRoleHierarchy, RoleAutomatonOutsideRegularClass};
        // EL completion needs no regularity.
        self.joined_kinds.is_none()
            && self.fatal == self.role_regularity
            && (self.role_regularity > 0 || !self.causes.is_empty())
            && self
                .causes
                .iter()
                .all(|c| matches!(c, IrregularRoleHierarchy | RoleAutomatonOutsideRegularClass))
    }

    /// What is left out, in words: a line per cause, ordered by its text, then the reader's
    /// diagnostics.
    pub fn messages(&self) -> Vec<String> {
        let reasons: BTreeSet<&str> = self.causes.iter().map(|&c| left_out_label(c)).collect();
        let mut why: Vec<String> = reasons
            .into_iter()
            .map(|reason| format!("axioms left out: {reason}"))
            .collect();
        if self.fatal > 0 {
            why.push(format!(
                "{} reader diagnostics (not OWL 2 DL, left out)",
                self.fatal
            ));
        }
        why
    }
}

/// The axioms any program of `normalised` leaves out, and why: those the normalisation
/// reports unsupported where that leaves answers a lower bound (`leaves_out`), and those
/// the reader couldn't take as OWL 2 DL, a name of two kinds read as one among them
/// (`joins_kinds`, whatever its treatment). Known before any test: with one, no test can show
/// a class satisfiable or a subsumption absent. An undefined datatype isn't one
/// (`denies_model`): a model that needs its values says so itself (`answer_of`).
pub fn left_out(ontology: &Ontology, normalised: &Normalised) -> Omissions {
    left_out_within(ontology, normalised, &mut Poll::unstopped()).expect("never stops")
}

/// [`left_out`], each unsupported axiom and diagnostic a unit of `poll`'s.
pub fn left_out_within(
    ontology: &Ontology,
    normalised: &Normalised,
    poll: &mut Poll<'_>,
) -> Result<Omissions, Stop> {
    let mut causes = Vec::new();
    for &(_, cause) in &normalised.unsupported {
        poll.tick(1)?;
        if leaves_out(cause) && !causes.contains(&cause) {
            causes.push(cause);
        }
    }
    let mut fatal = 0;
    let mut role_regularity = 0;
    for d in &ontology.diagnostics {
        poll.tick(1)?;
        fatal += usize::from(d.denies_model() || d.joins_kinds());
        role_regularity += usize::from(matches!(
            d,
            nrese_owl::Diagnostic::IrregularPropertyHierarchy { .. }
        ));
    }
    Ok(Omissions {
        causes,
        fatal,
        role_regularity,
        joined_kinds: None,
        ill_typed: false,
    })
}

impl Program {
    /// What the program holds, by capacity (an estimate: [`crate::memory`]). O(clauses +
    /// plans).
    pub fn bytes(&self) -> usize {
        use crate::memory::table;
        fn list<T>(v: &Vec<T>) -> usize {
            v.capacity() * size_of::<T>()
        }
        fn plans(v: &Vec<Vec<Plan>>) -> usize {
            list(v)
                + v.iter()
                    .map(|plans| {
                        list(plans)
                            + plans
                                .iter()
                                .map(|p| {
                                    list(&p.steps)
                                        + list(&p.heads_after)
                                        + p.heads_after.iter().map(list).sum::<usize>()
                                })
                                .sum::<usize>()
                    })
                    .sum::<usize>()
        }
        let a = &self.assertions;
        let maps = [
            table(
                self.concept_ids.len(),
                size_of::<(ConceptName, ConceptId)>(),
            ),
            table(self.role_ids.len(), size_of::<(Term, RoleId)>()),
            table(self.individual_ids.len(), size_of::<(Term, u32)>()),
            table(self.numbers.len(), size_of::<((bool, Number), u32)>()),
            table(self.annotation_ids.len(), size_of::<(Number, u32)>()),
            table(
                self.keyed_by.len(),
                size_of::<((RoleId, ConceptId, bool), Vec<u32>)>(),
            ) + self.keyed_by.values().map(list).sum::<usize>(),
            table(self.disjoint.len(), size_of::<(ConceptId, ConceptId)>()),
        ];
        list(&self.concepts)
            + list(&self.roles)
            + list(&self.individuals)
            + list(&self.at_least)
            + list(&self.at_most)
            + list(&self.annotations)
            + list(&self.at_most_annotation)
            + list(&self.clauses)
            + self
                .clauses
                .iter()
                .map(|c| list(&c.body) + list(&c.head))
                .sum::<usize>()
            + plans(&self.by_concept)
            + plans(&self.by_role)
            + plans(&self.keyed)
            + list(&self.everywhere)
            + list(&a.concepts)
            + list(&a.roles)
            + list(&a.same)
            + list(&a.different)
            + list(&a.data)
            + list(&self.data_roles)
            + list(&self.keys)
            + list(&self.anonymous)
            + maps.iter().sum::<usize>()
    }

    /// The program of `normalised` (the normalisation of `ontology`), each clause, fact,
    /// key, individual and plan a unit of `poll`'s
    /// before it is compiled, and so is the work of each stage before them (the left-out
    /// causes, the numbers' refutation, the data ranges' copy and evaluation, the named
    /// individuals): [`nrese_exec::POLL_UNITS`]'s rule. A stop ends it.
    pub fn compile_within(
        ontology: &Ontology,
        normalised: &Normalised,
        poll: &mut Poll<'_>,
    ) -> Result<Self, Stop> {
        let mut p = Program {
            simple: true,
            ..Program::default()
        };
        p.weakened = left_out_within(ontology, normalised, poll)?.messages();
        p.refuted = crate::numbers::refute(ontology, poll)?.map(|r| r.why);
        let facts = &normalised.facts;
        let mut datatype = !facts.data.is_empty() || !facts.not_data.is_empty();
        for c in &normalised.clauses {
            if datatype {
                break;
            }
            poll.tick(1)?;
            datatype = c.flags.datatype;
        }
        if datatype {
            p.data = Some(Box::new(DataProgram {
                ranges: Ranges::new_within(ontology, normalised, poll)?,
                ..DataProgram::default()
            }));
        }
        for (index, clause) in normalised.clauses.iter().enumerate() {
            poll.tick(1)?;
            match p.clause(clause, index as u32) {
                Ok(ht) => p.clauses.push(ht),
                Err(why) => p.weakened.push(format!("clause {index} left out: {why}")),
            }
        }
        p.facts(ontology, normalised, poll)?;
        for rule in &normalised.rules {
            poll.tick(1)?;
            match p.key(rule) {
                Ok(key) => p.keys.push(key),
                Err(why) => p
                    .weakened
                    .push(format!("a key left out (axiom {}): {why}", rule.source)),
            }
        }
        // A key applies to every named individual, those no assertion or clause mentions
        // too (a key of no property left, `owl:topObjectProperty`'s, makes them one: the
        // small-scope case 1267640, 12 October 2026).
        if !p.keys.is_empty() {
            for t in ontology.named_individuals_within(&|_| true, poll)? {
                poll.tick(1)?;
                p.individual(t);
            }
        }
        let mut anonymous = Vec::with_capacity(p.individuals.len());
        for t in &p.individuals {
            poll.tick(1)?;
            anonymous.push(ontology.anonymous.contains(t));
        }
        p.anonymous = anonymous;
        if let Some(data) = &mut p.data {
            data.ranges.finish_within(poll)?;
        }
        grown(&mut p.data_roles, p.roles.len(), poll)?;
        p.plans(poll)?;
        Ok(p)
    }

    /// A data property's role id.
    fn data_role(&mut self, term: Term) -> RoleId {
        let id = self.role(term);
        if self.data_roles.len() <= id as usize {
            self.data_roles.resize(id as usize + 1, false);
        }
        self.data_roles[id as usize] = true;
        id
    }

    fn data(&mut self) -> Result<&mut DataProgram, String> {
        self.data
            .as_deref_mut()
            .ok_or_else(|| "a data atom without data clauses".to_owned())
    }

    /// The concept of the data range `r`.
    fn range_concept(&mut self, r: RangeId) -> ConceptId {
        self.concept(ConceptName::Range(r))
    }

    /// The filler of a data number restriction: `rdfs:Literal` is any value.
    fn data_filler(&mut self, r: RangeId) -> Result<Filler, String> {
        if self.data()?.ranges.is_literal(r) {
            return Ok(Filler::Top);
        }
        Ok(Filler::Is(self.range_concept(r)))
    }

    /// The node index of a literal of the data assertions.
    fn literal(&mut self, term: Term) -> Result<u32, String> {
        if let Some(&id) = self.data()?.literal_ids.get(&term) {
            return Ok(id);
        }
        let one = self.data()?.ranges.intern(DataRange::OneOf(vec![term]));
        let c = self.range_concept(one);
        let data = self.data()?;
        let id = data.literals.len() as u32;
        data.literals.push(c);
        data.literal_ids.insert(term, id);
        Ok(id)
    }

    /// A key rule from the normalisation's DL-safe rule.
    fn key(&mut self, rule: &SafeRule) -> Result<KeyRule, String> {
        let (x, y) = (Var::X, Var::Y(0));
        if rule.head != [HeadAtom::Equal(x, y)] {
            return Err("a DL-safe rule other than a key's".into());
        }
        // Per concept, whether it is asked of x and of y.
        let mut classes: std::collections::BTreeMap<Concept, [bool; 2]> = Default::default();
        let mut objects: std::collections::BTreeMap<Var, [Option<RoleExpr>; 2]> =
            Default::default();
        let mut data: std::collections::BTreeMap<Var, [Option<Term>; 2]> = Default::default();
        let side = |v: Var| -> Result<usize, String> {
            match v {
                Var::X => Ok(0),
                Var::Y(0) => Ok(1),
                _ => Err("a key atom off x and y".into()),
            }
        };
        for atom in &rule.body {
            match *atom {
                BodyAtom::Concept(c, v) => {
                    classes.entry(c).or_default()[side(v)?] = true;
                }
                BodyAtom::Role(r, a, b) => {
                    let (from, to, inverse) = match (a, b) {
                        (Var::Y(i), _) if i > 0 => (b, a, true),
                        _ => (a, b, false),
                    };
                    let role = RoleExpr {
                        role: self.role(r),
                        inverse,
                    };
                    objects.entry(to).or_default()[side(from)?] = Some(role);
                }
                BodyAtom::Data(d, a, v) => {
                    data.entry(v).or_default()[side(a)?] = Some(d);
                }
                BodyAtom::Nominal(..) => return Err("a nominal in a key".into()),
            }
        }
        if classes.values().any(|&sides| sides != [true, true]) {
            return Err("a key's class differs between x and y".into());
        }
        let classes = classes
            .into_keys()
            .map(|c| self.concept(ConceptName::Clause(c)))
            .collect();
        let reach = rule
            .reach
            .iter()
            .map(|group| {
                let mut names: Vec<ConceptId> = group
                    .iter()
                    .map(|&c| self.concept(ConceptName::Clause(c)))
                    .collect();
                // Sorted: `apply_key` looks a member's labels up in it.
                names.sort_unstable();
                names
            })
            .collect();
        let mut key = KeyRule {
            classes,
            objects: Vec::new(),
            data: Vec::new(),
            reach,
            source: rule.source as u32,
        };
        for (_, pair) in objects {
            match pair {
                [Some(a), Some(b)] if a == b => key.objects.push(a),
                _ => return Err("a key's object property differs between x and y".into()),
            }
        }
        for (_, pair) in data {
            match pair {
                [Some(a), Some(b)] if a == b => {
                    let role = self.data_role(a);
                    key.data.push(role);
                }
                _ => return Err("a key's data property differs between x and y".into()),
            }
        }
        Ok(key)
    }

    pub fn concept(&mut self, name: ConceptName) -> ConceptId {
        if let Some(&id) = self.concept_ids.get(&name) {
            return id;
        }
        let id = self.concepts.len() as ConceptId;
        self.concepts.push(name);
        self.concept_ids.insert(name, id);
        id
    }

    /// The id of a concept, if the program has it.
    pub fn find_concept(&self, name: ConceptName) -> Option<ConceptId> {
        self.concept_ids.get(&name).copied()
    }

    fn role(&mut self, term: Term) -> RoleId {
        if let Some(&id) = self.role_ids.get(&term) {
            return id;
        }
        let id = self.roles.len() as RoleId;
        self.roles.push(term);
        self.role_ids.insert(term, id);
        id
    }

    /// The index of an individual (its guard concept is made with it).
    pub fn individual(&mut self, term: Term) -> u32 {
        if let Some(&id) = self.individual_ids.get(&term) {
            return id;
        }
        let id = self.individuals.len() as u32;
        self.individuals.push(term);
        self.individual_ids.insert(term, id);
        id
    }

    pub fn guard(&mut self, individual: u32) -> ConceptId {
        self.concept(ConceptName::Guard(individual))
    }

    fn number(&mut self, at_most: bool, number: Number) -> u32 {
        if let Some(&id) = self.numbers.get(&(at_most, number)) {
            return id;
        }
        let list = if at_most {
            &mut self.at_most
        } else {
            &mut self.at_least
        };
        let id = list.len() as u32;
        list.push(number);
        self.numbers.insert((at_most, number), id);
        id
    }

    /// The annotation id of `number`.
    fn annotation(&mut self, number: Number) -> u32 {
        if let Some(&id) = self.annotation_ids.get(&number) {
            return id;
        }
        let id = self.annotations.len() as u32;
        self.annotations.push(number);
        self.annotation_ids.insert(number, id);
        id
    }

    /// The at-most restriction a clause's equalities between successors spell out: `≤ n
    /// R.B(x)` as `R(x, y₀) ∧ B(y₀) ∧ … ∧ R(x, yₙ) ∧ B(yₙ) → ⋁ yᵢ ≈ yⱼ`; `NONE` if they
    /// don't have that shape.
    fn clause_annotation(&mut self, body: &[Body], head: &[Head]) -> u32 {
        let mut ys: Vec<u8> = Vec::new();
        for h in head {
            if let Head::Equal(a, b) = *h {
                if a == 0 || b == 0 {
                    return NONE;
                }
                ys.extend([a, b]);
            }
        }
        ys.sort_unstable();
        ys.dedup();
        if ys.len() < 2 {
            return NONE;
        }
        let mut shape: Option<(RoleExpr, Vec<ConceptId>)> = None;
        for &y in &ys {
            let roles: Vec<RoleExpr> = body
                .iter()
                .filter_map(|b| match *b {
                    Body::Role(r, 0, v) if v == y => Some(RoleExpr {
                        role: r,
                        inverse: false,
                    }),
                    Body::Role(r, v, 0) if v == y => Some(RoleExpr {
                        role: r,
                        inverse: true,
                    }),
                    _ => None,
                })
                .collect();
            let [role] = roles[..] else {
                return NONE;
            };
            let mut fillers: Vec<ConceptId> = body
                .iter()
                .filter_map(|b| match *b {
                    Body::Concept(c, v) if v == y => Some(c),
                    _ => None,
                })
                .collect();
            fillers.sort_unstable();
            match &shape {
                None => shape = Some((role, fillers)),
                Some(known) if *known == (role, fillers) => {}
                Some(_) => return NONE,
            }
        }
        let Some((role, fillers)) = shape else {
            return NONE;
        };
        let filler = match fillers[..] {
            [] => Filler::Top,
            [c] => Filler::Is(c),
            _ => return NONE,
        };
        self.annotation(Number {
            n: ys.len() as u32 - 1,
            role,
            filler,
        })
    }

    fn role_expr(&mut self, role: ObjProp) -> RoleExpr {
        match role {
            ObjProp::Named(t) => RoleExpr {
                role: self.role(t),
                inverse: false,
            },
            ObjProp::Inverse(t) => RoleExpr {
                role: self.role(t),
                inverse: true,
            },
        }
    }

    fn filler(&mut self, filler: OwlFiller) -> Filler {
        match filler {
            OwlFiller::Top => Filler::Top,
            OwlFiller::Is(c) => Filler::Is(self.concept(ConceptName::Clause(c))),
            OwlFiller::Not(c) => Filler::Not(self.concept(ConceptName::Clause(c))),
        }
    }

    /// One DL-clause as an HT-clause.
    fn clause(&mut self, clause: &Clause, source: u32) -> Result<HtClause, String> {
        if clause.body.len() > MAX_BODY {
            return Err(format!("more than {MAX_BODY} body atoms"));
        }
        let mut vars: Vec<Var> = vec![Var::X];
        let mut body = Vec::new();
        for atom in &clause.body {
            body.push(match atom {
                BodyAtom::Concept(c, v) => {
                    Body::Concept(self.concept(ConceptName::Clause(*c)), var(&mut vars, *v)?)
                }
                BodyAtom::Role(r, a, b) => {
                    let (a, b) = (var(&mut vars, *a)?, var(&mut vars, *b)?);
                    if a != 0 && b != 0 {
                        return Err("an edge between two successors".into());
                    }
                    if b == 0 && a != 0 {
                        self.simple = false;
                    }
                    Body::Role(self.role(*r), a, b)
                }
                BodyAtom::Nominal(t, v) => {
                    self.nominals = true;
                    let i = self.individual(*t);
                    Body::Concept(self.guard(i), var(&mut vars, *v)?)
                }
                BodyAtom::Data(p, a, b) => {
                    self.data()?;
                    let (a, b) = (var(&mut vars, *a)?, var(&mut vars, *b)?);
                    if a != 0 {
                        return Err("a data edge off x".into());
                    }
                    Body::Role(self.data_role(*p), a, b)
                }
            });
        }
        let bound = vars.len();
        // Every successor must hang off x in the body (HT-clause shape).
        for y in 1..bound as u8 {
            let linked = body
                .iter()
                .any(|b| matches!(b, Body::Role(_, a, b) if (*a == y && *b == 0) || (*a == 0 && *b == y)));
            if !linked {
                return Err("a successor not linked to x".into());
            }
        }
        let mut head = Vec::new();
        for atom in &clause.head {
            let h = match atom {
                HeadAtom::Concept(c, v) => {
                    Head::Concept(self.concept(ConceptName::Clause(*c)), var(&mut vars, *v)?)
                }
                HeadAtom::Role(r, a, b) => {
                    let (a, b) = (var(&mut vars, *a)?, var(&mut vars, *b)?);
                    if b == 0 && a != 0 {
                        self.simple = false;
                    }
                    Head::Role(self.role(*r), a, b)
                }
                HeadAtom::AtLeast {
                    n,
                    role,
                    filler,
                    var: v,
                } => {
                    let number = Number {
                        n: *n,
                        role: self.role_expr(*role),
                        filler: self.filler(*filler),
                    };
                    self.simple &= !number.role.inverse;
                    Head::AtLeast(self.number(false, number), var(&mut vars, *v)?)
                }
                HeadAtom::AtMost {
                    n,
                    role,
                    filler,
                    var: v,
                } => {
                    let number = Number {
                        n: *n,
                        role: self.role_expr(*role),
                        filler: self.filler(*filler),
                    };
                    self.simple &= !number.role.inverse;
                    let id = self.number(true, number);
                    if self.at_most_annotation.len() <= id as usize {
                        let annotation = self.annotation(number);
                        self.at_most_annotation.push(annotation);
                    }
                    Head::AtMost(id, var(&mut vars, *v)?)
                }
                HeadAtom::Equal(a, b) => Head::Equal(var(&mut vars, *a)?, var(&mut vars, *b)?),
                HeadAtom::Nominal(t, v) => {
                    self.nominals = true;
                    let i = self.individual(*t);
                    self.guard(i);
                    Head::Nominal(i, var(&mut vars, *v)?)
                }
                HeadAtom::DataAtLeast {
                    n,
                    property,
                    range,
                    var: v,
                } => {
                    let number = Number {
                        n: *n,
                        role: RoleExpr {
                            role: self.data_role(*property),
                            inverse: false,
                        },
                        filler: self.data_filler(*range)?,
                    };
                    Head::AtLeast(self.number(false, number), var(&mut vars, *v)?)
                }
                HeadAtom::DataAtMost {
                    n,
                    property,
                    range,
                    var: v,
                } => {
                    let filler = self.data_filler(*range)?;
                    if let Filler::Is(c) = filler {
                        let not = self.data()?.ranges.intern(DataRange::Not(*range));
                        let not = self.range_concept(not);
                        self.data()?.complement.insert(c, not);
                    }
                    let number = Number {
                        n: *n,
                        role: RoleExpr {
                            role: self.data_role(*property),
                            inverse: false,
                        },
                        filler,
                    };
                    let id = self.number(true, number);
                    if self.at_most_annotation.len() <= id as usize {
                        let annotation = self.annotation(number);
                        self.at_most_annotation.push(annotation);
                    }
                    Head::AtMost(id, var(&mut vars, *v)?)
                }
                HeadAtom::DataIn(r, v) => {
                    self.data()?;
                    Head::Concept(self.range_concept(*r), var(&mut vars, *v)?)
                }
                HeadAtom::DataEqual(a, b) => Head::Equal(var(&mut vars, *a)?, var(&mut vars, *b)?),
                HeadAtom::DataUnequal(a, b) => {
                    self.data()?;
                    Head::Unequal(var(&mut vars, *a)?, var(&mut vars, *b)?)
                }
                HeadAtom::DataRole(p, a, b) => {
                    let (a, b) = (var(&mut vars, *a)?, var(&mut vars, *b)?);
                    Head::Role(self.data_role(*p), a, b)
                }
            };
            head.push(h);
        }
        if vars.len() != bound {
            return Err("a head variable not in the body".into());
        }
        let annotation = self.clause_annotation(&body, &head);
        Ok(HtClause {
            body,
            head,
            vars: bound as u8,
            source,
            annotation,
        })
    }

    /// The assertions, and the clauses for negative assertions, each a unit of `poll`'s.
    fn facts(
        &mut self,
        ontology: &Ontology,
        normalised: &Normalised,
        poll: &mut Poll<'_>,
    ) -> Result<(), Stop> {
        let facts = &normalised.facts;
        for &(c, a, _) in &facts.concepts {
            poll.tick(1)?;
            let (c, a) = (self.concept(ConceptName::Clause(c)), self.individual(a));
            self.assertions.concepts.push((c, a));
        }
        for &(r, a, b, _) in &facts.roles {
            poll.tick(1)?;
            let (r, a, b) = (self.role(r), self.individual(a), self.individual(b));
            self.assertions.roles.push((r, a, b));
        }
        for &(a, b, _) in &facts.same {
            poll.tick(1)?;
            let (a, b) = (self.individual(a), self.individual(b));
            self.assertions.same.push((a, b));
        }
        for &(a, b, _) in &facts.different {
            poll.tick(1)?;
            let (a, b) = (self.individual(a), self.individual(b));
            self.assertions.different.push((a, b));
        }
        for &(p, a, v, _) in &facts.data {
            poll.tick(1)?;
            let (role, a) = (self.data_role(p), self.individual(a));
            match self.literal(v) {
                Ok(l) => self.assertions.data.push((role, a, l)),
                Err(why) => self
                    .weakened
                    .push(format!("a data assertion left out: {why}")),
            }
        }
        for &(p, a, v, source) in &facts.not_data {
            poll.tick(1)?;
            // ¬p(a, v): p(x, w) ∧ O_a(x) → ¬{v}(w).
            let (role, a) = (self.data_role(p), self.individual(a));
            let ga = self.guard(a);
            let Ok(data) = self.data() else { continue };
            let one = data.ranges.intern(DataRange::OneOf(vec![v]));
            let not = data.ranges.intern(DataRange::Not(one));
            let not = self.range_concept(not);
            self.clauses.push(HtClause {
                body: vec![Body::Role(role, 0, 1), Body::Concept(ga, 0)],
                head: vec![Head::Concept(not, 1)],
                vars: 2,
                source: source as u32,
                annotation: NONE,
            });
        }
        let non_simple = non_simple_within(ontology, poll)?;
        for &(r, a, b, source) in &facts.not_roles {
            poll.tick(1)?;
            if non_simple.contains(&r) {
                self.weakened
                    .push("a negative assertion over a non-simple property left out".into());
                continue;
            }
            let (role, a, b) = (self.role(r), self.individual(a), self.individual(b));
            let (ga, gb) = (self.guard(a), self.guard(b));
            self.clauses.push(HtClause {
                body: vec![
                    Body::Role(role, 0, 1),
                    Body::Concept(ga, 0),
                    Body::Concept(gb, 1),
                ],
                head: Vec::new(),
                vars: 2,
                source: source as u32,
                annotation: NONE,
            });
        }
        // Every individual's guard holds at it.
        for i in 0..self.individuals.len() as u32 {
            poll.tick(1)?;
            if let Some(g) = self.find_concept(ConceptName::Guard(i)) {
                self.assertions.concepts.push((g, i));
            }
        }
        Ok(())
    }

    /// The join plans, one per body atom, each clause a unit of `poll`'s.
    fn plans(&mut self, poll: &mut Poll<'_>) -> Result<(), Stop> {
        for clause in &self.clauses {
            poll.tick(1)?;
            if !clause.head.is_empty() {
                continue;
            }
            match clause.body[..] {
                [Body::Concept(a, 0), Body::Concept(b, 0)] => {
                    self.disjoint.insert((a, b));
                    self.disjoint.insert((b, a));
                }
                [Body::Concept(a, 0)] => {
                    self.disjoint.insert((a, a));
                }
                _ => {}
            }
        }
        self.ensure_tables_within(poll)?;
        self.keyed_by.clear();
        for (index, clause) in self.clauses.iter().enumerate() {
            poll.tick(1)?;
            if clause.body.is_empty() {
                self.everywhere.push(index as u32);
                continue;
            }
            for (t, atom) in clause.body.iter().enumerate() {
                let steps = plan(clause, t);
                let heads_after = heads_after(clause, t, &steps);
                let plan = Plan {
                    clause: index as u32,
                    trigger: t as u8,
                    steps,
                    heads_after,
                };
                match *atom {
                    Body::Concept(c, _) => self.by_concept[c as usize].push(plan),
                    Body::Role(r, a, b) => {
                        let key = match plan.steps.first() {
                            Some(&Step::Check(i)) => match clause.body[i as usize] {
                                Body::Concept(c, v) if v == a => Some((r, c, false)),
                                Body::Concept(c, v) if v == b => Some((r, c, true)),
                                _ => None,
                            },
                            _ => None,
                        };
                        match key {
                            Some(key) => {
                                let at = self.keyed[r as usize].len() as u32;
                                self.keyed[r as usize].push(plan);
                                self.keyed_by.entry(key).or_default().push(at);
                            }
                            None => self.by_role[r as usize].push(plan),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The program grows concepts after compiling (a class to test): its plan table too,
    /// each entry a table grows by a unit of `poll`'s.
    pub fn ensure_tables_within(&mut self, poll: &mut Poll<'_>) -> Result<(), Stop> {
        let (concepts, roles) = (self.concepts.len(), self.roles.len());
        grown(&mut self.by_concept, concepts, poll)?;
        grown(&mut self.by_role, roles, poll)?;
        grown(&mut self.keyed, roles, poll)
    }
}

/// `table` at `len` entries, those it gains empty and added a chunk of at most
/// [`nrese_exec::POLL_UNITS`] at a time, each counted before it is added.
fn grown<T: Default>(table: &mut Vec<T>, len: usize, poll: &mut Poll<'_>) -> Result<(), Stop> {
    table.truncate(len);
    while table.len() < len {
        let chunk = (len - table.len()).min(nrese_exec::POLL_UNITS as usize);
        poll.tick(chunk)?;
        table.extend((0..chunk).map(|_| T::default()));
    }
    Ok(())
}

/// The index of the clause variable `v`, added if new.
fn var(vars: &mut Vec<Var>, v: Var) -> Result<u8, String> {
    if let Some(i) = vars.iter().position(|&w| w == v) {
        return Ok(i as u8);
    }
    if vars.len() >= MAX_VARS {
        return Err(format!("more than {MAX_VARS} variables"));
    }
    vars.push(v);
    Ok((vars.len() - 1) as u8)
}

/// For each step of a plan, the head atoms (other than nominal ones) it binds last.
fn heads_after(clause: &HtClause, trigger: usize, steps: &[Step]) -> Vec<Vec<u8>> {
    let mask = |vs: &[u8]| vs.iter().fold(0u32, |m, &v| m | (1 << v));
    let head_vars = |h: &Head| -> Option<u32> {
        Some(match *h {
            Head::Concept(_, v) | Head::AtLeast(_, v) | Head::AtMost(_, v) => mask(&[v]),
            Head::Role(_, a, b) | Head::Equal(a, b) | Head::Unequal(a, b) => mask(&[a, b]),
            Head::Nominal(..) => return None,
        })
    };
    let mut bound = match clause.body[trigger] {
        Body::Concept(_, v) => mask(&[v]),
        Body::Role(_, a, b) => mask(&[a, b]),
    };
    let mut out = Vec::with_capacity(steps.len());
    for step in steps {
        let before = bound;
        if let Step::Extend { to, .. } = *step {
            bound |= 1 << to;
        }
        let ready: Vec<u8> = clause
            .head
            .iter()
            .enumerate()
            .filter_map(|(i, h)| {
                let vars = head_vars(h)?;
                // Only what a `u8` names: this is a prune, and the final head check
                // reads every head.
                let i = u8::try_from(i).ok()?;
                (vars & !bound == 0 && vars & !before != 0).then_some(i)
            })
            .collect();
        out.push(ready);
    }
    out
}

/// The join order for `clause` triggered by its atom `trigger`: checks as soon as their
/// variables are bound, then one edge step at a time out of a bound variable.
fn plan(clause: &HtClause, trigger: usize) -> Vec<Step> {
    let vars = |a: &Body| match *a {
        Body::Concept(_, v) => vec![v],
        Body::Role(_, a, b) => vec![a, b],
    };
    let mut bound: u32 = 0;
    for v in vars(&clause.body[trigger]) {
        bound |= 1 << v;
    }
    let mut done = vec![false; clause.body.len()];
    done[trigger] = true;
    let mut steps = Vec::new();
    loop {
        // Checks first: they only filter.
        let mut progress = false;
        for (i, atom) in clause.body.iter().enumerate() {
            if !done[i] && vars(atom).iter().all(|&v| bound & (1 << v) != 0) {
                steps.push(Step::Check(i as u8));
                done[i] = true;
                progress = true;
            }
        }
        if done.iter().all(|&d| d) {
            return steps;
        }
        if progress {
            continue;
        }
        // An edge out of a bound variable to an unbound one.
        let next = clause
            .body
            .iter()
            .enumerate()
            .find_map(|(i, atom)| match *atom {
                Body::Role(_, a, b) if !done[i] => {
                    let (ba, bb) = (bound & (1 << a) != 0, bound & (1 << b) != 0);
                    if ba && !bb {
                        Some((i, a, b, true))
                    } else if bb && !ba {
                        Some((i, b, a, false))
                    } else {
                        None
                    }
                }
                _ => None,
            });
        let Some((i, from, to, forward)) = next else {
            // Unreachable for HT-clauses (every successor is linked to x).
            return steps;
        };
        steps.push(Step::Extend {
            atom: i as u8,
            from,
            to,
            forward,
        });
        done[i] = true;
        bound |= 1 << to;
    }
}

/// The non-simple object properties of `ontology`: superproperties of chains and
/// transitive properties, up the hierarchy (with inverses read as their property).
pub fn non_simple(ontology: &Ontology) -> BTreeSet<Term> {
    non_simple_within(ontology, &mut Poll::unstopped()).expect("never stops")
}

/// [`non_simple`], each axiom, inclusion and property reached a unit of `poll`'s.
pub fn non_simple_within(ontology: &Ontology, poll: &mut Poll<'_>) -> Result<BTreeSet<Term>, Stop> {
    let mut subs: Vec<(Term, Term)> = Vec::new();
    // `owl:topObjectProperty` is composite (OWL 2 Structural Specification §11.1): a
    // property above it is universal through the hub's chain.
    let mut seeds: Vec<Term> = ontology.builtin.top_object.into_iter().collect();
    for axiom in &ontology.axioms {
        poll.tick(1)?;
        match axiom {
            Axiom::SubObjectPropertyOf(chain, sup) if chain.len() > 1 => seeds.push(sup.named()),
            Axiom::SubObjectPropertyOf(chain, sup) => subs.push((chain[0].named(), sup.named())),
            Axiom::ObjectCharacteristic(Characteristic::Transitive, r) => seeds.push(r.named()),
            Axiom::EquivalentObjectProperties(ps) => {
                for a in ps {
                    for b in ps {
                        poll.tick(1)?;
                        subs.push((a.named(), b.named()));
                    }
                }
            }
            Axiom::InverseObjectProperties(a, b) => {
                subs.push((a.named(), b.named()));
                subs.push((b.named(), a.named()));
            }
            _ => {}
        }
    }
    let mut ups: HashMap<Term, Vec<Term>> = HashMap::new();
    for &(sub, sup) in &subs {
        poll.tick(1)?;
        ups.entry(sub).or_default().push(sup);
    }
    let mut out = BTreeSet::new();
    while let Some(r) = seeds.pop() {
        poll.tick(1)?;
        if out.insert(r) {
            seeds.extend(ups.get(&r).into_iter().flatten());
        }
    }
    Ok(out)
}
