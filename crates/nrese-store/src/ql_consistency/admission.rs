//! Read the canonical ontology one direction at a time and retain its premises.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use nrese_exec::memory::MemoryWatch;
use nrese_exec::stop::ROOM_GRAIN;
use nrese_exec::{Budget, BudgetExceeded};
use nrese_owl::{
    Axiom, Characteristic, ClassExpr, DataRange, Diagnostic, EntityKind, ExprId, FunctionalKeys,
    ObjProp, Ontology, RangeId, Statement, Term,
};
use nrese_xsd::owl::Datatype;
use sha2::{Digest, Sha256};

use super::datatype::{self, QlDatatype};
use super::kept::Heap;
use super::kernel::{
    Clause, Compiled, Concept, Countdown, KeySupports, NameBytes, Role, singleton,
};
use super::witness::{DataAssertion, DataChecks, Premise};
use super::{Cause, Omissions, StoreReading};

const TOP_DATA: &str = "http://www.w3.org/2002/07/owl#topDataProperty";

#[derive(Default)]
pub(super) struct Reading {
    pub premises: Vec<Premise>,
    pub omissions: Omissions,
    pub basis: BTreeSet<StoreReading>,
    pub(super) deferred_assertions: DeferredAssertions,
    pub(super) unstable: BTreeSet<Term>,
    pub(super) data_checks: Option<DataChecks>,
}

#[derive(Debug, Default)]
pub(super) struct DeferredAssertions {
    assertions: BTreeMap<Vec<String>, Vec<Cause>>,
    edges: BTreeMap<Vec<String>, BTreeSet<Role>>,
}

impl Heap for DeferredAssertions {
    fn heap(&self) -> usize {
        self.assertions.heap() + self.edges.heap()
    }
}

impl DeferredAssertions {
    pub(super) fn classify_assertions(
        &self,
        omissions: &mut Omissions,
        compiled: &Compiled,
        supports: &KeySupports,
        stop: &dyn Fn() -> bool,
    ) -> crate::StoreResult<()> {
        if self.assertions.is_empty() {
            return Ok(());
        }
        let schema_denials = supports
            .keys()
            .filter(|key| key.individuals.is_empty())
            .map(|key| key.denial.as_str())
            .collect::<BTreeSet<_>>();
        let clashing_bindings = supports
            .keys()
            .filter(|key| !schema_denials.contains(key.denial.as_str()))
            .map(|key| key.individuals.as_slice())
            .collect::<BTreeSet<_>>();
        let mut countdown = Countdown::new(stop)?;
        for (binding, assertions) in &self.assertions {
            super::check_stop(stop)?;
            // A blank's class assertions share one existential witness. An
            // object assertion can also introduce a clash at either endpoint.
            let negative = assertions.contains(&Cause::OmittedNegative)
                || self
                    .edges
                    .get(binding)
                    .into_iter()
                    .flatten()
                    .map(|role| compiled.constrained_edge(role, &mut countdown))
                    .find(|edge| !matches!(edge, Ok(false)))
                    .transpose()?
                    .is_some()
                || clashing_bindings.contains(binding.as_slice())
                || binding
                    .iter()
                    .any(|name| clashing_bindings.contains(std::slice::from_ref(name)));
            let cause = if negative {
                Cause::OmittedNegative
            } else {
                Cause::OmittedPositive
            };
            omissions.note(cause);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
#[cfg(test)]
pub(super) use tests::{Selected, read};

/// What the assessment admits a k-ary list's expansion and its reference collects by before
/// allocating them: its scratch budget, and the process watch, if there is one.
#[derive(Clone, Copy)]
pub(super) struct Admit<'a> {
    pub(super) scratch: &'a Budget,
    pub(super) room: Option<&'a MemoryWatch>,
}

impl Admit<'_> {
    /// Admits `bytes` about to be allocated: charged to the scratch and released at once,
    /// and from [`ROOM_GRAIN`] up held against the process room read now, which counts what
    /// is already live. A smaller allocation goes on the latest memory sample.
    pub(super) fn admit(self, bytes: usize) -> crate::StoreResult<()> {
        self.scratch.charge(bytes)?;
        self.scratch.release(bytes);
        let Some(watch) = self.room.filter(|_| bytes >= ROOM_GRAIN) else {
            return Ok(());
        };
        let reading = watch.room().ok();
        if reading.is_some_and(|room| u64::try_from(bytes).is_ok_and(|bytes| bytes <= room)) {
            return Ok(());
        }
        let narrow = |bytes: u64| usize::try_from(bytes).unwrap_or(usize::MAX);
        let held = watch.limit().saturating_sub(reading.unwrap_or(0));
        Err(BudgetExceeded {
            limit: narrow(watch.limit()),
            requested: bytes,
            used: narrow(held),
            shared: true,
            unread: reading.is_none(),
            rows: None,
            for_held: false,
        }
        .into())
    }

    /// A figure, or its refusal where checked arithmetic couldn't count it.
    fn counted(self, figure: Option<usize>) -> Result<usize, BudgetExceeded> {
        figure.ok_or_else(|| self.refusal(usize::MAX))
    }

    /// `requested` bytes refused by the scratch's own measure: past counting, or not given.
    fn refusal(self, requested: usize) -> BudgetExceeded {
        BudgetExceeded {
            limit: self.scratch.limit(),
            requested,
            used: self.scratch.used(),
            shared: false,
            unread: false,
            rows: None,
            for_held: false,
        }
    }

    /// `out` grown once by `slots` clauses whose new payload owns `heap` bytes: admitted,
    /// then reserved exactly.
    fn grow(
        self,
        out: &mut Vec<Clause>,
        slots: Option<usize>,
        heap: Option<usize>,
    ) -> crate::StoreResult<()> {
        let slots = self.counted(slots)?;
        let bytes = out.len().checked_add(slots);
        let bytes = bytes.and_then(|n| n.checked_mul(size_of::<Clause>())?.checked_add(heap?));
        let bytes = self.counted(bytes)?;
        self.admit(bytes)?;
        out.try_reserve_exact(slots)
            .map_err(|_| self.refusal(bytes))?;
        Ok(())
    }

    /// The clauses of `premises` by reference, their buffer admitted first.
    pub(super) fn clauses<'p>(
        self,
        premises: impl Iterator<Item = &'p Premise> + Clone,
    ) -> crate::StoreResult<Vec<&'p Clause>> {
        let count = premises.clone().try_fold(0usize, |count, premise| {
            count.checked_add(premise.clauses.len())
        });
        let count = self.counted(count)?;
        let bytes = self.counted(count.checked_mul(size_of::<&Clause>()))?;
        self.admit(bytes)?;
        let mut clauses = Vec::new();
        clauses
            .try_reserve_exact(count)
            .map_err(|_| self.refusal(bytes))?;
        clauses.extend(premises.flat_map(|premise| &premise.clauses));
        Ok(clauses)
    }
}

