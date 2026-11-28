//! Read the canonical ontology one direction at a time and retain its premises.

use std::collections::{BTreeMap, BTreeSet};

use nrese_owl::{
    Axiom, Characteristic, ClassExpr, DataRange, Diagnostic, EntityKind, ExprId, ObjProp, Ontology,
    RangeId, Statement, Term,
};
use nrese_xsd::owl::Datatype;

use super::datatype::{self, QlDatatype};
use super::kernel::{Clause, Concept, KeySupports, Role, singleton};
use super::witness::{DataAssertion, Premise};
use super::{Cause, Omissions, StoreReading};

const TOP_DATA: &str = "http://www.w3.org/2002/07/owl#topDataProperty";

pub(super) struct Reading {
    pub premises: Vec<Premise>,
    pub omissions: Omissions,
    pub basis: BTreeSet<StoreReading>,
    deferred_assertions: BTreeMap<Vec<String>, Vec<(usize, Cause)>>,
}

impl Reading {
    pub(super) fn classify_assertions(
        &mut self,
        ontology: &Ontology,
        supports: &KeySupports,
        stop: &dyn Fn() -> bool,
    ) -> crate::StoreResult<()> {
        if self.deferred_assertions.is_empty() {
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
        for (binding, assertions) in std::mem::take(&mut self.deferred_assertions) {
            super::check_stop(stop)?;
            // A blank's class assertions share one existential witness. An
            // object assertion can also introduce a clash at either endpoint.
            let negative = assertions
                .iter()
                .any(|&(_, cause)| cause == Cause::OmittedNegative)
                || clashing_bindings.contains(binding.as_slice())
                || binding
                    .iter()
                    .any(|name| clashing_bindings.contains(std::slice::from_ref(name)));
            let cause = if negative {
                Cause::OmittedNegative
            } else {
                Cause::OmittedPositive
            };
            self.omissions.note(cause);
            for (axiom, _) in assertions {
                self.omissions
                    .construct(ontology, &ontology.axioms[axiom], cause);
            }
        }
        Ok(())
    }
}

struct Reader<'a> {
    ontology: &'a Ontology,
    name: &'a dyn Fn(Term) -> String,
    definitions: BTreeMap<Term, (usize, RangeId)>,
    invalid_definitions: BTreeSet<Term>,
    declared_datatypes: BTreeSet<Term>,
    readings: BTreeSet<Term>,
    excluded: BTreeSet<usize>,
    disputed: BTreeSet<Term>,
    reading: Reading,
    data: Vec<DataAssertion>,
}

