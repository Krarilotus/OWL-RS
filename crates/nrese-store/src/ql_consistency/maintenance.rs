//! An immutable reading of the admitted theory. Only the incident facts and
//! their denials are read again under a fixed schema.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nrese_engine::{EncodedQuad, Snapshot, TermId, TermKind, Transaction};
use nrese_exec::{Budget, Reservation};
#[cfg(test)]
use nrese_owl::Ontology;
use nrese_owl::mapping::ReadView;
use nrese_owl::{Axiom, EntityKind, Statement, Term};
use nrese_rdf::{
    NamedOrBlankNode, Term as RdfTerm, Triple,
    vocab::{owl, rdf},
};
use nrese_xsd::owl::Value;

use super::admission::{DeferredAssertions, Reading};
use super::atom_counts::AtomCounts;
use super::kept::{BuildCharge, Heap, reserve, tree_entry};
use super::kernel::{
    ABox, Atom, ClashKey, Clause, Compiled, Concept, KeySupports, Support, singleton,
};
use super::sources::Sources;
use super::witness::{DataAssertion, DataChecks, Evidence, Premise, ValueRead};
use super::{
    Assessment, CertificateEvidence, ClashCertificate, Decision, ExactBasis, Omissions,
    QlAssessment, Refutation, StoreReading, UndecidedBasis, check_stop,
};
use crate::StoreResult;

type Decode<'a> = dyn Fn(TermId) -> Option<RdfTerm> + 'a;

#[path = "replay.rs"]
mod replay;

#[cfg(test)]
#[path = "hub_tests.rs"]
mod hub_tests;

type Endpoints = [TermId; 2];
#[derive(Debug, Default)]
pub(super) struct Guard {
    properties: BTreeMap<Term, (String, bool)>,
    read_only_roles: BTreeMap<Term, ReadOnlyRole>,
    classes: BTreeSet<Term>,
    non_classes: BTreeSet<Term>,
    non_individuals: BTreeSet<Term>,
    annotations: BTreeSet<Term>,
    headers: BTreeSet<Term>,
    logical_properties: BTreeSet<Term>,
    footprints: BTreeSet<Term>,
    locked: BTreeSet<[Term; 3]>,
}

#[derive(Debug)]
struct ReadOnlyRole {
    // A characteristic can let the mapper read a role without making it editable.
    name: String,
    has_replayed_fact: bool,
}