/// Why the reader left an axiom out: an omission's cause, or the assessment's own error,
/// which no omission handles.
enum Refused {
    Cause(Cause),
    Fatal(crate::StoreError),
}

impl From<Cause> for Refused {
    fn from(cause: Cause) -> Self {
        Self::Cause(cause)
    }
}

impl From<crate::StoreError> for Refused {
    fn from(error: crate::StoreError) -> Self {
        Self::Fatal(error)
    }
}

/// A walk's units counted on `stop`'s ticker ([`nrese_owl::Poll`]), checked at once.
fn ticker(stop: &dyn Fn() -> bool) -> crate::StoreResult<nrese_owl::Poll<'_>> {
    nrese_owl::Poll::new(stop).map_err(|_| crate::StoreError::MaterialisationCancelled)
}

/// One unit of a walk, ticked before it is done.
fn tick(poll: &mut nrese_owl::Poll<'_>) -> crate::StoreResult<()> {
    poll.tick(1)
        .map_err(|_| crate::StoreError::MaterialisationCancelled)
}

/// Each operand of one list read once, polled: one input structure's work.
fn decode<T, D, E: From<crate::StoreError>>(
    stop: &dyn Fn() -> bool,
    operands: &[T],
    mut read: impl FnMut(&T) -> Result<D, E>,
) -> Result<Vec<D>, E> {
    let mut poll = ticker(stop)?;
    let mut decoded = Vec::with_capacity(operands.len());
    for operand in operands {
        tick(&mut poll)?;
        decoded.push(read(operand)?);
    }
    Ok(decoded)
}

struct Reader<'a> {
    ontology: &'a Ontology,
    name: &'a dyn Fn(Term) -> String,
    stop: &'a dyn Fn() -> bool,
    /// The bridge builder's units, read at the countdown's boundary.
    countdown: RefCell<Countdown<'a>>,
    admit: Admit<'a>,
    class_keys: RefCell<FunctionalKeys>,
    definitions: BTreeMap<Term, (usize, RangeId)>,
    invalid_definitions: BTreeSet<Term>,
    declared_datatypes: BTreeSet<Term>,
    readings: BTreeSet<Term>,
    excluded: BTreeSet<usize>,
    disputed: BTreeSet<Term>,
    reading: Reading,
    data: Vec<DataAssertion>,
    selected_data: Vec<SelectedData>,
}

pub(super) struct SelectedData {
    pub(super) axiom: usize,
    pub(super) value: Option<nrese_xsd::owl::Value>,
}

pub(super) struct Prepared {
    pub reading: Reading,
    pub selected_data: Vec<SelectedData>,
    pub data: BTreeMap<String, Vec<DataAssertion>>,
    pub checks: DataChecks,
    undeclared: BTreeSet<Term>,
    disputed: BTreeSet<Term>,
}

impl Prepared {
    pub(super) fn premise(&self, support: BTreeSet<Statement>) -> Premise {
        let terms = || support.iter().flat_map(|statement| statement.triple);
        Premise {
            local: !terms().any(|term| self.undeclared.contains(&term)),
            sound: !terms().any(|term| self.disputed.contains(&term)),
            support,
            clauses: Vec::new(),
            evidence: BTreeSet::new(),
        }
    }
}

pub(super) enum SelectedDelta {
    Data(Term, Term, nrese_xsd::owl::Value),
    Difference,
}

/// Read a touched assertion after the fixed-schema guard has checked its
/// mapping and selected form. Data assertions keep their lexical term for
/// support counting even when two spellings denote the same value.
pub(super) fn selected_delta(
    statement: Statement,
    clause: &Clause,
) -> Option<Option<SelectedDelta>> {
    match clause {
        Clause::ClassAssertion(..) | Clause::ObjectAssertion(..) => Some(None),
        Clause::DataAssertion(_, _, value) => Some(Some(SelectedDelta::Data(
            statement.triple[1],
            statement.triple[2],
            value.clone(),
        ))),
        Clause::Different(..) => Some(Some(SelectedDelta::Difference)),
        _ => None,
    }
}

