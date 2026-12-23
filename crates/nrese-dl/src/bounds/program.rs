//! The datalog program U1 is: rules over triple patterns, as the store's rule reasoner
//! evaluates them (`nrese-reasoner`'s rule IR has the same shape), each with where it
//! came from and which over-approximation made it.
//!
//! The program is plain data over the source's term ids: no dependency on the reasoner.
//! A caller hands it to an engine by copying atoms one to one ([`Rule::body`],
//! [`Rule::head`]), or as Notation3 text ([`Program::to_n3`]), the store's user-rule
//! language.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use nrese_owl::{Axiom, ClassExpr, EntityKind, NormalisedData, ObjProp, ReadView, Term};

/// A position of an atom: a rule variable (numbered densely from 0) or a term id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Slot {
    Var(u8),
    Const(Term),
}

/// A triple pattern `(subject predicate object)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Atom(pub [Slot; 3]);

impl Atom {
    /// The ground triple, if the atom has no variable.
    pub fn ground(&self) -> Option<[Term; 3]> {
        let mut out = [0; 3];
        for (slot, value) in self.0.iter().zip(&mut out) {
            match slot {
                Slot::Const(t) => *value = *t,
                Slot::Var(_) => return None,
            }
        }
        Some(out)
    }
}

/// What a rule of U1 was compiled from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Origin {
    /// A DL-clause (an index into [`nrese_owl::Normalised::clauses`]).
    Clause(usize),
    /// A role chain or transitivity axiom (the clauses leave chains to automata; U1
    /// materialises the role atoms they entail).
    Chain,
    /// A key (`HasKey`), which the clauses don't cover.
    Key,
    /// The axiomatisation of `owl:Thing` (PAGOdA §2.2: `A(x) → ⊤(x)`, `R(x, y) → ⊤(x), ⊤(y)`).
    Thing,
    /// The axiomatisation of equality (PAGOdA §2, EQ2–EQ4), by OWL 2 RL's rule names so
    /// that the reasoner's equality module replaces the copying rules.
    Equality,
    /// An ABox axiom whose meaning the triples don't state in U1's vocabulary: a complex
    /// class assertion (through its normalised concept), a negative assertion,
    /// `DifferentIndividuals`.
    Assertion,
    /// The class `{a}` of an individual a rule body names, with the fact `a ∈ {a}`.
    Nominal,
    /// The semantics of OWL's built-in vocabulary: `owl:bottomObjectProperty` and
    /// `owl:bottomDataProperty` hold for no pair; differences and negative property
    /// assertions, stated as facts over U1's own predicates, clash with an equality and
    /// with the pair they deny. (The facts carry their assertions as sources.)
    Builtin,
    /// The distinctness and complement conditions of a c-Skolemised at-least atom
    /// (PAGOdA §2.2, footnote 4: `≥ n R.B` as `n` successors, pairwise different).
    Skolem,
}

/// The over-approximations of PAGOdA's datalog strengthening (§5.1) a rule carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Approximations {
    /// A disjunctive head split into a conjunction (Definition 5.1, the second case).
    pub split: bool,
    /// An existential c-Skolemised to constants (Definition 4.7).
    pub skolem: bool,
    /// `⊥` replaced by the clash predicate with no meaning (Definition 5.1, the first case).
    pub bottom: bool,
    /// An at-most restriction strengthened to the equality of all its successors.
    pub at_most: bool,
    /// An at-least restriction over more successors than [`super::Options::max_skolems`],
    /// c-Skolemised to that many constants: a homomorphic image of the full encoding,
    /// so every answer and every clash of it is kept, but a clash-free U1 is no longer a
    /// model of the restriction (the module docs of [`super::upper`]).
    pub collapsed: bool,
    /// Head atoms over data ranges dropped: no rule body reads them, so no class, role
    /// or data property atom is lost.
    pub data: bool,
}

impl Approximations {
    /// Whether the rule is exactly what it was compiled from.
    pub fn exact(&self) -> bool {
        *self == Self::default()
    }
}

/// Where a rule came from: its origin and the ontology's axioms (by index), with the
/// approximations it makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    pub origin: Origin,
    /// Alternative sets of the ontology's axioms (by index), each of which gives the
    /// rule together (as `nrese_owl::Clause::sources`); empty for the axiomatic rules.
    pub sources: Vec<Vec<usize>>,
    pub approximations: Approximations,
}