impl Guard {
    #[cfg(test)]
    pub(super) fn new(
        ontology: &Ontology,
        statements: &[Statement],
        unstable: BTreeSet<Term>,
        decode: &Decode<'_>,
        lookup: impl Fn(nrese_rdf::NamedNodeRef<'static>) -> Option<TermId>,
    ) -> Self {
        let mut guard = Self::from_ontology(ontology, unstable, decode);
        let triples: std::collections::HashSet<_> = ontology
            .sources
            .iter()
            .flatten()
            .flat_map(|source| source.triples.iter().copied())
            .collect();
        let ontology_type =
            nrese_rdf::NamedNodeRef::new_unchecked(nrese_owl::Vocabulary::iri("owl_ontology"));
        let header = lookup(rdf::TYPE)
            .zip(lookup(ontology_type))
            .map(|(predicate, class)| [predicate.raw(), class.raw()]);
        for statement in statements {
            let [subject, predicate, object] = statement.triple;
            if header == Some([predicate, object]) {
                guard.headers.insert(subject);
            } else if !triples.contains(&statement.triple) {
                guard.note_unmapped(ontology, statement.triple);
            }
        }
        guard
    }

    pub(super) fn from_ontology(
        ontology: &ReadView,
        unstable: BTreeSet<Term>,
        decode: &Decode<'_>,
    ) -> Self {
        let signature = nrese_owl::profile::signature(ontology);
        let mut guard = Self {
            classes: signature.classes.iter().copied().collect(),
            non_classes: signature
                .objects
                .iter()
                .chain(&signature.data)
                .chain(&signature.annotations)
                .copied()
                .collect(),
            non_individuals: signature.names.iter().copied().collect(),
            logical_properties: signature
                .objects
                .iter()
                .chain(&signature.data)
                .copied()
                .collect(),
            footprints: unstable,
            ..Self::default()
        };
        let mut declared_individuals = BTreeSet::new();
        for axiom in &ontology.axioms {
            match *axiom {
                Axiom::Declaration(EntityKind::ObjectProperty, term)
                    if !signature.data.contains(&term)
                        && !signature.annotations.contains(&term) =>
                {
                    if let Some(name) = iri(decode, term) {
                        guard.properties.insert(term, (name, false));
                    }
                }
                Axiom::Declaration(EntityKind::DataProperty, term)
                    if !signature.objects.contains(&term)
                        && !signature.annotations.contains(&term) =>
                {
                    if let Some(name) = iri(decode, term) {
                        guard.properties.insert(term, (name, true));
                    }
                }
                Axiom::Declaration(EntityKind::NamedIndividual, term) => {
                    declared_individuals.insert(term);
                }
                Axiom::Declaration(EntityKind::AnnotationProperty, term) => {
                    guard.annotations.insert(term);
                }
                Axiom::Declaration(EntityKind::Datatype, term) => {
                    guard.non_classes.insert(term);
                    guard.non_individuals.insert(term);
                }
                _ => {}
            }
        }
        // Used as an individual already: introducing a class kind could make
        // an existing axiom use a punned name for the first time.
        guard.non_classes.extend(ontology.named_individuals());
        guard.non_classes.extend(declared_individuals);
        for source in ontology.sources.iter().flatten() {
            for [subject, ..] in source.triples.iter().skip(1) {
                guard.footprints.insert(*subject);
            }
        }
        guard
    }

    #[cfg(test)]
    fn note_unmapped(&mut self, ontology: &ReadView, triple: [Term; 3]) {
        let [_, predicate, _] = triple;
        if !ontology.annotation_uses.contains(&predicate) && !ontology.shacl.contains(&predicate) {
            self.footprints.extend(triple);
        }
    }

    pub(super) fn note_unmapped_within(
        &mut self,
        ontology: &ReadView,
        triple: [Term; 3],
        charge: &mut Reservation<&Budget>,
    ) -> StoreResult<()> {
        let [_, predicate, _] = triple;
        if !ontology.annotation_uses.contains(&predicate) && !ontology.shacl.contains(&predicate) {
            for term in triple {
                if !self.footprints.contains(&term) {
                    charge.charge(super::kept::tree_entry::<Term>())?;
                    self.footprints.insert(term);
                }
            }
        }
        Ok(())
    }

    pub(super) fn note_header(
        &mut self,
        term: Term,
        charge: &mut Reservation<&Budget>,
    ) -> StoreResult<()> {
        if !self.headers.contains(&term) {
            charge.charge(super::kept::tree_entry::<Term>())?;
        }
        self.headers.insert(term);
        Ok(())
    }

    pub(super) fn add_unstable(&mut self, unstable: BTreeSet<Term>) {
        self.footprints.extend(unstable);
    }

    pub(super) fn add_read_only_role(
        &mut self,
        term: Term,
        decode: &Decode<'_>,
        retained: &mut Reservation<&Budget>,
    ) -> StoreResult<()> {
        if !self.properties.contains_key(&term)
            && let Some(name) = iri(decode, term)
        {
            retained.charge(super::kept::tree_entry::<(Term, ReadOnlyRole)>() + name.heap())?;
            self.read_only_roles.insert(
                term,
                ReadOnlyRole {
                    name,
                    has_replayed_fact: false,
                },
            );
        }
        Ok(())
    }

    pub(super) fn note_replayed_role(&mut self, premise: &Premise) {
        if let Some(first) = premise.support.first()
            && let Some(role) = self.read_only_roles.get_mut(&first.triple[1])
        {
            role.has_replayed_fact = true;
        }
    }

    pub(super) fn replays(&self, premise: &Premise, decode: &Decode<'_>) -> bool {
        let ([clause], Some(first)) = (premise.clauses.as_slice(), premise.support.first()) else {
            return false;
        };
        premise.sound
            && premise.local
            && map_fact(self, *first, decode, None).as_ref() == Some(clause)
            && premise
                .support
                .iter()
                .all(|quad| quad.triple == first.triple && replayable_graph(quad.graph, decode))
    }

    fn term_is_clear(&self, term: Term) -> bool {
        !self.footprints.contains(&term)
    }

    fn plain_individual(&self, term: Term) -> bool {
        TermId::from_raw(term).kind() == TermKind::Iri
            && !self.non_individuals.contains(&term)
            && self.term_is_clear(term)
    }

    fn admits(&self, triple: [Term; 3], clause: &Clause) -> bool {
        let [s, p, o] = triple;
        self.plain_individual(s)
            && match clause {
                Clause::ClassAssertion(Concept::Named(_), _) => {
                    TermId::from_raw(o).kind() == TermKind::Iri
                        && self.classes.contains(&o)
                        && self.term_is_clear(o)
                        && !self.non_classes.contains(&o)
                }
                Clause::ObjectAssertion(..) => {
                    self.plain_individual(o)
                        && self.term_is_clear(p)
                        && self.replay_property(p).is_some_and(|(_, data)| !data)
                        && (!self.read_only_roles.contains_key(&p) || !self.headers.contains(&s))
                }
                Clause::Different(..) => s != o && self.plain_individual(o),
                Clause::DataAssertion(..) => {
                    self.term_is_clear(p)
                        && self.term_is_clear(o)
                        && self.properties.get(&p).is_some_and(|(_, data)| *data)
                }
                _ => false,
            }
    }

    fn property(&self, id: Term) -> Option<(&str, bool)> {
        self.properties
            .get(&id)
            .map(|(name, data)| (name.as_str(), *data))
    }

    fn replay_property(&self, id: Term) -> Option<(&str, bool)> {
        self.property(id).or_else(|| {
            self.read_only_roles
                .get(&id)
                .map(|role| (role.name.as_str(), false))
        })
    }

    #[cfg(test)]
    pub(super) fn declared_properties(&self) -> impl Iterator<Item = (String, bool)> + '_ {
        self.properties.values().cloned()
    }

    /// The mapper's SHACL classification depends on the whole asserted view.
    /// A SHACL predicate can enter or leave its content vocabulary, and an
    /// occurrence in a subject or object can switch off the content reading.
    /// Header annotations also take part in that second check.
    fn changes_mapping(&self, q: EncodedQuad, decode: &Decode<'_>) -> bool {
        self.headers.contains(&q.subject.raw())
            || [q.subject, q.predicate, q.object].into_iter().any(|term| {
                term.kind() == TermKind::Iri
                    && iri(decode, term.raw())
                        .is_some_and(|name| nrese_owl::is_shacl_property(&name))
            })
    }

