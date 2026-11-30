//! Read the canonical ontology one direction at a time and retain its premises.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use nrese_owl::{
    Axiom, Characteristic, ClassExpr, DataRange, Diagnostic, EntityKind, ExprId, FunctionalKeys,
    ObjProp, Ontology, RangeId, Statement, Term,
};
use nrese_xsd::owl::Datatype;
use sha2::{Digest, Sha256};

use super::datatype::{self, QlDatatype};
use super::kept::Heap;
use super::kernel::{Clause, Compiled, Concept, KeySupports, Role, singleton};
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
                    .any(|role| compiled.constrained_edge(role))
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

struct Reader<'a> {
    ontology: &'a Ontology,
    name: &'a dyn Fn(Term) -> String,
    stop: &'a dyn Fn() -> bool,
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

#[cfg(test)]
pub(super) struct Selected<'a> {
    pub(super) ontology: &'a Ontology,
    pub(super) data: Vec<SelectedData>,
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

#[cfg(test)]
pub(super) fn read<'a>(
    ontology: &'a Ontology,
    name: &dyn Fn(Term) -> String,
    stop: &dyn Fn() -> bool,
    evidence: &dyn super::witness::Evidence,
) -> crate::StoreResult<(Reading, Selected<'a>)> {
    let mut reader = read_axioms(ontology, name, stop)?;
    let data_checks = DataChecks::new(&reader.reading.premises, stop)?;
    data_checks.read(&mut reader.reading, reader.data, name, stop, evidence)?;
    reader.reading.data_checks = Some(data_checks);
    reader.reading.unstable.extend(reader.readings);
    reader.reading.unstable.extend(reader.disputed);
    Ok((
        reader.reading,
        Selected {
            ontology,
            data: reader.selected_data,
        },
    ))
}

