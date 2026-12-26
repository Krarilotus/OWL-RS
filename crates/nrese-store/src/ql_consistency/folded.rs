//! Fresh assessment from the folded ontology and the asserted indexes.

use nrese_engine::{QuadPattern, ReadModel, quad::Permutation};
use nrese_owl::bytes::{folded_assertion_bytes, folded_body_bytes_within};
use nrese_owl::mapping::ReadingContext;
use nrese_owl::{Axiom, EntityKind, Folded, Ontology, OntologyData, Statement, Vocabulary};
use nrese_rdf::NamedNodeRef;

use super::admission::{Admit, Prepared};
use super::kept::{tree_bytes, tree_entry};
use super::kernel::{Clause, Concept};
use super::maintenance::Guard;
use super::singleton::{Decline, Reduction};
use super::witness::{DataAssertion, Premise};
use super::*;

#[cfg(test)]
#[path = "folded_fault_tests.rs"]
mod faults;

// The folded reader peaked at 3,703,235 bytes for 100,836 LUBM 1 quads
// (36.73 bytes per quad) and 29,842,617 bytes for 1,272,868 LUBM 10 quads
// (23.45 bytes per quad). Reserve above that observed peak before entering
// the budget-unaware reader. Replace this estimate before admitting its result.
const FOLDED_BYTES_PER_QUAD: usize = 42;

#[derive(Clone, Copy)]
pub(super) enum Assertion {
    Class,
    Object,
    Data,
}

struct StoreWide {
    context: ReadingContext,
    vocabulary: Vocabulary,
    ontology: Ontology,
    #[cfg(debug_assertions)]
    folded_statements: usize,
    admission: Prepared,
    guard: Guard,
    singleton: Result<Reduction, Decline>,
    unresolved: BTreeSet<TermId>,
    invalid: Option<TermId>,
    custom_rules: bool,
}

pub(super) fn decide_with_witness(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    invalid: Option<TermId>,
    mut charge: BuildCharge,
    hub_degree: usize,
    room: Option<&nrese_exec::memory::MemoryWatch>,
) -> StoreResult<QlAssessment> {
    let admit = Admit {
        scratch: binding.budget,
        room,
    };
    let evidence: Arc<dyn Evidence> = Arc::new(OwlValues);
    let mut folded_charge = Reservation::new(binding.budget);
    if binding.budget.is_bounded() {
        folded_charge.charge(
            usize::try_from(snapshot.len_in(ReadModel::Asserted))
                .unwrap_or(usize::MAX)
                .saturating_mul(FOLDED_BYTES_PER_QUAD),
        )?;
    }
    #[cfg(test)]
    tests::note_build();
    check_stop(stop)?;
    let (read, context) =
        source::fold_snapshot_with_context(snapshot, &Treatments::default(), stop).map_err(
            |stop| match stop {
                nrese_exec::Stop::Memory(error) => error.into(),
                _ => StoreError::MaterialisationCancelled,
            },
        )?;
    let (context_bytes, summary_bytes) = if binding.budget.is_bounded() {
        let context_bytes = context.allocated_bytes();
        let summary_bytes = folded_assertion_bytes(&read.ontology.assertions);
        // Size the resident metadata before admission can allocate from it.
        let mut poll =
            nrese_owl::Poll::new(stop).map_err(|_| StoreError::MaterialisationCancelled)?;
        let body_bytes = folded_body_bytes_within(&read.ontology, &mut poll)
            .map_err(|_| StoreError::MaterialisationCancelled)?;
        folded_charge.resize(context_bytes + body_bytes + summary_bytes)?;
        (context_bytes, summary_bytes)
    } else {
        (0, 0)
    };
    let decode = |id| snapshot.decode(id);
    let mut retained = Reservation::new(binding.budget);
    let mut guard = Guard::from_ontology(&read.ontology, BTreeSet::new(), &decode);
    if let Some(assertions) = read.ontology.folded_assertions() {
        for role in assertions.object_properties() {
            if context
                .reading(role)
                .declared_as(EntityKind::ObjectProperty)
            {
                check_stop(stop)?;
                guard.add_read_only_role(role, &decode, &mut retained)?;
            }
        }
    }
    #[cfg(debug_assertions)]
    let folded_statements = read.ontology.assertions.statements;
    let ontology = into_ontology(read.ontology);
    folded_charge.release(summary_bytes);
    #[cfg(test)]
    let ontology = faults::ontology(ontology);
    let mut admission = admission::prepare(&ontology, &|term| label(snapshot, term), stop, admit)?;
    guard.add_unstable(std::mem::take(&mut admission.reading.unstable));
    let vocabulary = Vocabulary::new(&|iri| {
        snapshot
            .lookup(NamedNodeRef::new_unchecked(iri).into())
            .map(TermId::raw)
    });
    let singleton = Reduction::new(&ontology, snapshot, evidence.as_ref(), stop);
    let mut inputs = StoreWide {
        context,
        vocabulary,
        ontology,
        #[cfg(debug_assertions)]
        folded_statements,
        admission,
        guard,
        singleton,
        unresolved: binding.unresolved.clone(),
        invalid,
        custom_rules: binding.custom_rules,
    };
    #[cfg(test)]
    faults::before_collect(&mut inputs);
    inputs.collect(
        snapshot,
        evidence.as_ref(),
        binding.budget,
        &mut retained,
        stop,
    )?;
    #[cfg(test)]
    faults::after_collect(&mut inputs);
    let StoreWide {
        context,
        ontology,
        mut admission,
        guard,
        singleton,
        unresolved,
        invalid,
        ..
    } = inputs;
    drop(context);
    folded_charge.release(context_bytes);
    admission.reading.data_checks = Some(admission.checks);
    let (state, keys, certificate) = maintenance::State::compile(
        snapshot,
        guard,
        admission.reading,
        &unresolved,
        Arc::clone(&evidence),
        &mut charge,
        binding.budget.is_bounded().then_some(binding.budget),
        stop,
        hub_degree,
        admit,
    )?;
    drop(charge);
    state.assessment(
        keys,
        certificate,
        invalid,
        unresolved,
        stop,
        |state, omissions| {
            check_stop(stop)?;
            let draft = if singleton::eligible(omissions) {
                singleton.and_then(|reduction| reduction.finish(&ontology, snapshot))
            } else {
                Err(Decline::Ineligible)
            };
            match draft {
                Ok(draft) => {
                    let checked = singleton::retain(draft, evidence, state.kept_budget(), stop)?;
                    let bound = checked.model(snapshot.asserted_identity(), omissions);
                    state.model = Some(checked);
                    Ok(bound)
                }
                Err(decline) => {
                    state.decline = Some(decline);
                    Ok(Err(decline))
                }
            }
        },
    )
}