fn read_axioms<'a>(
    ontology: &'a Ontology,
    name: &'a dyn Fn(Term) -> String,
    stop: &'a dyn Fn() -> bool,
    admit: Admit<'a>,
) -> crate::StoreResult<Reader<'a>> {
    let mut reader = Reader {
        ontology,
        name,
        stop,
        countdown: RefCell::new(Countdown::new(stop)?),
        admit,
        class_keys: RefCell::default(),
        definitions: BTreeMap::new(),
        invalid_definitions: BTreeSet::new(),
        declared_datatypes: BTreeSet::new(),
        excluded: BTreeSet::new(),
        disputed: BTreeSet::new(),
        readings: BTreeSet::new(),
        reading: Reading::default(),
        data: Vec::new(),
        selected_data: Vec::new(),
    };
    for (index, axiom) in ontology.axioms.iter().enumerate() {
        match axiom {
            Axiom::DatatypeDefinition(term, range) => {
                reader.definitions.insert(*term, (index, *range));
            }
            Axiom::Declaration(EntityKind::Datatype, term) => {
                reader.declared_datatypes.insert(*term);
            }
            _ => {}
        }
    }
    for diagnostic in &ontology.diagnostics {
        reader.diagnostic(diagnostic);
    }
    if ontology.diagnostics.contains(&Diagnostic::RepeatedOperand) {
        reader.record_repeated_operands();
    }
    for (index, axiom) in ontology.axioms.iter().enumerate() {
        super::check_stop(stop)?;
        if !reader.excluded.contains(&index) {
            reader.axiom(index, axiom)?;
        }
    }
    Ok(reader)
}

pub(super) fn prepare(
    ontology: &Ontology,
    name: &dyn Fn(Term) -> String,
    stop: &dyn Fn() -> bool,
    admit: Admit<'_>,
) -> crate::StoreResult<Prepared> {
    let Reader {
        mut reading,
        data,
        selected_data,
        readings: undeclared,
        disputed,
        ..
    } = read_axioms(ontology, name, stop, admit)?;
    let checks = DataChecks::new(&reading.premises, stop, admit)?;
    reading.unstable.extend(&undeclared);
    reading.unstable.extend(&disputed);
    let mut by_source = BTreeMap::<_, Vec<_>>::new();
    for fact in data {
        by_source
            .entry(fact.source().to_owned())
            .or_default()
            .push(fact);
    }
    Ok(Prepared {
        reading,
        selected_data,
        data: by_source,
        checks,
        undeclared,
        disputed,
    })
}