fn read_axioms<'a>(
    ontology: &'a Ontology,
    name: &'a dyn Fn(Term) -> String,
    stop: &'a dyn Fn() -> bool,
) -> crate::StoreResult<Reader<'a>> {
    let mut reader = Reader {
        ontology,
        name,
        stop,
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
) -> crate::StoreResult<Prepared> {
    let Reader {
        mut reading,
        data,
        selected_data,
        readings: undeclared,
        disputed,
        ..
    } = read_axioms(ontology, name, stop)?;
    let checks = DataChecks::new(&reading.premises, stop)?;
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

    fn definition(&self, term: Term, used: &mut BTreeSet<usize>) -> Result<Vec<QlDatatype>, Cause> {
        let name = self.label(term);
        if let Some(&(index, range)) = self.definitions.get(&term) {
            // Shared OWL membership does not yet guard the RDF language datatype.
            if !self.declared_datatypes.contains(&term)
                || self.invalid_definitions.contains(&term)
                || Datatype::from_iri(&name) == Some(Datatype::LangString)
            {
                return Err(Cause::GlobalRestriction);
            }
            used.insert(index);
            return self.range(range, used);
        }
        datatype::from_iri(&name)
            .map(|datatype| vec![datatype])
            .ok_or_else(|| {
                if Datatype::from_iri(&name).is_some() {
                    Cause::OmittedNegative
                } else {
                    Cause::UnknownDatatype
                }
            })
    }

    fn range(&self, range: RangeId, used: &mut BTreeSet<usize>) -> Result<Vec<QlDatatype>, Cause> {
        match self.ontology.range(range) {
            DataRange::Literal => Ok(vec![Datatype::Literal]),
            DataRange::Datatype(term) => self.definition(*term, used),
            DataRange::And(ranges) => {
                let mut datatypes = BTreeSet::new();
                for &range in ranges {
                    datatypes.extend(self.range(range, used)?);
                }
                Ok(datatypes.into_iter().collect())
            }
            _ => Err(Cause::OmittedNegative),
        }
    }

    fn data_range(
        &self,
        range: RangeId,
        used: &mut BTreeSet<usize>,
    ) -> Result<Vec<QlDatatype>, Cause> {
        self.range(range, used)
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
        let mut pending = vec![expression];
        while let Some(expression) = pending.pop() {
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
        let Err(cause) = self.normalise(index, axiom) else {
            return Ok(());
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
        let result = match axiom {
            SubClassOf(left, right) => witness
                .sub(*left)
                .and_then(|left| witness.sup(left, *right)),
            DisjointClasses(expressions) => {
                let classes = expressions
                    .iter()
                    .map(|&expression| witness.sub(expression))
                    .collect::<Result<Vec<_>, _>>();
                classes.map(|classes| {
                    pairs(&classes, |a, b| {
                        witness.out.push(K::DisjointClass(a.clone(), b.clone()))
                    })
                })
            }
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
            DifferentIndividuals(individuals) => {
                pairs(individuals, |a, b| {
                    witness
                        .out
                        .push(K::Different(self.individual(*a), self.individual(*b)))
                });
                Ok(())
            }
            _ => return Ok(None),
        };
        match result {
            Ok(()) => {
                witness.bridges()?;
                let Abstraction { used, out, .. } = witness;
                self.keep(index, &used, out);
            }
            Err(WitnessError::Omitted) => {}
            Err(WitnessError::Stopped) => return Err(crate::StoreError::MaterialisationCancelled),
        }
        Ok(binding)
    }

    fn normalise(&mut self, index: usize, axiom: &Axiom) -> Result<(), Cause> {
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
                let classes = expressions
                    .iter()
                    .map(|&expression| self.subclass(expression, &mut used))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|cause| {
                        if cause == Cause::OmittedPositive {
                            Cause::OmittedNegative
                        } else {
                            cause
                        }
                    })?;
                pairs(&classes, |a, b| {
                    clauses.push(K::DisjointClass(a.clone(), b.clone()))
                });
            }
            SubObjectPropertyOf(chain, right) => match chain.as_slice() {
                [left] => clauses.push(K::IncludeObjectProperty(
                    self.role(*left),
                    self.role(*right),
                )),
                _ => return Err(Cause::OmittedPositive),
            },
            EquivalentObjectProperties(properties) => pairs(properties, |a, b| {
                let (a, b) = (self.role(*a), self.role(*b));
                clauses.push(K::IncludeObjectProperty(a.clone(), b.clone()));
                clauses.push(K::IncludeObjectProperty(b, a));
            }),
            DisjointObjectProperties(properties) => pairs(properties, |a, b| {
                clauses.push(K::DisjointObjectProperty(self.role(*a), self.role(*b)));
            }),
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
                    _ => return Err(Cause::OmittedPositive),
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
            EquivalentDataProperties(properties) => pairs(properties, |a, b| {
                let (a, b) = (self.label(*a), self.label(*b));
                clauses.push(K::IncludeDataProperty(a.clone(), b.clone()));
                clauses.push(K::IncludeDataProperty(b, a));
            }),
            DisjointDataProperties(properties) => pairs(properties, |a, b| {
                clauses.push(K::DisjointDataProperty(self.label(*a), self.label(*b)));
            }),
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
            DatatypeDefinition(term, _) => {
                self.definition(*term, &mut used)?;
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
                    });
                }
                clauses.push(K::ObjectAssertion(
                    self.label(*property),
                    self.individual(*subject),
                    self.individual(*object),
                ));
            }
            DataPropertyAssertion(property, subject, value) => {
                let Some(literal) = self.ontology.data.literals.get(value) else {
                    return Err(Cause::Residue);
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
                    return Err(Cause::InvalidLiteral);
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
                    return Err(Cause::OmittedNegative);
                }
                pairs(individuals, |a, b| {
                    clauses.push(K::Different(self.individual(*a), self.individual(*b)))
                });
            }
            SameIndividual(..) => return Err(Cause::OmittedPositive),
            DisjointUnion(..)
            | HasKey(..)
            | FunctionalDataProperty(..)
            | NegativeObjectPropertyAssertion(..)
            | NegativeDataPropertyAssertion(..) => return Err(Cause::OmittedNegative),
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

    fn bridges(&mut self) -> crate::StoreResult<()> {
        while let Some((expression, name)) = self.pending.pop() {
            super::check_stop(self.reader.stop)?;
            if matches!(self.sup_root(&name, expression), Err(WitnessError::Stopped)) {
                return Err(crate::StoreError::MaterialisationCancelled);
            }
            if let Ok(left) = self.reader.subclass(expression, &mut self.used) {
                self.out.push(Clause::IncludeClass(left, name));
            }
        }
        Ok(())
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
            if !self.sup_root(&left, expression)? {
                let name = self.named(expression)?;
                self.out.push(Clause::IncludeClass(left.clone(), name));
            }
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

fn pairs<T>(items: &[T], mut visit: impl FnMut(&T, &T)) {
    for (i, left) in items.iter().enumerate() {
        for right in &items[i + 1..] {
            visit(left, right);
        }
    }
}