/// A rule: the body's atoms jointly imply every head atom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// `u1-c{clause}` and the like; OWL 2 RL's names for the equality rules.
    pub name: String,
    pub body: Vec<Atom>,
    /// Pairs of body terms that must be bound to different terms (the reasoner's
    /// `NotEqual` guard, N3's `log:notEqualTo`).
    pub distinct: Vec<(Slot, Slot)>,
    pub head: Vec<Atom>,
    pub provenance: Provenance,
}

impl Rule {
    /// Number of distinct variables (numbered densely from 0).
    pub fn variables(&self) -> usize {
        self.body
            .iter()
            .chain(&self.head)
            .flat_map(|a| a.0)
            .filter_map(|s| match s {
                Slot::Var(v) => Some(usize::from(v) + 1),
                Slot::Const(_) => None,
            })
            .max()
            .unwrap_or(0)
    }
}

/// The terms U1 adds to the source's: fresh classes, Skolem constants, the clash
/// predicate, and the OWL terms it uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Names {
    pub rdf_type: Term,
    pub same_as: Term,
    pub thing: Term,
    /// `(x clash clash)`: a `⊥` clause fired at `x`. Without meaning in U1 (PAGOdA's
    /// `⊥s`); if no clash is derived, the ontology is consistent (Theorem 5.5 (i)).
    pub clash: Term,
    /// The class of each fresh name of the clauses, by its number.
    pub fresh: Vec<Term>,
    /// The Skolem constants, in the order they were made.
    pub skolems: Vec<Term>,
    /// The classes that say a part of a rule body is satisfiable (the exact rewriting of
    /// `project`, against cross products of independent successors).
    pub projections: Vec<Term>,
}

/// The entities of the ontology U1 is over (named only, never U1's own terms).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Signature {
    pub classes: Vec<Term>,
    pub object_properties: Vec<Term>,
    pub data_properties: Vec<Term>,
    pub individuals: Vec<Term>,
}

impl Signature {
    /// The named entities of the ontology and its clauses.
    pub(crate) fn of<A>(
        ontology: &ReadView,
        n: &NormalisedData<A>,
        poll: &mut nrese_owl::Poll<'_>,
    ) -> Result<Self, nrese_exec::Stop> {
        let mut classes = BTreeSet::new();
        let mut roles = BTreeSet::new();
        let mut data = BTreeSet::new();
        let mut individuals = BTreeSet::new();
        if let Some(folded) = ontology.folded_assertions() {
            individuals = poll.collect(folded.individuals())?;
            roles = poll.collect(folded.object_properties())?;
            data = poll.collect(folded.data_properties())?;
        }
        for id in 0..n.classes.len() as u32 {
            match n.classes.get(id) {
                ClassExpr::Class(t) => {
                    classes.insert(*t);
                }
                ClassExpr::OneOf(xs) => individuals.extend(xs.iter().copied()),
                ClassExpr::HasValue(r, a) => {
                    roles.insert(r.named());
                    individuals.insert(*a);
                }
                ClassExpr::Some(r, _)
                | ClassExpr::All(r, _)
                | ClassExpr::HasSelf(r)
                | ClassExpr::Min(_, r, _)
                | ClassExpr::Max(_, r, _)
                | ClassExpr::Exact(_, r, _) => {
                    roles.insert(r.named());
                }
                ClassExpr::DataSome(d, _)
                | ClassExpr::DataAll(d, _)
                | ClassExpr::DataHasValue(d, _)
                | ClassExpr::DataMin(_, d, _)
                | ClassExpr::DataMax(_, d, _)
                | ClassExpr::DataExact(_, d, _) => {
                    data.insert(*d);
                }
                _ => {}
            }
        }
        for axiom in &ontology.axioms {
            let mut role = |ps: &[ObjProp]| roles.extend(ps.iter().map(|p| p.named()));
            match axiom {
                // A disjoint union's named class is among the expressions above.
                Axiom::Declaration(EntityKind::Class, t) => {
                    classes.insert(*t);
                }
                Axiom::Declaration(EntityKind::ObjectProperty, t) => role(&[ObjProp::Named(*t)]),
                Axiom::Declaration(EntityKind::DataProperty, t)
                | Axiom::DataPropertyDomain(t, _)
                | Axiom::DataPropertyRange(t, _)
                | Axiom::FunctionalDataProperty(t) => {
                    data.insert(*t);
                }
                Axiom::Declaration(EntityKind::NamedIndividual, t)
                | Axiom::ClassAssertion(_, t) => {
                    individuals.insert(*t);
                }
                Axiom::SubObjectPropertyOf(chain, sup) => {
                    role(chain);
                    role(&[*sup]);
                }
                Axiom::EquivalentObjectProperties(ps) | Axiom::DisjointObjectProperties(ps) => {
                    role(ps)
                }
                Axiom::InverseObjectProperties(a, b) => role(&[*a, *b]),
                Axiom::ObjectPropertyDomain(r, _)
                | Axiom::ObjectPropertyRange(r, _)
                | Axiom::ObjectCharacteristic(_, r) => role(&[*r]),
                Axiom::HasKey(_, ps, ds) => {
                    role(ps);
                    data.extend(ds.iter().copied());
                }
                Axiom::SubDataPropertyOf(a, b) => data.extend([*a, *b]),
                Axiom::EquivalentDataProperties(ds) | Axiom::DisjointDataProperties(ds) => {
                    data.extend(ds.iter().copied())
                }
                Axiom::ObjectPropertyAssertion(p, a, b)
                | Axiom::NegativeObjectPropertyAssertion(p, a, b) => {
                    role(&[ObjProp::Named(*p)]);
                    individuals.extend([*a, *b]);
                }
                Axiom::DataPropertyAssertion(d, a, _)
                | Axiom::NegativeDataPropertyAssertion(d, a, _) => {
                    data.insert(*d);
                    individuals.insert(*a);
                }
                Axiom::SameIndividual(xs) | Axiom::DifferentIndividuals(xs) => {
                    individuals.extend(xs.iter().copied())
                }
                _ => {}
            }
        }
        Ok(Self {
            classes: poll.collect(classes)?,
            object_properties: poll.collect(roles)?,
            data_properties: poll.collect(data)?,
            individuals: poll.collect(individuals)?,
        })
    }
}