impl Reader<'_> {
    fn diagnostic(&mut self, diagnostic: &Diagnostic) {
        use Diagnostic::*;
        let (cause, term) = match *diagnostic {
            UndeclaredProperty { property } => {
                self.readings.insert(property);
                self.reading
                    .basis
                    .insert(StoreReading::UndeclaredProperty(self.label(property)));
                return;
            }
            RepeatedOperand
            | Unused {
                reads_more: false, ..
            } => return,
            TwoKinds { term, .. } => (Cause::TwoKinds, Some(term)),
            NonSimpleProperty {
                property, axiom, ..
            } => {
                self.excluded.insert(axiom);
                (Cause::GlobalRestriction, Some(property))
            }
            GlobalRestriction { term, axiom, .. } => {
                self.excluded.insert(axiom);
                // One diagnosed definition invalidates all uses of its name.
                if let Axiom::DatatypeDefinition(name, _) = self.ontology.axioms[axiom] {
                    self.invalid_definitions.insert(name);
                }
                (Cause::GlobalRestriction, Some(term))
            }
            IrregularPropertyHierarchy { lower, upper } => {
                self.disputed.insert(lower.named());
                (Cause::GlobalRestriction, Some(upper.named()))
            }
            AnonymousIndividual { node, axioms, .. } => {
                self.excluded.extend(axioms.into_iter().flatten());
                (Cause::GlobalRestriction, Some(node))
            }
            // Both occurrences read the same expression. Keep the canonical
            // reading available to witness a contradiction.
            SharedBlankNode { .. } => (Cause::Residue, None),
            Malformed { node, .. } | Unsupported { node, .. } | Unused { node, .. } => {
                (Cause::Residue, Some(node))
            }
            BrokenList { head } => (Cause::Residue, Some(head)),
            Reserved { term } => (Cause::Residue, Some(term)),
            NotOwl {
                triple: [subject, predicate, object],
            } => {
                self.disputed.extend([subject, object]);
                if self.label(predicate) != "http://www.w3.org/1999/02/22-rdf-syntax-ns#type" {
                    self.disputed.insert(predicate);
                }
                (Cause::Residue, None)
            }
            Syntax { .. } | Rule { .. } => (Cause::Residue, None),
        };
        self.reading.omissions.note(cause);
        self.disputed.extend(term);
    }

    fn label(&self, term: Term) -> String {
        (self.name)(term)
    }

    fn record_repeated_operands(&mut self) {
        // The mapper emits these canonical axioms when a disjointness or
        // distinctness form retains just one operand.
        for (axiom, sources) in self.ontology.axioms.iter().zip(&self.ontology.sources) {
            if !matches!(
                axiom,
                Axiom::SubClassOf(..) | Axiom::ClassAssertion(..) | Axiom::EquivalentClasses(..)
            ) {
                continue;
            }
            for source in sources {
                let Some(&triple) = source.triples.first() else {
                    continue;
                };
                let [_, predicate, object] = triple;
                let repeated = match self.label(predicate).as_str() {
                    "http://www.w3.org/2002/07/owl#disjointWith"
                    | "http://www.w3.org/2002/07/owl#propertyDisjointWith"
                    | "http://www.w3.org/2002/07/owl#differentFrom"
                    | "http://www.w3.org/2002/07/owl#disjointUnionOf" => true,
                    "http://www.w3.org/1999/02/22-rdf-syntax-ns#type" => matches!(
                        self.label(object).as_str(),
                        "http://www.w3.org/2002/07/owl#AllDisjointClasses"
                            | "http://www.w3.org/2002/07/owl#AllDisjointProperties"
                            | "http://www.w3.org/2002/07/owl#AllDifferent"
                    ),
                    _ => false,
                };
                if repeated {
                    self.reading
                        .basis
                        .insert(StoreReading::RepeatedOperand(Statement {
                            triple,
                            graph: source.graph,
                        }));
                }
            }
        }
    }

    fn role(&self, property: ObjProp) -> Role {
        Role::new(
            &self.label(property.named()),
            matches!(property, ObjProp::Inverse(_)),
        )
    }

    fn individual(&self, term: Term) -> String {
        if self.ontology.anonymous.contains(&term) {
            format!("witness individual<{}>", self.label(term))
        } else {
            self.label(term)
        }
    }

    fn premises(&self, axiom: usize, definitions: &BTreeSet<usize>) -> Premise {
        let premises = std::iter::once(axiom).chain(definitions.iter().copied());
        let support = premises
            .flat_map(|index| &self.ontology.sources[index])
            .flat_map(|source| {
                source.triples.iter().map(|&triple| Statement {
                    triple,
                    graph: source.graph,
                })
            })
            .collect::<BTreeSet<_>>();
        let terms = || support.iter().flat_map(|statement| statement.triple);
        Premise {
            local: !terms().any(|term| self.readings.contains(&term)),
            sound: !terms().any(|term| self.disputed.contains(&term)),
            support,
            clauses: Vec::new(),
            evidence: BTreeSet::new(),
        }
    }

    fn keep(&mut self, axiom: usize, definitions: &BTreeSet<usize>, clauses: Vec<Clause>) {
        if clauses.is_empty() {
            return;
        }
        let mut premise = self.premises(axiom, definitions);
        premise.clauses = clauses;
        self.reading.premises.push(premise);
    }

    /// The axiom and the range of `term`'s definition; none for a built-in datatype.
    fn definition(&self, term: Term) -> Result<Option<(usize, RangeId)>, Cause> {
        let definition = self.definitions.get(&term).copied();
        // Shared OWL membership does not yet guard the RDF language datatype.
        if definition.is_some()
            && (!self.declared_datatypes.contains(&term)
                || self.invalid_definitions.contains(&term)
                || Datatype::from_iri(&self.label(term)) == Some(Datatype::LangString))
        {
            return Err(Cause::GlobalRestriction);
        }
        Ok(definition)
    }

    /// The built-in datatypes `range` is the intersection of. A defined datatype is followed
    /// to its range where `enter`, given the definition's axiom, says so. Each range is read
    /// once, and nesting is no call depth.
    fn datatypes(
        &self,
        range: RangeId,
        mut enter: impl FnMut(usize) -> bool,
    ) -> Result<Vec<QlDatatype>, Cause> {
        let mut datatypes = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut open = vec![range];
        while let Some(range) = open.pop() {
            if !seen.insert(range) {
                continue;
            }
            match self.ontology.range(range) {
                DataRange::Literal => {
                    datatypes.insert(Datatype::Literal);
                }
                DataRange::Datatype(term) => match self.definition(*term)? {
                    Some((axiom, range)) => open.extend(enter(axiom).then_some(range)),
                    None => {
                        let name = self.label(*term);
                        let known = datatype::from_iri(&name);
                        datatypes.insert(known.ok_or_else(|| match Datatype::from_iri(&name) {
                            Some(_) => Cause::OmittedNegative,
                            None => Cause::UnknownDatatype,
                        })?);
                    }
                },
                DataRange::And(ranges) => open.extend(ranges.iter().rev()),
                _ => return Err(Cause::OmittedNegative),
            }
        }
        Ok(datatypes.into_iter().collect())
    }

    fn data_range(
        &self,
        range: RangeId,
        used: &mut BTreeSet<usize>,
    ) -> Result<Vec<QlDatatype>, Cause> {
        self.datatypes(range, |definition| {
            used.insert(definition);
            true
        })
    }

    fn class(&self, expression: ExprId) -> Option<Concept> {
        match self.ontology.class(expression) {
            ClassExpr::Thing => Some(Concept::Top),
            ClassExpr::Nothing => Some(Concept::Bottom),
            ClassExpr::Class(term) => Some(Concept::Named(self.label(*term))),
            ClassExpr::Or(operands) if operands.is_empty() => Some(Concept::Bottom),
            ClassExpr::And(operands) if operands.is_empty() => Some(Concept::Top),
            _ => None,
        }
    }

    fn subclass(&self, expression: ExprId, used: &mut BTreeSet<usize>) -> Result<Concept, Cause> {
        match self.ontology.class(expression) {
            ClassExpr::Some(property, filler)
                if matches!(self.ontology.class(*filler), ClassExpr::Thing) =>
            {
                Ok(Concept::Exists(self.role(*property)))
            }
            ClassExpr::DataSome(property, range) => {
                let property = self.label(*property);
                if property == TOP_DATA {
                    return Err(Cause::GlobalRestriction);
                }
                self.data_range(*range, used)
                    .map(|types| Concept::DataExists(property, types))
            }
            _ => self
                .class(expression)
                .ok_or_else(|| self.classify(expression)),
        }
    }

    fn superclass(
        &self,
        left: &Concept,
        expression: ExprId,
        used: &mut BTreeSet<usize>,
        out: &mut Vec<Clause>,
    ) -> Result<(), Cause> {
        self.lower_superclass(left, expression, used, out)
            .map_err(|cause| self.omission(cause, expression))
    }

    fn lower_superclass(
        &self,
        left: &Concept,
        expression: ExprId,
        used: &mut BTreeSet<usize>,
        out: &mut Vec<Clause>,
    ) -> Result<(), Cause> {
        for expression in conjuncts(self.ontology, expression) {
            match self.ontology.class(expression) {
                ClassExpr::Not(operand) => {
                    let right = self.subclass(*operand, used).map_err(|cause| match cause {
                        Cause::OmittedPositive => Cause::OmittedNegative,
                        other => other,
                    })?;
                    out.push(Clause::DisjointClass(left.clone(), right));
                }
                ClassExpr::Some(property, filler) => {
                    let role = self.role(*property);
                    let right = self.class(*filler).ok_or_else(|| self.classify(*filler))?;
                    super::witness::require(left, role, right, out);
                }
                _ => {
                    let right = self.subclass(expression, used)?;
                    if right != Concept::Top {
                        out.push(Clause::IncludeClass(left.clone(), right));
                    }
                }
            }
        }
        Ok(())
    }

    fn negative(&self, expression: ExprId) -> bool {
        use ClassExpr::{
            All, And, DataAll, DataExact, DataHasValue, DataMax, DataMin, DataSome, Exact, HasSelf,
            HasValue, Max, Min, Not, Nothing, Or, Some as ObjectSome,
        };
        let mut seen = BTreeSet::new();
        let mut pending = vec![expression];
        while let Some(expression) = pending.pop() {
            if !seen.insert(expression) {
                continue;
            }
            match self.ontology.class(expression) {
                Nothing | Not(_) | DataAll(..) | DataHasValue(..) | DataMax(..) | DataExact(..) => {
                    return true;
                }
                And(operands) | Or(operands) => pending.extend(operands),
                ObjectSome(p, filler)
                | All(p, filler)
                | Min(_, p, filler)
                | Max(_, p, filler)
                | Exact(_, p, filler) => {
                    let cardinality_denial = matches!(
                        self.ontology.class(expression),
                        Min(2.., ..) | Max(0, ..) | Exact(0 | 2.., ..)
                    );
                    if cardinality_denial || Some(p.named()) == self.ontology.builtin.bottom_object
                    {
                        return true;
                    }
                    pending.push(*filler);
                }
                HasSelf(p) | HasValue(p, _)
                    if Some(p.named()) == self.ontology.builtin.bottom_object =>
                {
                    return true;
                }
                DataSome(p, range) | DataMin(_, p, range)
                    if matches!(self.ontology.class(expression), DataMin(2.., ..))
                        || Some(*p) == self.ontology.builtin.bottom_data
                        || self.data_range(*range, &mut BTreeSet::new()).is_err() =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    // An expression without a negative constraint can still force a fact that
    // clashes with an admitted denial. The full reading needs a model.
    fn classify(&self, expression: ExprId) -> Cause {
        if self.negative(expression) {
            Cause::OmittedNegative
        } else {
            Cause::OmittedPositive
        }
    }

    fn omission(&self, cause: Cause, expression: ExprId) -> Cause {
        if cause == Cause::OmittedPositive {
            self.classify(expression)
        } else {
            cause
        }
    }

    fn axiom(&mut self, index: usize, axiom: &Axiom) -> crate::StoreResult<()> {
        if let Axiom::EquivalentClasses(expressions) = axiom {
            for &left in expressions {
                for &right in expressions.iter().filter(|&&right| right != left) {
                    self.axiom(index, &Axiom::SubClassOf(left, right))?;
                }
            }
            return Ok(());
        }
        let cause = match self.normalise(index, axiom) {
            Ok(()) => return Ok(()),
            Err(Refused::Cause(cause)) => cause,
            Err(Refused::Fatal(error)) => return Err(error),
        };
        if matches!(cause, Cause::OmittedPositive | Cause::OmittedNegative)
            && let Some(binding) = self.read_witness(index, axiom)?
        {
            if let Axiom::ObjectPropertyAssertion(property, ..) = axiom {
                let role = Role::new(&self.label(*property), false);
                self.reading
                    .deferred_assertions
                    .edges
                    .entry(binding.clone())
                    .or_default()
                    .insert(role);
            }
            self.reading
                .deferred_assertions
                .assertions
                .entry(binding)
                .or_default()
                .push(cause);
        } else {
            self.reading.omissions.note(cause);
        }
        Ok(())
    }

    fn read_witness(
        &mut self,
        index: usize,
        axiom: &Axiom,
    ) -> crate::StoreResult<Option<Vec<String>>> {
        let mut witness = Abstraction {
            reader: self,
            seen: BTreeSet::new(),
            pending: Vec::new(),
            used: BTreeSet::new(),
            out: Vec::new(),
        };
        use Axiom::*;
        use Clause as K;
        let mut binding = None;
        // A list's operands, read here; its pairs go in once its bridges are known.
        let (mut classes, mut individuals) = (None, None);
        let result = match axiom {
            SubClassOf(left, right) => witness
                .sub(*left)
                .and_then(|left| witness.sup(left, *right)),
            DisjointClasses(expressions) => decode(self.stop, expressions, |&expression| {
                witness.sub(expression)
            })
            .map(|read| classes = Some(read)),
            ObjectPropertyDomain(property, right) => {
                witness.sup(Concept::Exists(self.role(*property)), *right)
            }
            ObjectPropertyRange(property, right) => {
                witness.sup(Concept::Exists(self.role(*property).inverse()), *right)
            }
            DataPropertyDomain(property, right) => witness.sup(
                Concept::DataExists(self.label(*property), vec![Datatype::Literal]),
                *right,
            ),
            ClassAssertion(expression, individual) => witness.named(*expression).map(|class| {
                let individual = self.individual(*individual);
                binding = Some(vec![singleton(&individual)]);
                witness.out.push(K::ClassAssertion(class, individual));
            }),
            ObjectPropertyAssertion(property, subject, object) => {
                let subject = self.individual(*subject);
                let object = self.individual(*object);
                let mut pair = vec![singleton(&subject), singleton(&object)];
                pair.sort();
                pair.dedup();
                binding = Some(pair);
                witness
                    .out
                    .push(K::ObjectAssertion(self.label(*property), subject, object));
                Ok(())
            }
            DifferentIndividuals(members) => {
                decode(self.stop, members, |&a| Ok(self.individual(a)))
                    .map(|read| individuals = Some(read))
            }
            _ => return Ok(None),
        };
        match result {
            Ok(()) => {
                let bridges = witness.bridges()?;
                let Abstraction { used, mut out, .. } = witness;
                if let Some(classes) = classes {
                    self.expand(&classes, 1, bridges, &mut out, |a, b, out| {
                        out.push(K::DisjointClass(a.clone(), b.clone()))
                    })?;
                } else if let Some(individuals) = individuals {
                    self.expand(&individuals, 1, bridges, &mut out, |a, b, out| {
                        out.push(K::Different(a.clone(), b.clone()))
                    })?;
                } else {
                    // Outside a list nothing is admitted: the bridges go in as on the line.
                    out.extend(bridges);
                }
                self.keep(index, &used, out);
            }
            Err(WitnessError::Omitted) => {}
            Err(WitnessError::Stopped) => return Err(crate::StoreError::MaterialisationCancelled),
            Err(WitnessError::Fatal(error)) => return Err(error),
        }
        Ok(binding)
    }

    /// A k-ary list's pairs into `out`, `per_pair` clauses each, then `after`: `out` grows
    /// once by all of them, admitted first, and the pairs are polled.
    fn expand<D: Heap>(
        &self,
        operands: &[D],
        per_pair: usize,
        after: Vec<Clause>,
        out: &mut Vec<Clause>,
        mut visit: impl FnMut(&D, &D, &mut Vec<Clause>),
    ) -> crate::StoreResult<()> {
        let k = operands.len();
        let others = k.saturating_sub(1);
        let slots = (k.checked_mul(others).map(|twice| twice / 2))
            .and_then(|pairs| pairs.checked_mul(per_pair)?.checked_add(after.len()));
        let heap = (operands.iter())
            .try_fold(0usize, |sum, operand| sum.checked_add(operand.heap()))
            .and_then(|sum| sum.checked_mul(others)?.checked_mul(per_pair));
        let mut poll = ticker(self.stop)?;
        self.admit.grow(out, slots, heap)?;
        for (i, left) in operands.iter().enumerate() {
            for right in &operands[i + 1..] {
                tick(&mut poll)?;
                visit(left, right, out);
            }
        }
        out.extend(after);
        Ok(())
    }

    fn normalise(&mut self, index: usize, axiom: &Axiom) -> Result<(), Refused> {
        use Axiom::*;
        use Clause as K;
        let mut used = BTreeSet::new();
        let mut clauses = Vec::new();
        match axiom {
            Declaration(..) => {}
            SubClassOf(left, right) => {
                let concept = self
                    .subclass(*left, &mut used)
                    .map_err(|cause| self.omission(cause, *right))?;
                if concept != Concept::Bottom {
                    self.superclass(&concept, *right, &mut used, &mut clauses)
                        .map_err(|cause| self.omission(cause, *left))?;
                }
            }
            EquivalentClasses(_) => unreachable!("classified by direction"),
            DisjointClasses(expressions) => {
                let classes = decode(self.stop, expressions, |&expression| {
                    self.subclass(expression, &mut used).map_err(|cause| {
                        Refused::Cause(if cause == Cause::OmittedPositive {
                            Cause::OmittedNegative
                        } else {
                            cause
                        })
                    })
                })?;
                self.expand(&classes, 1, Vec::new(), &mut clauses, |a, b, out| {
                    out.push(K::DisjointClass(a.clone(), b.clone()))
                })?;
            }
            SubObjectPropertyOf(chain, right) => match chain.as_slice() {
                [left] => clauses.push(K::IncludeObjectProperty(
                    self.role(*left),
                    self.role(*right),
                )),
                _ => return Err(Cause::OmittedPositive.into()),
            },
            EquivalentObjectProperties(properties) => {
                let roles = decode(self.stop, properties, |p| Ok::<_, Refused>(self.role(*p)))?;
                self.expand(&roles, 2, Vec::new(), &mut clauses, |a, b, out| {
                    out.push(K::IncludeObjectProperty(a.clone(), b.clone()));
                    out.push(K::IncludeObjectProperty(b.clone(), a.clone()));
                })?;
            }
            DisjointObjectProperties(properties) => {
                let roles = decode(self.stop, properties, |p| Ok::<_, Refused>(self.role(*p)))?;
                self.expand(&roles, 1, Vec::new(), &mut clauses, |a, b, out| {
                    out.push(K::DisjointObjectProperty(a.clone(), b.clone()))
                })?;
            }
            InverseObjectProperties(a, b) => {
                let (a, b) = (self.role(*a), self.role(*b).inverse());
                clauses.push(K::IncludeObjectProperty(a.clone(), b.clone()));
                clauses.push(K::IncludeObjectProperty(b, a));
            }
            ObjectCharacteristic(characteristic, p) => {
                let role = self.role(*p);
                clauses.push(match characteristic {
                    Characteristic::Symmetric => {
                        K::IncludeObjectProperty(role.clone(), role.inverse())
                    }
                    Characteristic::Asymmetric => K::Asymmetric(role),
                    Characteristic::Reflexive => K::Reflexive(role),
                    Characteristic::Irreflexive => K::Irreflexive(role),
                    _ => return Err(Cause::OmittedPositive.into()),
                });
            }
            ObjectPropertyDomain(p, class) | ObjectPropertyRange(p, class) => {
                let mut role = self.role(*p);
                if matches!(axiom, ObjectPropertyRange(..)) {
                    role = role.inverse();
                }
                self.superclass(&Concept::Exists(role), *class, &mut used, &mut clauses)?;
            }
            SubDataPropertyOf(a, b) => {
                if Some(*b) != self.ontology.builtin.top_data {
                    clauses.push(K::IncludeDataProperty(self.label(*a), self.label(*b)));
                }
            }
            EquivalentDataProperties(properties) => {
                let names = decode(self.stop, properties, |p| Ok::<_, Refused>(self.label(*p)))?;
                self.expand(&names, 2, Vec::new(), &mut clauses, |a, b, out| {
                    out.push(K::IncludeDataProperty(a.clone(), b.clone()));
                    out.push(K::IncludeDataProperty(b.clone(), a.clone()));
                })?;
            }
            DisjointDataProperties(properties) => {
                let names = decode(self.stop, properties, |p| Ok::<_, Refused>(self.label(*p)))?;
                self.expand(&names, 1, Vec::new(), &mut clauses, |a, b, out| {
                    out.push(K::DisjointDataProperty(a.clone(), b.clone()))
                })?;
            }
            DataPropertyDomain(property, class) => {
                let exists = Concept::DataExists(self.label(*property), vec![Datatype::Literal]);
                self.superclass(&exists, *class, &mut used, &mut clauses)?;
            }
            DataPropertyRange(property, range) => {
                clauses.push(K::DataRange(
                    self.label(*property),
                    self.data_range(*range, &mut used)?,
                ));
            }
            DatatypeDefinition(term, range) => {
                self.definition(*term)?;
                // The definitions it names are read as axioms of their own.
                self.datatypes(*range, |_| false)?;
            }
            ClassAssertion(expression, individual) => {
                let class = self
                    .class(*expression)
                    .filter(|_| !self.ontology.anonymous.contains(individual))
                    .ok_or_else(|| self.classify(*expression))?;
                clauses.push(K::ClassAssertion(class, self.individual(*individual)));
            }
            ObjectPropertyAssertion(property, subject, object) => {
                if [subject, object]
                    .iter()
                    .any(|t| self.ontology.anonymous.contains(t))
                {
                    return Err(if Some(*property) == self.ontology.builtin.bottom_object {
                        Cause::OmittedNegative
                    } else {
                        Cause::OmittedPositive
                    }
                    .into());
                }
                clauses.push(K::ObjectAssertion(
                    self.label(*property),
                    self.individual(*subject),
                    self.individual(*object),
                ));
            }
            DataPropertyAssertion(property, subject, value) => {
                let Some(literal) = self.ontology.data.literals.get(value) else {
                    return Err(Cause::Residue.into());
                };
                let individual = self.individual(*subject);
                let binding = self
                    .ontology
                    .anonymous
                    .contains(subject)
                    .then(|| vec![singleton(&individual)]);
                let Some(fact) = DataAssertion::read(
                    self.label(*property),
                    individual,
                    *value,
                    literal,
                    self.premises(index, &used),
                ) else {
                    return Err(Cause::InvalidLiteral.into());
                };
                if fact.opaque() {
                    self.reading.omissions.note(Cause::UnknownDatatype);
                }
                if let Some(binding) = binding {
                    self.reading
                        .deferred_assertions
                        .assertions
                        .entry(binding)
                        .or_default()
                        .push(Cause::OmittedPositive);
                }
                self.selected_data.push(SelectedData {
                    axiom: index,
                    value: fact.value.clone(),
                });
                self.data.push(fact);
            }
            DifferentIndividuals(individuals) => {
                if individuals
                    .iter()
                    .any(|id| self.ontology.anonymous.contains(id))
                {
                    return Err(Cause::OmittedNegative.into());
                }
                let names = decode(self.stop, individuals, |a| {
                    Ok::<_, Refused>(self.individual(*a))
                })?;
                self.expand(&names, 1, Vec::new(), &mut clauses, |a, b, out| {
                    out.push(K::Different(a.clone(), b.clone()))
                })?;
            }
            SameIndividual(..) => return Err(Cause::OmittedPositive.into()),
            DisjointUnion(..)
            | HasKey(..)
            | FunctionalDataProperty(..)
            | NegativeObjectPropertyAssertion(..)
            | NegativeDataPropertyAssertion(..) => return Err(Cause::OmittedNegative.into()),
        }
        self.keep(index, &used, clauses);
        Ok(())
    }
}

/// Shares the fresh class for an expression across its different slots.
struct Abstraction<'a, 'm> {
    reader: &'a Reader<'m>,
    seen: BTreeSet<ExprId>,
    pending: Vec<(ExprId, Concept)>,
    used: BTreeSet<usize>,
    out: Vec<Clause>,
}

enum WitnessError {
    Omitted,
    Stopped,
    /// The assessment's own error, which no omission handles.
    Fatal(crate::StoreError),
}

impl From<crate::StoreError> for WitnessError {
    fn from(error: crate::StoreError) -> Self {
        Self::Fatal(error)
    }
}

impl Abstraction<'_, '_> {
    fn named(&mut self, expression: ExprId) -> Result<Concept, WitnessError> {
        if let Some(class) = self.reader.class(expression) {
            return Ok(class);
        }
        let key = self
            .reader
            .class_keys
            .borrow_mut()
            .class(
                self.reader.ontology,
                expression,
                &|term| super::kernel::id(&self.reader.label(term)),
                |bytes| Sha256::digest(bytes).into(),
                self.reader.stop,
            )
            .ok_or(WitnessError::Stopped)?;
        let key = sha2::digest::Output::<Sha256>::from(key);
        let name = Concept::Named(format!("witness class<{key:x}>"));
        if self.seen.insert(expression) {
            self.pending.push((expression, name.clone()));
        }
        Ok(name)
    }

    /// The bridges of the pending witness classes, in a vector of their own: a list's
    /// caller admits them with its pairs before it appends them.
    fn bridges(&mut self) -> crate::StoreResult<Vec<Clause>> {
        let before = std::mem::take(&mut self.out);
        while let Some((expression, name)) = self.pending.pop() {
            super::check_stop(self.reader.stop)?;
            match self.sup_root(&name, expression) {
                Err(WitnessError::Stopped) => {
                    return Err(crate::StoreError::MaterialisationCancelled);
                }
                Err(WitnessError::Fatal(error)) => return Err(error),
                _ => {}
            }
            if let Ok(left) = self.reader.subclass(expression, &mut self.used) {
                self.out.push(Clause::IncludeClass(left, name));
            }
        }
        Ok(std::mem::replace(&mut self.out, before))
    }

    fn sub(&mut self, expression: ExprId) -> Result<Concept, WitnessError> {
        match self.reader.subclass(expression, &mut self.used) {
            Ok(concept) => Ok(concept),
            Err(cause) if !matches!(cause, Cause::OmittedPositive | Cause::OmittedNegative) => {
                Err(WitnessError::Omitted)
            }
            Err(_)
                if matches!(
                    self.reader.ontology.class(expression),
                    ClassExpr::DataSome(..)
                ) =>
            {
                Err(WitnessError::Omitted)
            }
            Err(_) => self.named(expression),
        }
    }

    fn sup(&mut self, left: Concept, expression: ExprId) -> Result<(), WitnessError> {
        for expression in conjuncts(self.reader.ontology, expression) {
            let before = self.out.len();
            if !self.sup_root(&left, expression)? {
                let name = self.named(expression)?;
                self.out.push(Clause::IncludeClass(left.clone(), name));
            }
            // A conjunct spends the names of the clauses it made.
            let bytes = self.out[before..].iter().map(NameBytes::name_bytes).sum();
            self.reader
                .countdown
                .borrow_mut()
                .spend(bytes)
                .map_err(|_| WitnessError::Stopped)?;
        }
        Ok(())
    }

    fn sup_root(&mut self, left: &Concept, expression: ExprId) -> Result<bool, WitnessError> {
        match self.reader.ontology.class(expression) {
            ClassExpr::Some(property, filler) => {
                let filler = self.named(*filler)?;
                super::witness::require(left, self.reader.role(*property), filler, &mut self.out);
            }
            ClassExpr::And(_) => self.sup(left.clone(), expression)?,
            ClassExpr::Not(expression) => {
                let right = self.sub(*expression)?;
                self.out.push(Clause::DisjointClass(left.clone(), right));
            }
            _ if self.reader.class(expression).is_some()
                || matches!(
                    self.reader.ontology.class(expression),
                    ClassExpr::DataSome(..)
                ) =>
            {
                self.reader
                    .superclass(left, expression, &mut self.used, &mut self.out)
                    .map_err(|_| WitnessError::Omitted)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn conjuncts(ontology: &Ontology, root: ExprId) -> impl Iterator<Item = ExprId> + '_ {
    let mut work = vec![root];
    let mut seen = BTreeSet::new();
    std::iter::from_fn(move || {
        while let Some(expression) = work.pop() {
            if !seen.insert(expression) {
                continue;
            }
            if let ClassExpr::And(parts) = ontology.class(expression) {
                work.extend(parts.iter().rev().copied());
            } else {
                return Some(expression);
            }
        }
        None
    })
}