pub(super) fn read(
    ontology: &Ontology,
    name: &dyn Fn(Term) -> String,
    stop: &dyn Fn() -> bool,
    evidence: &dyn super::witness::Evidence,
) -> crate::StoreResult<Reading> {
    let mut reader = Reader {
        ontology,
        name,
        definitions: BTreeMap::new(),
        invalid_definitions: BTreeSet::new(),
        declared_datatypes: BTreeSet::new(),
        excluded: BTreeSet::new(),
        disputed: BTreeSet::new(),
        readings: BTreeSet::new(),
        reading: Reading {
            premises: Vec::new(),
            omissions: Omissions::default(),
            basis: BTreeSet::new(),
            deferred_assertions: BTreeMap::new(),
        },
        data: Vec::new(),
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
            reader.axiom(index, axiom);
        }
    }
    super::witness::data(&mut reader.reading, reader.data, name, stop, evidence)?;
    Ok(reader.reading)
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
        match self.ontology.class(expression) {
            ClassExpr::And(operands) => {
                for &operand in operands {
                    self.superclass(left, operand, used, out)?;
                }
            }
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

    fn classify(&self, expression: ExprId) -> Cause {
        if self.negative(expression) {
            Cause::OmittedNegative
        } else {
            Cause::OmittedPositive
        }
    }

    fn mark(&mut self, index: usize, cause: Cause) {
        self.reading.omissions.note(cause);
        let axiom = &self.ontology.axioms[index];
        self.reading
            .omissions
            .construct(self.ontology, axiom, cause);
    }

    fn omission(&self, cause: Cause, expression: ExprId) -> Cause {
        if cause == Cause::OmittedPositive {
            self.classify(expression)
        } else {
            cause
        }
    }

    fn axiom(&mut self, index: usize, axiom: &Axiom) {
        let Err(cause) = self.normalise(index, axiom) else {
            return;
        };
        if matches!(cause, Cause::OmittedPositive | Cause::OmittedNegative) {
            if let Some(binding) = self.read_witness(index, axiom) {
                self.reading
                    .deferred_assertions
                    .entry(binding)
                    .or_default()
                    .push((index, cause));
                return;
            }
        }
        self.mark(index, cause);
    }

    fn read_witness(&mut self, index: usize, axiom: &Axiom) -> Option<Vec<String>> {
        let mut witness = Abstraction {
            reader: self,
            seen: BTreeSet::new(),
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
            ClassAssertion(expression, individual) => {
                let class = witness.named(*expression);
                let individual = self.individual(*individual);
                binding = Some(vec![singleton(&individual)]);
                witness.out.push(K::ClassAssertion(class, individual));
                Ok(())
            }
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
            _ => return None,
        };
        if result.is_ok() {
            let Abstraction { used, out, .. } = witness;
            self.keep(index, &used, out);
        }
        binding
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
            EquivalentClasses(expressions) => {
                for &left in expressions {
                    for &right in expressions.iter().filter(|&&right| right != left) {
                        self.axiom(index, &SubClassOf(left, right));
                    }
                }
            }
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
                    self.mark(index, Cause::UnknownDatatype);
                }
                if let Some(binding) = binding {
                    self.reading
                        .deferred_assertions
                        .entry(binding)
                        .or_default()
                        .push((index, Cause::OmittedPositive));
                }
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
    used: BTreeSet<usize>,
    out: Vec<Clause>,
}

impl Abstraction<'_, '_> {
    fn named(&mut self, expression: ExprId) -> Concept {
        if let Some(class) = self.reader.class(expression) {
            return class;
        }
        // The renderer sorts operands by their rendered structure, independently of
        // the ontology's local expression IDs.
        let rendered = self
            .reader
            .ontology
            .functional(&Axiom::SubClassOf(expression, expression), &|term| {
                super::kernel::id(&self.reader.label(term))
            });
        let name = Concept::Named(format!("witness class<{rendered}>"));
        if self.seen.insert(expression) {
            let _ = self.sup_root(&name, expression);
            if let Ok(left) = self.reader.subclass(expression, &mut self.used) {
                self.out.push(Clause::IncludeClass(left, name.clone()));
            }
        }
        name
    }

    fn sub(&mut self, expression: ExprId) -> Result<Concept, Cause> {
        match self.reader.subclass(expression, &mut self.used) {
            Ok(concept) => Ok(concept),
            Err(cause) if !matches!(cause, Cause::OmittedPositive | Cause::OmittedNegative) => {
                Err(cause)
            }
            Err(cause)
                if matches!(
                    self.reader.ontology.class(expression),
                    ClassExpr::DataSome(..)
                ) =>
            {
                Err(cause)
            }
            Err(_) => Ok(self.named(expression)),
        }
    }

    fn sup(&mut self, left: Concept, expression: ExprId) -> Result<(), Cause> {
        if !self.sup_root(&left, expression)? {
            let name = self.named(expression);
            self.out.push(Clause::IncludeClass(left, name));
        }
        Ok(())
    }

    fn sup_root(&mut self, left: &Concept, expression: ExprId) -> Result<bool, Cause> {
        match self.reader.ontology.class(expression) {
            ClassExpr::Some(property, filler) => {
                let filler = self.named(*filler);
                super::witness::require(left, self.reader.role(*property), filler, &mut self.out);
            }
            ClassExpr::And(conjuncts) => {
                for &conjunct in conjuncts {
                    self.sup(left.clone(), conjunct)?;
                }
            }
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
                    .superclass(left, expression, &mut self.used, &mut self.out)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn pairs<T>(items: &[T], mut visit: impl FnMut(&T, &T)) {
    for (i, left) in items.iter().enumerate() {
        for right in &items[i + 1..] {
            visit(left, right);
        }
    }
}