/// Why a data existential's axioms are in [`Program::incomplete`] where U1 invents its value.
pub const INVENTED_VALUE: &str = "a data value the upper bound invents may be fixed by a data \
    range, an equality or exclusion of data values, a cardinality or a key";

/// The upper-bound program U1 (PAGOdA's datalog strengthening `str(K)`, §5.1).
#[derive(Debug, Clone, Default)]
pub struct Program {
    pub rules: Vec<Rule>,
    /// Ground atoms the input triples don't state (complex class assertions through
    /// their fresh names, and `owl:Thing` for the ontology's individuals), with where
    /// each came from.
    pub facts: Vec<([Term; 3], Provenance)>,
    pub names: Names,
    pub signature: Signature,
    /// Axioms (by index) U1 doesn't cover, and why. Empty means that U1 contains every
    /// certain answer (if the ontology is consistent).
    pub incomplete: Vec<(usize, &'static str)>,
    /// Clauses (by index into [`nrese_owl::Normalised::clauses`]) whose datatype
    /// conditions U1 doesn't check, and why: U1 has no theory of data ranges, so a
    /// contradiction they hold derives no clash. Only [`Program::proves_consistency`]
    /// depends on this. The answers U1 misses where a dropped head fixes a value U1 invents
    /// are covered by the clause that invents it: its axioms are in [`Program::incomplete`].
    /// With a property whose value the body reads, if it does: without one it says nothing.
    pub unchecked: Vec<(usize, &'static str, Option<Term>)>,
    /// Whether the reader left part of the source out (a fatal diagnostic), or read a name
    /// of two kinds as one (`Diagnostic::joins_kinds`): U1 is of what was read, so it proves
    /// nothing about the source's consistency.
    pub left_out: bool,
    /// Whether the exact engines' proofs hold beside values outside the datatype map
    /// ([`crate::datatypes::Ranges::leave_room`]).
    pub leaves_room: bool,
    /// U1's own terms, for [`Program::is_internal`].
    internal: HashSet<Term>,
    /// [`Program::compared_predicates`], read once the rules are complete.
    compared: HashSet<Term>,
    /// [`Program::range_tested`], read once the rules are complete.
    pub(crate) range_tested: HashSet<Term>,
}

/// A program that has no Notation3 form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// A rule or fact names a blank node, which N3 reads as a variable.
    BlankNode { rule: String },
    /// A rule or fact names one of U1's own terms as it is (`crate::internal`), which is
    /// no IRI: the caller's `term` writes each as an IRI its data doesn't hold.
    OwnTerm { rule: String },
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BlankNode { rule } => write!(f, "{rule} names a blank node"),
            Self::OwnTerm { rule } => write!(f, "{rule} names one of U1's own terms unwritten"),
        }
    }
}

impl std::error::Error for RenderError {}

impl Program {
    pub(crate) fn new(names: Names, signature: Signature) -> Self {
        let mut internal: HashSet<Term> = names.fresh.iter().copied().collect();
        internal.insert(names.clash);
        Self {
            names,
            signature,
            internal,
            ..Self::default()
        }
    }