    /// The RDF mapper reads declared and built-in annotations past the
    /// logical view. A conflicting use or a structural footprint needs its
    /// full read, as does a change to the lexical witness.
    fn inert_annotation(&self, q: EncodedQuad, decode: &Decode<'_>) -> bool {
        let [s, p, o] = statement(q).triple;
        let Some(predicate) = iri(decode, p) else {
            return false;
        };
        nrese_owl::may_name_annotation(&predicate)
            && (self.annotations.contains(&p)
                || nrese_owl::BUILTIN_ANNOTATIONS.contains(&predicate.as_str()))
            && !self.logical_properties.contains(&p)
            && !self.locked.contains(&[s, p, o])
            && [s, p, o].into_iter().all(|term| self.term_is_clear(term))
            && q.subject.kind() != TermKind::Triple
            && q.object.kind() != TermKind::Triple
            && !crate::dl::query::is_ill_typed(q.object, decode)
    }
}

impl Heap for Guard {
    fn heap(&self) -> usize {
        self.properties.heap()
            + self.read_only_roles.heap()
            + self.classes.heap()
            + self.non_classes.heap()
            + self.non_individuals.heap()
            + self.annotations.heap()
            + self.headers.heap()
            + self.logical_properties.heap()
            + self.footprints.heap()
            + self.locked.heap()
    }
}

impl Heap for ReadOnlyRole {
    fn heap(&self) -> usize {
        self.name.heap()
    }
}

#[derive(Clone, Default)]
struct Source {
    degree: usize,
    atoms: AtomCounts,
    closure: Arc<BTreeSet<Concept>>,
    kept: Option<Arc<Reservation>>,
}

impl Source {
    fn record(&mut self, name: &str, clause: &Clause) {
        self.degree += 1;
        for atom in Atom::at(clause, name).into_iter().flatten() {
            self.atoms.record(atom);
        }
    }

    fn change(
        &mut self,
        name: &str,
        clause: &Clause,
        insert: bool,
        budget: &Arc<Budget>,
    ) -> StoreResult<Option<bool>> {
        if insert {
            self.degree += 1;
        } else if let Some(degree) = self.degree.checked_sub(1) {
            self.degree = degree;
        } else {
            return Ok(None);
        }
        let mut changed = false;
        for atom in Atom::at(clause, name).into_iter().flatten() {
            let Some(atom_changed) = self.atoms.change(atom, insert, budget)? else {
                return Ok(None);
            };
            changed |= atom_changed;
        }
        Ok(Some(changed))
    }

    fn kept_bytes(&self, name: &str) -> usize {
        size_of::<Self>() + self.closure.heap() + name.len() + tree_entry::<(String, Arc<Self>)>()
    }

    fn charge(&mut self, name: &str, budget: &Arc<Budget>) -> StoreResult<()> {
        self.kept = Some(Arc::new(reserve(budget, self.kept_bytes(name))?));
        Ok(())
    }
}

#[derive(Default)]
struct Fixed {
    premises: Vec<Premise>,
    sources: BTreeMap<String, Vec<usize>>,
}

impl Fixed {
    fn at(&self, key: &str) -> impl Iterator<Item = &Premise> {
        self.sources
            .get(key)
            .into_iter()
            .flatten()
            .map(|&id| &self.premises[id])
    }

    fn has_data(&self, key: &str) -> bool {
        self.at(key).any(|premise| {
            !premise.evidence.is_empty()
                || premise
                    .clauses
                    .iter()
                    .any(|clause| matches!(clause, Clause::DataAssertion(..)))
                || premise
                    .support
                    .iter()
                    .any(|statement| TermId::from_raw(statement.triple[2]).kind().is_literal())
        })
    }

    fn push(
        &mut self,
        premise: Premise,
        capacity: &mut Option<Reservation<&Budget>>,
    ) -> StoreResult<()> {
        if let Some(capacity) = capacity {
            capacity.charge(super::kept::tree_bytes::<&str>(2 * premise.clauses.len()))?;
        }
        let names: BTreeSet<_> = premise.clauses.iter().flat_map(subjects).collect();
        if !names.is_empty() {
            let id = self.premises.len();
            if let Some(capacity) = capacity {
                capacity.charge(2 * size_of::<Premise>())?;
                for name in &names {
                    capacity.charge(
                        super::kept::tree_bytes::<(String, Vec<usize>)>(1)
                            + name.len()
                            + 2 * size_of::<usize>(),
                    )?;
                }
            }
            for name in names {
                self.sources.entry(singleton(name)).or_default().push(id);
            }
            self.premises.push(premise);
        }
        Ok(())
    }
}

struct Schema {
    compiled: Compiled,
    proof_kernel: Option<Compiled>,
    imports_resolved: bool,
    guard: Guard,
    schema_statements: BTreeSet<Statement>,
    fixed_reads: BTreeSet<ValueRead>,
    data_checks: DataChecks,
    evidence: Arc<dyn Evidence>,
    fixed: Fixed,
    hub_degree: usize,
    omissions: Omissions,
    deferred: DeferredAssertions,
    basis: BTreeSet<StoreReading>,
    kept_budget: Arc<Budget>,
    _kept: Reservation,
}

#[derive(Clone)]
pub(super) struct State {
    schema: Arc<Schema>,
    sources: Sources<Source>,
    pub(super) model: Option<super::singleton::Checked>,
    pub(super) decline: Option<super::singleton::Decline>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("QL kernel state")
    }
}

fn subjects(clause: &Clause) -> impl Iterator<Item = &str> {
    match clause {
        Clause::ClassAssertion(_, a) | Clause::DataAssertion(_, a, _) => [Some(a.as_str()), None],
        Clause::ObjectAssertion(_, a, b) | Clause::Different(a, b) => {
            [Some(a.as_str()), (a != b).then_some(b.as_str())]
        }
        _ => [None, None],
    }
    .into_iter()
    .flatten()
}