impl StoreWide {
    fn classify(&self, statement: Statement) -> Option<Assertion> {
        assertion(&self.context, &self.vocabulary, statement)
    }

    fn collect(
        &mut self,
        snapshot: &Snapshot,
        evidence: &dyn Evidence,
        budget: &Budget,
        retained: &mut Reservation<&Budget>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<()> {
        let omissions = &mut self.admission.reading.omissions;
        if let Some(term) = self.invalid {
            omissions.value_gap(term.raw(), Cause::InvalidLiteral);
        }
        if !self.unresolved.is_empty() {
            omissions.note(Cause::Unresolved);
        }
        if self.custom_rules {
            omissions.note(Cause::CustomRules);
        }
        let decode = |id| snapshot.decode(id);
        let name = |term| label(snapshot, term);
        let coverage = self
            .ontology
            .sources
            .iter()
            .flatten()
            .map(|source| source.triples.len())
            .sum::<usize>();
        let coverage_charge = reserve_scratch(budget, tree_bytes::<[Term; 3]>(coverage))?;
        let covered: BTreeSet<_> = self
            .ontology
            .sources
            .iter()
            .flatten()
            .flat_map(|source| source.triples.iter().copied())
            .collect();
        let scan = || {
            snapshot
                .scan_sorted_in(ReadModel::Asserted, &QuadPattern::all(), Permutation::Spog)
                .expect("the asserted index has subject order")
                .map(|quad| Statement {
                    triple: [quad.subject.raw(), quad.predicate.raw(), quad.object.raw()],
                    graph: quad.graph.raw(),
                })
        };
        for statement in scan() {
            check_stop(stop)?;
            let [s, p, o] = statement.triple;
            if Some(p) == self.vocabulary.rdf_type && Some(o) == self.vocabulary.owl_ontology {
                self.guard.note_header(s, retained)?;
            } else if !covered.contains(&statement.triple) && self.classify(statement).is_none() {
                self.guard
                    .note_unmapped_within(&self.ontology, statement.triple, retained)?;
            }
        }
        drop(covered);
        drop(coverage_charge);
        for selected in &self.admission.selected_data {
            check_stop(stop)?;
            let Axiom::DataPropertyAssertion(property, _, term) =
                self.ontology.axioms[selected.axiom]
            else {
                unreachable!("admission selects data assertions");
            };
            reduce(
                &mut self.singleton,
                property,
                term,
                selected.value.as_ref(),
                self.ontology.sources[selected.axiom].len(),
                evidence,
                retained,
            )?;
        }
        let mut statements = scan().peekable();
        #[cfg(debug_assertions)]
        let mut classified = 0;
        while let Some(first) = statements.next() {
            check_stop(stop)?;
            let mut local = Reservation::new(budget);
            let s = first.triple[0];
            let mut owner = None;
            let mut data = Vec::new();
            let mut statement = Some(first);
            while let Some(first) = statement {
                check_stop(stop)?;
                let kind = self.classify(first);
                let mut support = BTreeSet::new();
                if kind.is_some() {
                    local.charge(tree_bytes::<Statement>(1))?;
                }
                support.extend(kind.map(|_| first));
                while let Some(copy) = statements.next_if(|copy| copy.triple == first.triple) {
                    check_stop(stop)?;
                    if kind.is_some() {
                        local.charge(tree_entry::<Statement>())?;
                    }
                    support.extend(kind.map(|_| copy));
                }
                if let Some(kind) = kind {
                    let [_, p, o] = first.triple;
                    let name_s = owner.get_or_insert_with(|| name(s));
                    let copies = support.len();
                    #[cfg(debug_assertions)]
                    {
                        classified += copies;
                    }
                    let mut premise = self.admission.premise(support);
                    match kind {
                        Assertion::Class => {
                            premise.clauses.push(Clause::ClassAssertion(
                                Concept::Named(name(o)),
                                name_s.clone(),
                            ));
                            local.release(support_bytes(&premise));
                            self.keep_exception(premise, &decode, retained)?;
                        }
                        Assertion::Object => {
                            premise.clauses.push(Clause::ObjectAssertion(
                                name(p),
                                name_s.clone(),
                                name(o),
                            ));
                            local.release(support_bytes(&premise));
                            self.keep_exception(premise, &decode, retained)?;
                        }
                        Assertion::Data => {
                            if let Some(literal) = self.ontology.data.literals.get(&o) {
                                if let Some(fact) = DataAssertion::read(
                                    name(p),
                                    name_s.clone(),
                                    o,
                                    literal,
                                    premise,
                                ) {
                                    if fact.opaque() {
                                        self.admission
                                            .reading
                                            .omissions
                                            .note(Cause::UnknownDatatype);
                                    }
                                    reduce(
                                        &mut self.singleton,
                                        p,
                                        o,
                                        fact.value.as_ref(),
                                        copies,
                                        evidence,
                                        retained,
                                    )?;
                                    local.charge(2 * size_of::<DataAssertion>())?;
                                    data.push(fact);
                                } else {
                                    self.admission.reading.omissions.note(Cause::InvalidLiteral);
                                }
                            } else {
                                self.admission.reading.omissions.note(Cause::Residue);
                            }
                        }
                    }
                }
                statement = statements.next_if(|statement| statement.triple[0] == s);
            }
            if !data.is_empty() {
                let owner = owner.expect("a classified data assertion has an owner");
                data.extend(self.admission.data.remove(&owner).into_iter().flatten());
                self.read_data(&owner, data, evidence, &name, &decode, &mut local, retained)?;
            }
        }
        #[cfg(debug_assertions)]
        self.check_folded_count(classified);
        for (owner, data) in std::mem::take(&mut self.admission.data) {
            check_stop(stop)?;
            self.read_data(
                &owner,
                data,
                evidence,
                &name,
                &decode,
                &mut Reservation::new(budget),
                retained,
            )?;
        }
        Ok(())
    }

    #[cfg(debug_assertions)]
    fn check_folded_count(&self, classified: usize) {
        #[cfg(test)]
        if faults::changed_classifier_inputs() {
            return;
        }
        assert_eq!(
            classified, self.folded_statements,
            "the classifier and mapper must fold the same number of asserted quads"
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn read_data(
        &mut self,
        owner: &str,
        data: Vec<DataAssertion>,
        evidence: &dyn Evidence,
        name: &dyn Fn(Term) -> String,
        decode: &dyn Fn(TermId) -> Option<RdfTerm>,
        scratch: &mut Reservation<&Budget>,
        retained: &mut Reservation<&Budget>,
    ) -> StoreResult<()> {
        let mut reading = admission::Reading::default();
        self.admission.checks.at_source_within(
            &mut reading,
            owner,
            data,
            evidence,
            name,
            Some(scratch),
        )?;
        retained.charge(reading.omissions.heap())?;
        self.admission
            .reading
            .omissions
            .causes
            .extend(reading.omissions.causes);
        for (term, causes) in reading.omissions.values {
            self.admission
                .reading
                .omissions
                .values
                .entry(term)
                .or_default()
                .extend(causes);
        }
        for premise in reading.premises {
            self.keep_exception(premise, decode, retained)?;
        }
        Ok(())
    }

    fn keep_exception(
        &mut self,
        premise: Premise,
        decode: &dyn Fn(TermId) -> Option<RdfTerm>,
        retained: &mut Reservation<&Budget>,
    ) -> StoreResult<()> {
        if self.guard.replays(&premise, decode) {
            self.guard.note_replayed_role(&premise);
        } else {
            retained.charge(2 * size_of::<Premise>() + premise.heap())?;
            self.admission.reading.premises.push(premise);
        }
        Ok(())
    }
}

fn support_bytes(premise: &Premise) -> usize {
    tree_bytes::<Statement>(1) + (premise.support.len() - 1) * tree_entry::<Statement>()
}

fn reserve_scratch(budget: &Budget, bytes: usize) -> StoreResult<Reservation<&Budget>> {
    let mut reservation = Reservation::new(budget);
    reservation.charge(bytes)?;
    Ok(reservation)
}

fn label(snapshot: &Snapshot, term: Term) -> String {
    match snapshot.decode(TermId::from_raw(term)) {
        Some(RdfTerm::NamedNode(iri)) => iri.into_string(),
        Some(term) => term.to_string(),
        None => unreachable!("the ontology is read in the snapshot's vocabulary"),
    }
}

fn reduce(
    singleton: &mut Result<Reduction, Decline>,
    property: Term,
    term: Term,
    value: Option<&nrese_xsd::owl::Value>,
    copies: usize,
    evidence: &dyn Evidence,
    retained: &mut Reservation<&Budget>,
) -> StoreResult<()> {
    if let Ok(reduction) = singleton {
        if let Some(value) = value {
            retained.charge(reduction.assertion_bytes(property, term, value))?;
        }
        if let Err(decline) = reduction.assertion(property, term, value, copies, evidence) {
            *singleton = Err(decline);
        }
    }
    Ok(())
}

pub(super) fn into_ontology(folded: Folded) -> Ontology {
    let OntologyData {
        classes,
        ranges,
        axioms,
        sources,
        diagnostics,
        annotations,
        annotation_schema,
        annotation_uses,
        annotation_axioms,
        shacl,
        builtin,
        data,
        anonymous,
        rules,
        noncanonical_cardinality,
        empty_list,
        qualified_data_max,
        rules_unread,
        list_cell_outside,
        described_individuals,
        values,
        assertions: _,
    } = folded;
    OntologyData {
        classes,
        ranges,
        axioms,
        sources,
        diagnostics,
        annotations,
        annotation_schema,
        annotation_uses,
        annotation_axioms,
        shacl,
        builtin,
        data,
        anonymous,
        rules,
        noncanonical_cardinality,
        empty_list,
        qualified_data_max,
        rules_unread,
        list_cell_outside,
        described_individuals,
        values,
        assertions: (),
    }
}

pub(super) fn assertion(
    context: &ReadingContext,
    vocabulary: &Vocabulary,
    statement: Statement,
) -> Option<Assertion> {
    let [s, p, o] = statement.triple;
    let subject = context.reading(s);
    let object = context.reading(o);
    let subject_kind = TermId::from_raw(s).kind();
    let object_kind = TermId::from_raw(o).kind();
    if subject_kind != nrese_engine::TermKind::Iri
        || subject.reserved_roles() != Some([false, false])
        || context.is_structural(statement.triple)
        || context.reified_main(statement.triple).is_some()
    {
        return None;
    }
    if vocabulary.rdf_type == Some(p) {
        return (object_kind == nrese_engine::TermKind::Iri
            && Some(o) != vocabulary.owl_thing
            && Some(o) != vocabulary.owl_nothing
            && object.reserved_roles().is_some_and(|roles| !roles[0]))
        .then_some(Assertion::Class);
    }
    let property = context.reading(p);
    if property.reserved_roles() != Some([false, false])
        || property.annotation_property()
        || property.shacl()
        || (subject.ontology_header() && !property.logical_property())
    {
        return None;
    }
    let data = property.declared_as(EntityKind::DataProperty);
    let object_property = property.declared_as(EntityKind::ObjectProperty);
    if object_kind.is_literal() {
        return (!object_property || data).then_some(Assertion::Data);
    }
    // A quoted triple has the mapper's literal kind but cannot fold as a literal.
    if object_kind != nrese_engine::TermKind::Iri {
        return None;
    }
    // The context indexes every statement this scan yields, from the same snapshot
    // (`fold_snapshot_with_context`), so `use_kind`'s predicate-kind test changes no answer here.
    let (reads_data, _) = property.reads_as_data(crate::dl::source::mapper_kind(p));
    (!reads_data && object.reserved_roles() == Some([false, false])).then_some(Assertion::Object)
}