    pub(crate) fn add_internal(&mut self, id: Term) {
        self.internal.insert(id);
    }

    pub(crate) fn add_projection(&mut self, id: Term) {
        self.names.projections.push(id);
        self.internal.insert(id);
    }

    pub(crate) fn add_skolem(&mut self, id: Term) {
        self.names.skolems.push(id);
        self.internal.insert(id);
    }

    /// Whether `term` is one of U1's own (a fresh class, a Skolem constant, a projection,
    /// the clash predicate): facts over it are U1's machinery, never answers.
    pub fn is_internal(&self, term: Term) -> bool {
        self.internal.contains(&term)
    }

    /// The predicates whose object values the rules compare by term: in a rule body, with
    /// a constant object or an object variable another atom reads (a key's values, a
    /// negative assertion's, a `hasValue`'s), and every predicate whose object a rule
    /// carries into a compared one's (a subproperty's values are its super-property's, so a
    /// key on the one compares the values written on the other). Other objects are only
    /// carried, never compared. The equality rules' atoms with a variable predicate join
    /// only over `owl:sameAs`, which no literal has in U1.
    pub fn compared_predicates(&self) -> &HashSet<Term> {
        &self.compared
    }

    /// The predicates whose object values a range of every value of the map tests (it holds
    /// each of them, a value outside the map it doesn't), with every predicate whose object a
    /// rule carries into one of them. U1 drops the test: its consistency proof stands only
    /// while none of their objects is a literal outside the map or ill-typed, which the caller
    /// checks over U1's closure (`Bounds::new`) or its input (the store).
    pub fn range_tested(&self) -> &HashSet<Term> {
        &self.range_tested
    }

    /// The predicates a rule head gives an object variable no body atom's object binds: a
    /// value from a subject or a class membership, not one a predicate carries.
    pub(crate) fn untracked_objects(&self) -> HashSet<Term> {
        let mut out = HashSet::new();
        for rule in &self.rules {
            for head in &rule.head {
                let [_, Slot::Const(d), value @ Slot::Var(_)] = head.0 else {
                    continue;
                };
                let carried = (rule.body.iter())
                    .any(|from| matches!(from.0, [_, Slot::Const(_), o] if o == value));
                if !carried {
                    out.insert(d);
                }
            }
        }
        out
    }

    /// How the rules, which must be complete, move object values between predicates: per
    /// predicate `d`, the predicates `e` whose object a rule moves into `d`'s object
    /// (`x e y → x d y`, a subproperty's values its super-property's); and the predicates a
    /// rule moves an object out of an object position from (`x e y → y r x`, inverses the
    /// reader accepts on data properties outside OWL 2 DL, or into a variable predicate).
    pub(crate) fn value_flows(&self) -> (HashMap<Term, Vec<Term>>, HashSet<Term>) {
        let mut into: HashMap<Term, Vec<Term>> = HashMap::new();
        let mut escapes = HashSet::new();
        for rule in &self.rules {
            for from in &rule.body {
                let [_, Slot::Const(e), value @ Slot::Var(_)] = from.0 else {
                    continue;
                };
                for to in rule.head.iter().filter(|to| to.0.contains(&value)) {
                    match to.0 {
                        [s, Slot::Const(d), _] if s != value => {
                            if d != e {
                                into.entry(d).or_default().push(e);
                            }
                        }
                        _ => {
                            escapes.insert(e);
                        }
                    }
                }
            }
        }
        (into, escapes)
    }

    /// Reads [`Program::compared_predicates`] from the rules, which must be complete: the
    /// predicates a rule body compares, then every predicate whose values `into`
    /// ([`Program::value_flows`]) moves into one of them.
    pub(crate) fn find_compared(&mut self, into: &HashMap<Term, Vec<Term>>) {
        let mut compared = HashSet::new();
        for rule in &self.rules {
            for (i, atom) in rule.body.iter().enumerate() {
                let [_, Slot::Const(p), object] = atom.0 else {
                    continue;
                };
                let read = match object {
                    Slot::Const(_) => true,
                    Slot::Var(_) => {
                        atom.0[..2].contains(&object)
                            || (rule.body.iter().enumerate())
                                .any(|(j, other)| j != i && other.0.contains(&object))
                    }
                };
                if read {
                    compared.insert(p);
                }
            }
        }
        // A value a rule carries into a compared predicate's object is compared there, so the
        // predicate it came from is compared too.
        close_over(&mut compared, into);
        self.compared = compared;
    }
}