fn statement(quad: EncodedQuad) -> Statement {
    Statement {
        triple: [quad.subject.raw(), quad.predicate.raw(), quad.object.raw()],
        graph: quad.graph.raw(),
    }
}

fn iri(decode: &Decode<'_>, term: Term) -> Option<String> {
    match decode(TermId::from_raw(term))? {
        RdfTerm::NamedNode(name) => Some(name.into_string()),
        _ => None,
    }
}

fn data(
    property: &str,
    name: &str,
    statement: Statement,
    decode: &Decode<'_>,
) -> Option<DataAssertion> {
    let term = statement.triple[2];
    let RdfTerm::Literal(literal) = decode(TermId::from_raw(term))? else {
        return None;
    };
    let literal = nrese_owl::Literal {
        lexical: literal.value().to_owned(),
        datatype: Some(literal.datatype().as_str().to_owned()),
        language: literal.language().map(str::to_owned),
    };
    let fact = DataAssertion::read(
        property.to_owned(),
        name.to_owned(),
        term,
        &literal,
        Premise {
            clauses: Vec::new(),
            support: BTreeSet::from([statement]),
            evidence: BTreeSet::new(),
            local: true,
            sound: true,
        },
    )?;
    fact.is_exact().then_some(fact)
}

impl State {
    pub(super) fn unchanged(
        &self,
        tx: &Transaction<'_>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<bool> {
        let decode = |id| tx.decode(id);
        for q in tx.deleted().chain(tx.inserted()) {
            check_stop(stop)?;
            if !self.schema.guard.inert_annotation(q, &decode)
                || self.schema.guard.changes_mapping(q, &decode)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn compile(
        at: &Snapshot,
        mut guard: Guard,
        reading: Reading,
        unresolved: &BTreeSet<TermId>,
        evidence: Arc<dyn Evidence>,
        kept_charge: &mut BuildCharge,
        scratch: Option<&Budget>,
        stop: &dyn Fn() -> bool,
        hub_degree: usize,
    ) -> StoreResult<(Self, KeySupports, Option<ClashCertificate>)> {
        let Reading {
            premises,
            omissions,
            deferred_assertions,
            basis,
            data_checks,
            ..
        } = reading;
        let compile = |eligible: &dyn Fn(&Premise) -> bool| {
            let clauses = premises
                .iter()
                .filter(|p| eligible(p))
                .flat_map(|p| &p.clauses)
                .collect::<Vec<_>>();
            let properties = guard.properties.values().cloned().chain(
                guard
                    .read_only_roles
                    .values()
                    .filter(|role| role.has_replayed_fact)
                    .map(|role| (role.name.clone(), false)),
            );
            Compiled::with_declarations(&clauses, properties, stop)
        };
        let imports_resolved = unresolved.is_empty();
        let eligible = |p: &Premise| p.supports_completion(imports_resolved);
        let compiled = compile(&|_| true)?;
        let proof_kernel = if premises.iter().all(eligible) {
            None
        } else {
            Some(compile(&eligible)?)
        };
        let mut schema_statements = BTreeSet::new();
        let mut fixed_reads = BTreeSet::new();
        let mut fixed = Fixed::default();
        let mut capacity = scratch.map(Reservation::new);
        let decode = |id| at.decode(id);
        for premise in &premises {
            check_stop(stop)?;
            if guard.replays(premise, &decode) {
                continue;
            }
            extend_charged(
                &mut guard.locked,
                premise.support.iter().map(|quad| quad.triple),
                &mut capacity,
            )?;
        }
        for premise in premises {
            check_stop(stop)?;
            if premise
                .support
                .iter()
                .any(|quad| !guard.locked.contains(&quad.triple))
            {
                continue;
            }
            if eligible(&premise) && premise.clauses.iter().any(|clause| !clause.abox()) {
                extend_charged(
                    &mut schema_statements,
                    premise.support.iter().copied(),
                    &mut capacity,
                )?;
                extend_charged(
                    &mut fixed_reads,
                    premise.evidence.iter().cloned(),
                    &mut capacity,
                )?;
            }
            fixed.push(premise, &mut capacity)?;
        }
        let data_checks = data_checks.expect("admission read the value schema");
        drop(capacity);
        let kept = kept_charge.take(
            size_of::<Schema>()
                + compiled.heap()
                + proof_kernel.heap()
                + guard.heap()
                + schema_statements.heap()
                + fixed_reads.heap()
                + data_checks.heap()
                + fixed.premises.heap()
                + fixed.sources.heap()
                + omissions.heap()
                + deferred_assertions.heap()
                + basis.heap(),
        )?;
        let mut state = Self {
            schema: Arc::new(Schema {
                compiled,
                proof_kernel,
                imports_resolved,
                guard,
                schema_statements,
                fixed_reads,
                data_checks,
                evidence,
                fixed,
                hub_degree,
                omissions,
                deferred: deferred_assertions,
                basis,
                kept_budget: Arc::clone(kept_charge.budget()),
                _kept: kept,
            }),
            sources: Sources::default(),
            model: None,
            decline: None,
        };
        let supports = state.stream(at, false, kept_charge, scratch, stop)?;
        let proof_keys = if supports.is_empty() {
            KeySupports::new()
        } else if state.schema.proof_kernel.is_some() {
            state.stream(at, true, kept_charge, scratch, stop)?
        } else {
            supports.clone()
        };
        let certificate = (!proof_keys.is_empty())
            .then(|| ClashCertificate::new(proof_keys, state.clone(), at))
            .transpose()?;
        Ok((state, supports, certificate))
    }

    pub(super) fn assessment(
        mut self,
        keys: KeySupports,
        certificate: Option<ClashCertificate>,
        invalid: Option<TermId>,
        unresolved: BTreeSet<TermId>,
        stop: &dyn Fn() -> bool,
        model: impl FnOnce(
            &mut Self,
            &mut Omissions,
        ) -> StoreResult<
            Result<super::singleton::BoundModel, super::singleton::Decline>,
        >,
    ) -> StoreResult<QlAssessment> {
        let mut omissions = self.schema.omissions.clone();
        self.schema.deferred.classify_assertions(
            &mut omissions,
            &self.schema.compiled,
            &keys,
            stop,
        )?;
        let decision = if let Some(proof) = certificate {
            self.model = None;
            self.decline = None;
            Decision::Inconsistent(proof)
        } else if keys.is_empty() && omissions.causes.is_empty() {
            self.model = None;
            self.decline = None;
            Decision::Exact(ExactBasis(self.schema.basis.clone()))
        } else {
            match model(&mut self, &mut omissions)? {
                Ok(model) => Decision::Singleton(model),
                Err(decline) => Decision::Undecided(UndecidedBasis::NoCheckedModel(decline)),
            }
        };
        check_stop(stop)?;
        let bindings: BTreeSet<_> = keys.keys().cloned().collect();
        let kept = reserve(
            &self.schema.kept_budget,
            size_of::<QlAssessment>()
                + size_of::<Assessment>()
                + self.sources.path_bytes()
                + self
                    .model
                    .as_ref()
                    .map_or(0, super::singleton::Checked::heap)
                + omissions.heap()
                + unresolved.heap()
                + decision.heap()
                + bindings.heap()
                + keys.heap(),
        )?;
        Ok(QlAssessment {
            decision,
            shared: Arc::new(Assessment {
                omissions,
                unresolved,
                keys: bindings,
                supports: keys,
                state: Some(self),
                invalid,
                report: Default::default(),
                _kept: Some(kept),
            }),
            _rebind: None,
        }
        .with_report())
    }

    fn fact(&self, stmt: Statement, decode: &Decode<'_>) -> Option<Clause> {
        map_fact(&self.schema.guard, stmt, decode, None)
    }

    pub(super) fn positive(
        &self,
        at: &Snapshot,
        triple: &Triple,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<bool>> {
        let Some(Clause::ClassAssertion(class, source)) = class_question(triple) else {
            return Ok(None);
        };
        let key = singleton(&source);
        let hub = self.sources.get(&key);
        let holds = match (&self.schema.proof_kernel, hub) {
            (None, Some(source)) => source.closure.contains(&class),
            (kernel, hub) => {
                let fixed = self.fixed_atoms(&key, kernel.is_some(), stop)?;
                let compiled = kernel.as_ref().unwrap_or(&self.schema.compiled);
                if let Some(hub) = hub {
                    ABox::closure_of(compiled, hub.atoms.keys().chain(&fixed)).contains(&class)
                } else {
                    let atoms = self.read_atoms(at, &source, stop)?;
                    ABox::closure_of(compiled, atoms.iter().chain(&fixed)).contains(&class)
                }
            }
        };
        Ok(Some(holds))
    }

    fn add_proof_facts<'a>(
        &self,
        at: &Snapshot,
        facts: &mut ABox,
        sources: impl IntoIterator<Item = &'a str>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<()> {
        for key in sources {
            let source;
            let record = if let Some(hub) = self.sources.get(key) {
                hub
            } else {
                source = self.read_source(at, key, stop)?;
                &source
            };
            for clause in self.fixed_clauses(key, true) {
                check_stop(stop)?;
                facts.add(clause);
            }
            if !record.atoms.is_empty() {
                facts.add_atoms(key, record.atoms.keys());
            }
        }
        Ok(())
    }

    fn opposite(&self, at: &Snapshot, triple: &Triple) -> Option<Clause> {
        use nrese_owl::diagnostics::reserved_vocabulary;
        let guard = &self.schema.guard;
        let plain = |term: &nrese_rdf::NamedNode| {
            !reserved_vocabulary(term.as_str())
                && at
                    .lookup(term.as_ref().into())
                    .is_none_or(|id| guard.plain_individual(id.raw()))
        };
        let NamedOrBlankNode::NamedNode(subject) = &triple.subject else {
            return None;
        };
        if !plain(subject) {
            return None;
        }
        if triple.predicate.as_ref() == rdf::TYPE {
            let RdfTerm::NamedNode(name) = &triple.object else {
                return None;
            };
            if at.lookup(name.as_ref().into()).is_some_and(|id| {
                !guard.term_is_clear(id.raw()) || guard.non_classes.contains(&id.raw())
            }) {
                return None;
            }
            return class_question(triple);
        }
        let property = at.lookup(triple.predicate.as_ref().into())?.raw();
        if reserved_vocabulary(triple.predicate.as_str()) || !guard.term_is_clear(property) {
            return None;
        }
        let (property, is_data) = guard.property(property)?;
        match &triple.object {
            RdfTerm::NamedNode(object) if !is_data && plain(object) => {
                Some(Clause::ObjectAssertion(
                    property.to_owned(),
                    subject.as_str().to_owned(),
                    object.as_str().to_owned(),
                ))
            }
            RdfTerm::Literal(literal) if is_data => {
                if self.schema.fixed.has_data(&singleton(subject.as_str())) {
                    return None;
                }
                let datatype = nrese_xsd::owl::Datatype::from_iri(literal.datatype().as_str())?;
                let value =
                    nrese_xsd::owl::Value::parse(literal.value(), datatype, literal.language())
                        .ok()?;
                Some(Clause::DataAssertion(
                    property.to_owned(),
                    subject.as_str().to_owned(),
                    value,
                ))
            }
            _ => None,
        }
    }

    pub(super) fn refute(
        &self,
        at: &Snapshot,
        triple: &Triple,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Refutation> {
        check_stop(stop)?;
        let Some(clause) = self.opposite(at, triple) else {
            return Ok(Refutation::Outside);
        };
        let subjects = subjects(&clause).map(singleton).collect::<Vec<_>>();
        let mut facts = ABox::default();
        facts.add(&clause);
        self.add_proof_facts(at, &mut facts, subjects.iter().map(String::as_str), stop)?;
        let compiled = self
            .schema
            .proof_kernel
            .as_ref()
            .unwrap_or(&self.schema.compiled);
        let mut keys = KeySupports::new();
        for subject in &subjects {
            let closure = facts.source_closure(compiled, subject);
            facts.source_keys(compiled, subject, &closure, &mut keys);
        }
        if let Clause::ObjectAssertion(_, a, b) = &clause {
            let (left, right) = (singleton(a), singleton(b));
            let pair = if left <= right {
                (left, right)
            } else {
                (right, left)
            };
            self.pair_facts(
                at,
                &mut facts,
                &pair,
                Self::question_pair(at, a, b),
                true,
                stop,
            )?;
            facts.pair_keys(compiled, &pair, &mut keys);
        }
        let Some((key, _)) = keys.first_key_value() else {
            return Ok(Refutation::NoClash);
        };
        let (statements, _) = self.certificate_evidence(at, key);
        let mut evidence = super::explain_statements(&statements, &|id| at.decode(id));
        evidence.push(nrese_reasoner::RejectEvidence {
            role: "opposite",
            subject: triple.subject.to_string(),
            predicate: triple.predicate.to_string(),
            object: triple.object.to_string(),
            origin: "question".to_owned(),
        });
        check_stop(stop)?;
        Ok(Refutation::Clash(nrese_reasoner::RejectExplanation {
            summary: format!("OWL 2 QL clash: {}", key.denial),
            violated_constraint: key.denial.clone(),
            focus_resource: key.individuals.join(", "),
            evidence,
        }))
    }

    pub(super) fn advance(
        &self,
        base: &QlAssessment,
        tx: &Transaction<'_>,
        publication: nrese_engine::AssertedIdentity,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<QlAssessment>> {
        // Imports are bound by the ontology header and version-IRI statements.
        // Those statements cannot pass the fact guard.
        let decode = |id| tx.decode(id);
        let mut touched = BTreeMap::<String, Source>::new();
        let mut pairs = BTreeMap::new();
        let mut changed_data = BTreeSet::new();
        let mut changed_values = BTreeMap::<String, BTreeSet<Value>>::new();
        let mut changed_atoms = BTreeSet::new();
        let mut removed_data_seeds = BTreeMap::<String, BTreeSet<Concept>>::new();
        let mut model_changes = Vec::new();
        let mut added = false;
        for (insert, quad) in tx
            .deleted()
            .map(|q| (false, q))
            .chain(tx.inserted().map(|q| (true, q)))
        {
            check_stop(stop)?;
            if self.schema.guard.changes_mapping(quad, &decode) {
                return Ok(None);
            }
            if self.schema.guard.inert_annotation(quad, &decode) {
                continue;
            }
            let stmt = statement(quad);
            if self
                .schema
                .guard
                .read_only_roles
                .contains_key(&stmt.triple[1])
            {
                return Ok(None);
            }
            let Some(clause) = self.fact(stmt, &decode) else {
                return Ok(None);
            };
            if self.model.is_some() {
                let Some(selected) = super::admission::selected_delta(stmt, &clause) else {
                    return Ok(None);
                };
                if let Some(change) = selected {
                    model_changes.push((insert, change));
                }
            }
            added |= insert;
            if let Clause::ObjectAssertion(_, a, b) = &clause {
                let (a, b) = (singleton(a), singleton(b));
                pairs.insert(
                    if a <= b { (a, b) } else { (b, a) },
                    [quad.subject, quad.object],
                );
            }
            for name in subjects(&clause) {
                let key = singleton(name);
                if matches!(clause, Clause::DataAssertion(..)) {
                    if self.schema.fixed.has_data(&key) {
                        return Ok(None);
                    }
                    changed_data.insert(key.clone());
                }
                let entry = touched
                    .entry(key.clone())
                    .or_insert_with(|| self.sources.get(&key).cloned().unwrap_or_default());
                if self.sources.get(&key).is_some() {
                    let Some(changed) =
                        entry.change(name, &clause, insert, &self.schema.kept_budget)?
                    else {
                        return Ok(None);
                    };
                    if !changed {
                        continue;
                    }
                    if let Clause::DataAssertion(property, _, value) = &clause {
                        changed_values
                            .entry(key.clone())
                            .or_default()
                            .insert(value.clone());
                        let seeds = self.schema.compiled.data_seeds(property, value);
                        if insert {
                            if seeds.iter().any(|seed| !entry.closure.contains(seed)) {
                                changed_atoms.insert(key);
                            }
                        } else if !seeds.is_empty() {
                            removed_data_seeds.entry(key).or_default().extend(seeds);
                        }
                    } else {
                        changed_atoms.insert(key);
                    }
                }
            }
        }
        let at = tx.pending_snapshot_within(&self.schema.kept_budget)?;
        let shortcut = !added && base.supports.is_empty();
        // The delta has only represented literals and declined any source with
        // fixed data premises. Exact reads in this view cannot create a gap.
        let exact_reads_decided = self.schema.evidence.exact_reads_decided()
            && base.invalid.is_none()
            && self.schema.omissions.values.is_empty();
        let mut unchanged_types = BTreeSet::new();
        for (key, source) in &mut touched {
            let was_hub = self.sources.get(key).is_some();
            let data_changed = changed_data.contains(key);
            if !was_hub {
                if shortcut && !data_changed {
                    continue;
                }
                *source = self.read_source(&at, key, stop)?;
            } else if changed_atoms.contains(key)
                || removed_data_seeds
                    .remove(key)
                    .is_some_and(|seeds| !self.data_seeds_survive(source, seeds))
            {
                self.close(source, key, stop)?;
            }
            if data_changed
                && !(was_hub && exact_reads_decided)
                && !self.data_write_is_safe(&at, key, source, stop)?
            {
                return Ok(None);
            }
            if let Some(old) = self.sources.get(key)
                && old.closure == source.closure
                && old.atoms.is_empty() == source.atoms.is_empty()
            {
                unchanged_types.insert(key.clone());
            }
        }
        let reevaluate = |mut keys: KeySupports, proof: bool| -> StoreResult<KeySupports> {
            if shortcut {
                return Ok(keys);
            }
            keys.retain(|key, supports| {
                match key.individuals.as_slice() {
                    [source] if !proof && unchanged_types.contains(source) => {
                        // A stable closure keeps its class supports. Self-loop
                        // keys and raw data supports depend on their own facts.
                        supports.retain(|support| match support {
                            Support::RangeValue(_, value) | Support::EqualValue(_, _, value) => {
                                !changed_values
                                    .get(source)
                                    .is_some_and(|values| values.contains(value))
                            }
                            Support::Edge => !pairs.contains_key(&(source.clone(), source.clone())),
                            _ => true,
                        });
                        !supports.is_empty()
                    }
                    _ => retain_untouched(key, supports, &touched, &pairs),
                }
            });
            let compiled = self.kernel(proof);
            for (key, source) in &touched {
                check_stop(stop)?;
                if !proof && unchanged_types.contains(key) {
                    for value in changed_values.get(key).into_iter().flatten() {
                        check_stop(stop)?;
                        ABox::data_keys_at(
                            compiled,
                            key,
                            source.atoms.value_group(value),
                            &mut keys,
                        );
                    }
                } else {
                    self.source_keys(source, key, proof, &mut keys, stop)?;
                }
            }
            for (pair, &endpoints) in &pairs {
                let mut facts = ABox::default();
                self.pair_facts(&at, &mut facts, pair, Some(endpoints), proof, stop)?;
                facts.pair_keys(compiled, pair, &mut keys);
            }
            Ok(keys)
        };
        let keys = reevaluate(base.supports.clone(), false)?;
        let proof_keys = if self.schema.proof_kernel.is_some() && !keys.is_empty() {
            reevaluate(
                base.clash()
                    .map_or_else(KeySupports::new, |certificate| certificate.supports.clone()),
                true,
            )?
        } else {
            keys.clone()
        };
        let mut next = self.clone();
        if let Some(model) = &self.model {
            next.model = model.advance(model_changes, stop)?;
            if next.model.is_none() {
                return Ok(None);
            }
        }
        for (key, mut source) in touched {
            check_stop(stop)?;
            let was_hub = self.sources.get(&key).is_some();
            let bound = self.schema.hub_degree;
            if source.degree > bound || (was_hub && source.degree >= bound / 2) {
                source
                    .atoms
                    .retain(&mut |bytes| reserve(&self.schema.kept_budget, bytes))?;
                source.charge(&key, &self.schema.kept_budget)?;
                next.sources.put(key, Some(source));
            } else if was_hub {
                next.sources.put(key, None);
            }
        }
        let certificate = (!proof_keys.is_empty())
            .then(|| {
                next.model = None;
                next.decline = None;
                ClashCertificate::new(proof_keys, next.clone(), &at)
            })
            .transpose()?;
        let mut read_full = false;
        let assessment = next.assessment(
            keys,
            certificate,
            base.invalid,
            base.unresolved.clone(),
            stop,
            |next, omissions| {
                if let Some(model) = &next.model {
                    Ok(model.model(publication, omissions))
                } else {
                    use super::singleton::{Decline, eligible};
                    // Guarded writes preserve a completed decline. A newly
                    // eligible view still needs a check if the old one was skipped.
                    read_full = eligible(omissions)
                        && matches!(next.decline, None | Some(Decline::Ineligible));
                    Ok(Err(next.decline.unwrap_or(Decline::Ineligible)))
                }
            },
        )?;
        Ok((!read_full).then_some(assessment))
    }

    pub(super) fn kept_budget(&self) -> &Arc<Budget> {
        &self.schema.kept_budget
    }

    #[cfg(test)]
    pub(super) fn assert_inputs(&self, fresh: &Self) {
        assert_eq!(self.kernel(false), fresh.kernel(false), "full QL kernel");
        assert_eq!(self.kernel(true), fresh.kernel(true), "proof QL kernel");
        use super::singleton::Decline;
        assert_eq!(
            self.decline.unwrap_or(Decline::Ineligible),
            fresh.decline.unwrap_or(Decline::Ineligible),
            "singleton decline"
        );
        assert_eq!(
            self.model.is_some(),
            fresh.model.is_some(),
            "singleton state"
        );
        if let (Some(actual), Some(expected)) = (&self.model, &fresh.model) {
            actual.assert_rows(expected);
        }
    }

    #[cfg(test)]
    pub(super) fn assert_hub_records(&self, fresh: &Self, at: &Snapshot) {
        let decode = |id| at.decode(id);
        for (key, source) in self.sources.iter() {
            let from_indexes;
            let rebuilt = if let Some(record) = fresh.sources.get(key) {
                record
            } else {
                from_indexes = fresh.read_source(at, key, &|| false).unwrap();
                &from_indexes
            };
            assert!(
                source.degree >= self.schema.hub_degree / 2,
                "stale record at {key}"
            );
            assert_eq!(source.degree, rebuilt.degree, "degree at {key}");
            // The stored reference counts these graph copies through Fixed.
            let mut additional = BTreeMap::new();
            for premise in fresh.schema.fixed.at(key) {
                let predicate = premise.support.first().map(|stmt| stmt.triple[1]);
                if predicate.is_some_and(|p| self.schema.guard.read_only_roles.contains_key(&p))
                    && self.schema.guard.replays(premise, &decode)
                {
                    for atom in Atom::at(&premise.clauses[0], replay::source_name(key))
                        .into_iter()
                        .flatten()
                    {
                        *additional.entry(atom).or_default() += premise.support.len();
                    }
                }
            }
            let matches = if additional.is_empty() {
                source.atoms.iter().eq(rebuilt.atoms.iter())
            } else {
                for (atom, count) in rebuilt.atoms.iter() {
                    *additional.entry(atom.clone()).or_default() += count;
                }
                source
                    .atoms
                    .iter()
                    .eq(additional.iter().map(|(atom, &count)| (atom, count)))
            };
            assert!(matches, "atom counts at {key}");
            assert_eq!(source.closure, rebuilt.closure, "closure at {key}");
        }
        for (key, _) in fresh.sources.iter() {
            assert!(self.sources.get(key).is_some(), "missing hub at {key}");
        }
    }
}

fn extend_charged<T: Ord + Heap>(
    set: &mut BTreeSet<T>,
    entries: impl IntoIterator<Item = T>,
    capacity: &mut Option<Reservation<&Budget>>,
) -> StoreResult<()> {
    let Some(capacity) = capacity else {
        set.extend(entries);
        return Ok(());
    };
    for item in entries {
        if !set.contains(&item) {
            let bytes = super::kept::tree_bytes::<T>;
            capacity.charge(bytes(set.len() + 1) - bytes(set.len()) + item.heap())?;
            set.insert(item);
        }
    }
    Ok(())
}

fn retain_untouched(
    key: &ClashKey,
    supports: &mut BTreeSet<Support>,
    touched: &BTreeMap<String, Source>,
    pairs: &BTreeMap<(String, String), Endpoints>,
) -> bool {
    match key.individuals.as_slice() {
        [source] if touched.contains_key(source) => {
            supports.retain(|support| match support {
                Support::Edge => !pairs.contains_key(&(source.clone(), source.clone())),
                Support::Local => key.denial == "different individuals coincide",
                _ => false,
            });
        }
        [a, b] if pairs.contains_key(&(a.clone(), b.clone())) => supports.clear(),
        _ => {}
    }
    !supports.is_empty()
}

fn replayable_graph(graph: Term, decode: &Decode<'_>) -> bool {
    graph == TermId::DEFAULT_GRAPH.raw()
        || iri(decode, graph)
            .is_some_and(|name| !nrese_owl::diagnostics::reserved_vocabulary(&name))
}

fn map_fact(
    guard: &Guard,
    stmt: Statement,
    decode: &Decode<'_>,
    known: Option<(TermId, &str)>,
) -> Option<Clause> {
    use nrese_owl::diagnostics::reserved_vocabulary;
    let [s, p, o] = stmt.triple;
    if guard.locked.contains(&stmt.triple) {
        return None;
    }
    if !replayable_graph(stmt.graph, decode) {
        return None;
    }
    let endpoint = |term| {
        match known {
            Some((id, name)) if id.raw() == term => Some(name.to_owned()),
            _ => iri(decode, term),
        }
        .filter(|name| !reserved_vocabulary(name))
    };
    let subject = endpoint(s)?;
    let property = guard.replay_property(p);
    let decoded_predicate;
    let predicate = if let Some((name, _)) = property {
        name
    } else {
        decoded_predicate = iri(decode, p)?;
        &decoded_predicate
    };
    let clause = if predicate == rdf::TYPE.as_str() {
        let class = endpoint(o)?;
        Clause::ClassAssertion(Concept::Named(class), subject)
    } else if predicate == owl::DIFFERENT_FROM.as_str() && s != o {
        let object = endpoint(o)?;
        Clause::Different(subject, object)
    } else {
        let (property, is_data) = property?;
        if reserved_vocabulary(property) {
            return None;
        }
        if is_data {
            data(property, &subject, stmt, decode)?.into_clause()
        } else {
            let object = endpoint(o)?;
            Clause::ObjectAssertion(property.to_owned(), subject, object)
        }
    };
    guard.admits(stmt.triple, &clause).then_some(clause)
}

fn class_question(triple: &Triple) -> Option<Clause> {
    let (NamedOrBlankNode::NamedNode(subject), RdfTerm::NamedNode(class)) =
        (&triple.subject, &triple.object)
    else {
        return None;
    };
    if triple.predicate.as_ref() != rdf::TYPE
        || nrese_owl::diagnostics::reserved_as_individual(subject.as_str())
    {
        return None;
    }
    let class = match class.as_str() {
        "http://www.w3.org/2002/07/owl#Thing" => Concept::Top,
        "http://www.w3.org/2002/07/owl#Nothing" => Concept::Bottom,
        name if !nrese_owl::diagnostics::reserved_vocabulary(name) => {
            Concept::Named(name.to_owned())
        }
        _ => return None,
    };
    Some(Clause::ClassAssertion(class, subject.as_str().to_owned()))
}