#[cfg(test)]
thread_local! {
    /// The edges [`close_over`] followed on this thread: what a test bounds its work by.
    pub(crate) static CLOSE_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `set` with every predicate whose values `into` ([`Program::value_flows`]) moves into one
/// of its members, directly or through others: one worklist, each edge followed once, so the
/// cost is the edges', whatever order the rules come in.
pub(crate) fn close_over(set: &mut HashSet<Term>, into: &HashMap<Term, Vec<Term>>) {
    let mut todo: Vec<Term> = set.iter().copied().collect();
    while let Some(d) = todo.pop() {
        for &e in into.get(&d).into_iter().flatten() {
            #[cfg(test)]
            CLOSE_STEPS.with(|steps| steps.set(steps.get() + 1));
            if set.insert(e) {
                todo.push(e);
            }
        }
    }
}

impl Program {
    /// Whether a clash-free U1 proves the ontology consistent (PAGOdA, Theorem 5.5 (i)):
    /// U1 covers every axiom but for the values it invents ([`INVENTED_VALUE`]), checks
    /// every clause's `⊥`, and nothing was left out.
    /// U1 holds a statement of a property only where `holds` says so: a model needs no other.
    pub fn proves_consistency(&self, holds: impl Fn(Term) -> bool) -> bool {
        // An invented value removes no atom, and what could fix it is in `unchecked`.
        let invented = |&(_, why): &(usize, &str)| why == INVENTED_VALUE;
        let vacuous = |&(.., read): &(usize, &str, Option<Term>)| read.is_some_and(|p| !holds(p));
        self.incomplete.iter().all(invented) && self.unchecked.iter().all(vacuous) && !self.left_out
    }

    /// Notation3, the store's user-rule language: one `{ body } => { head } .` per rule,
    /// a comment with its provenance before it, and the facts as triples. `term` gives a
    /// term's N-Triples form (`<iri>`, `"lexical"^^<datatype>`); U1's own terms
    /// ([`Program::is_internal`]) have no IRI, so `term` names each with an IRI the data
    /// the text is run over doesn't hold ([`RenderError::OwnTerm`] if not). The reasoner names N3
    /// rules by position, so its equality module doesn't replace the copying rules here:
    /// the closure is the same, only slower.
    pub fn to_n3(&self, term: &dyn Fn(Term) -> String) -> Result<String, RenderError> {
        let mut out = String::from("# U1, the upper bound (PAGOdA's datalog strengthening)\n");
        let blank = |text: &str| text.starts_with("_:");
        let slot = |s: &Slot, rule: &str| -> Result<String, RenderError> {
            match s {
                Slot::Var(v) => Ok(format!("?v{v}")),
                Slot::Const(t) => {
                    let text = term(*t);
                    if blank(&text) {
                        return Err(RenderError::BlankNode {
                            rule: rule.to_owned(),
                        });
                    }
                    let own = text.strip_prefix('<').is_some_and(crate::internal::is_made);
                    if own {
                        return Err(RenderError::OwnTerm {
                            rule: rule.to_owned(),
                        });
                    }
                    Ok(text)
                }
            }
        };
        let atoms = |atoms: &[Atom], rule: &str| -> Result<String, RenderError> {
            let mut parts = Vec::with_capacity(atoms.len());
            for a in atoms {
                let [s, p, o] = &a.0;
                parts.push(format!(
                    "{} {} {}",
                    slot(s, rule)?,
                    slot(p, rule)?,
                    slot(o, rule)?
                ));
            }
            Ok(parts.join(" . "))
        };
        for rule in &self.rules {
            let p = &rule.provenance;
            let _ = writeln!(
                out,
                "# {} {:?} sources {:?} {:?}",
                rule.name, p.origin, p.sources, p.approximations
            );
            let mut body = atoms(&rule.body, &rule.name)?;
            for (a, b) in &rule.distinct {
                let _ = write!(
                    body,
                    " . {} <http://www.w3.org/2000/10/swap/log#notEqualTo> {}",
                    slot(a, &rule.name)?,
                    slot(b, &rule.name)?
                );
            }
            let _ = writeln!(
                out,
                "{{ {body} }} => {{ {} }} .",
                atoms(&rule.head, &rule.name)?
            );
        }
        for (fact, provenance) in &self.facts {
            let rule = format!("fact {:?}", provenance.sources);
            let _ = writeln!(
                out,
                "{} {} {} .",
                slot(&Slot::Const(fact[0]), &rule)?,
                slot(&Slot::Const(fact[1]), &rule)?,
                slot(&Slot::Const(fact[2]), &rule)?
            );
        }
        Ok(out)
    }
}
