//! An immutable reading of the admitted theory. Only the incident facts and
//! their denials are read again under a fixed schema.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nrese_engine::{EncodedQuad, Snapshot, TermId, TermKind, Transaction};
use nrese_owl::{Axiom, EntityKind, Ontology, Statement, Term};
use nrese_rdf::{
    NamedOrBlankNode, Term as RdfTerm, Triple,
    vocab::{owl, rdf},
};

use super::admission::{DeferredAssertions, Reading};
use super::kernel::{ABox, ClashKey, Clause, Compiled, Concept, KeySupports, Support, singleton};
use super::sources::Sources;
use super::witness::{DataAssertion, DataChecks, OwlValues, Premise, ValueRead};
use super::{
    Certificate, CertificateEvidence, Omissions, QlAssessment, Refutation, StoreReading, Verdict,
    check_stop,
};
use crate::StoreResult;

type Decode<'a> = dyn Fn(TermId) -> Option<RdfTerm> + 'a;

#[derive(Debug, Default)]
pub(super) struct Guard {
    properties: BTreeMap<Term, (String, bool)>,
    classes: BTreeSet<Term>,
    non_classes: BTreeSet<Term>,
    non_individuals: BTreeSet<Term>,
    footprints: BTreeSet<Term>,
    locked: BTreeSet<[Term; 3]>,
}

impl Guard {
    pub(super) fn new(
        ontology: &Ontology,
        statements: &[Statement],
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
        let mut read = nrese_owl::profile::TermSet::default();
        let mut triples = std::collections::HashSet::new();
        for source in ontology.sources.iter().flatten() {
            for &triple in &source.triples {
                triples.insert(triple);
            }
            for [subject, ..] in source.triples.iter().skip(1) {
                read.insert(*subject);
            }
        }
        guard.footprints.extend(read);
        for statement in statements {
            let [subject, predicate, object] = statement.triple;
            if triples.contains(&statement.triple) {
                continue;
            }
            if !ontology.annotation_uses.contains(&predicate) {
                guard.footprints.extend([subject, predicate, object]);
            }
        }
        guard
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
                        && self.properties.get(&p).is_some_and(|(_, data)| !data)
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
}

#[derive(Clone, Default)]
struct Source {
    fixed: Vec<Arc<Premise>>,
    facts: BTreeMap<Statement, Arc<Clause>>,
    data_reads: BTreeSet<ValueRead>,
    closure: BTreeSet<Concept>,
}

impl Source {
    fn without_atoms(compiled: &Compiled) -> Self {
        Self {
            closure: compiled.t0.clone(),
            ..Self::default()
        }
    }

    fn clauses_where(&self, keep: impl Fn(&Premise) -> bool) -> impl Iterator<Item = &Clause> {
        self.fixed
            .iter()
            .filter(move |premise| keep(premise))
            .flat_map(|premise| &premise.clauses)
            .chain(self.facts.values().map(Arc::as_ref))
    }

    fn fixed_data(&self) -> bool {
        self.fixed.iter().any(|premise| {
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

    fn read_data(&mut self, name: &str, schema: &Schema, decode: &Decode<'_>) -> bool {
        let Some(facts) = self
            .facts
            .iter()
            .filter_map(|(&statement, clause)| {
                let Clause::DataAssertion(p, a, _) = clause.as_ref() else {
                    return None;
                };
                Some(data(p, a, statement, decode))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let mut reading = Reading::default();
        schema
            .data_checks
            .at_source(&mut reading, name, facts, &OwlValues, &|term| {
                decode(TermId::from_raw(term))
                    .expect("a statement's term")
                    .to_string()
            });
        if !reading.omissions.causes.is_empty()
            || reading
                .premises
                .iter()
                .any(|p| p.clauses.iter().any(|c| !c.abox()))
        {
            return false;
        }
        self.data_reads = reading
            .premises
            .into_iter()
            .flat_map(|p| p.evidence)
            .collect();
        true
    }
}

struct Schema {
    compiled: Compiled,
    proof_kernel: Option<Compiled>,
    imports_resolved: bool,
    guard: Guard,
    fixed_statements: BTreeSet<Statement>,
    schema_statements: BTreeSet<Statement>,
    fixed_reads: BTreeSet<ValueRead>,
    data_checks: DataChecks,
    omissions: Omissions,
    deferred: DeferredAssertions,
    basis: BTreeSet<StoreReading>,
}

#[derive(Clone)]
pub(super) struct State {
    schema: Arc<Schema>,
    sources: Sources<Source>,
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
    pub(super) fn compile(
        mut guard: Guard,
        reading: Reading,
        unresolved: &BTreeSet<TermId>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<(Self, KeySupports, Option<Certificate>)> {
        let Reading {
            premises,
            omissions,
            deferred_assertions,
            basis,
            data_checks,
            ..
        } = reading;
        let clauses = premises.iter().flat_map(|p| &p.clauses).collect::<Vec<_>>();
        let compiled =
            Compiled::with_declarations(&clauses, guard.properties.values().cloned(), stop)?;
        let mut abox = ABox::default();
        let mut supports = KeySupports::new();
        compiled.schema_keys(&mut supports);
        for clause in clauses.into_iter().filter(|clause| clause.abox()) {
            check_stop(stop)?;
            abox.add(clause);
        }
        let mut by_source = BTreeMap::<String, Source>::new();
        abox.all_keys(&compiled, &mut supports, stop, |source, closure| {
            by_source.entry(source.to_owned()).or_default().closure = closure;
        })?;
        let imports_resolved = unresolved.is_empty();
        let eligible = |p: &Premise| p.supports_completion(imports_resolved);
        let (proof_kernel, proof_keys) = if premises.iter().all(eligible) {
            (None, supports.clone())
        } else {
            let proof = premises
                .iter()
                .filter(|p| eligible(p))
                .flat_map(|p| &p.clauses)
                .collect::<Vec<_>>();
            let kernel =
                Compiled::with_declarations(&proof, guard.properties.values().cloned(), stop)?;
            let mut keys = KeySupports::new();
            if !supports.is_empty() {
                kernel.schema_keys(&mut keys);
                let mut facts = ABox::default();
                for clause in proof.into_iter().filter(|clause| clause.abox()) {
                    check_stop(stop)?;
                    facts.add(clause);
                }
                facts.all_keys(&kernel, &mut keys, stop, |_, _| {})?;
            }
            (Some(kernel), keys)
        };
        let mut fixed_statements = BTreeSet::new();
        let mut schema_statements = BTreeSet::new();
        let mut fixed_reads = BTreeSet::new();
        for premise in premises {
            check_stop(stop)?;
            if let ([clause], Some(first)) = (premise.clauses.as_slice(), premise.support.first())
                && premise.sound
                && premise.local
                && guard.admits(first.triple, clause)
                && premise
                    .support
                    .iter()
                    .all(|quad| quad.triple == first.triple)
            {
                let clause = Arc::new(clause.clone());
                for source in subjects(&clause) {
                    let entry = by_source
                        .entry(singleton(source))
                        .or_insert_with(|| Source::without_atoms(&compiled));
                    entry
                        .facts
                        .extend(premise.support.iter().map(|q| (*q, Arc::clone(&clause))));
                    entry.data_reads.extend(premise.evidence.iter().cloned());
                }
            } else {
                if eligible(&premise) {
                    fixed_statements.extend(premise.support.iter().copied());
                    fixed_reads.extend(premise.evidence.iter().cloned());
                    if premise.clauses.iter().any(|clause| !clause.abox()) {
                        schema_statements.extend(premise.support.iter().copied());
                    }
                }
                guard
                    .locked
                    .extend(premise.support.iter().map(|quad| quad.triple));
                let premise = Arc::new(premise);
                for source in premise
                    .clauses
                    .iter()
                    .flat_map(subjects)
                    .collect::<BTreeSet<_>>()
                {
                    by_source
                        .entry(singleton(source))
                        .or_insert_with(|| Source::without_atoms(&compiled))
                        .fixed
                        .push(Arc::clone(&premise));
                }
            }
        }
        let mut sources = Sources::default();
        for (source, entry) in by_source {
            check_stop(stop)?;
            sources.put(source, Some(entry));
        }
        let state = Self {
            schema: Arc::new(Schema {
                compiled,
                proof_kernel,
                imports_resolved,
                guard,
                fixed_statements,
                schema_statements,
                fixed_reads,
                data_checks: data_checks.expect("admission read the value schema"),
                omissions,
                deferred: deferred_assertions,
                basis,
            }),
            sources,
        };
        let certificate =
            (!proof_keys.is_empty()).then(|| Certificate::new(proof_keys, state.clone()));
        Ok((state, supports, certificate))
    }

    pub(super) fn certificate_evidence(&self) -> CertificateEvidence {
        let mut statements = self.schema.fixed_statements.clone();
        let mut reads = self.schema.fixed_reads.clone();
        for source in self.sources.values() {
            statements.extend(source.facts.keys().copied());
            reads.extend(source.data_reads.iter().cloned());
        }
        (statements, reads)
    }

    pub(super) fn assessment(
        self,
        keys: KeySupports,
        certificate: Option<Certificate>,
        invalid: Option<TermId>,
        unresolved: BTreeSet<TermId>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<QlAssessment> {
        let mut omissions = self.schema.omissions.clone();
        self.schema.deferred.classify_assertions(
            &mut omissions,
            &self.schema.compiled,
            &keys,
            stop,
        )?;
        let verdict = if certificate.is_some() {
            Verdict::Inconsistent
        } else if keys.is_empty() && omissions.causes.is_empty() {
            Verdict::Consistent
        } else {
            Verdict::Undecided
        };
        check_stop(stop)?;
        Ok(QlAssessment {
            verdict,
            omissions,
            unresolved,
            certificate,
            basis: if verdict == Verdict::Consistent {
                self.schema.basis.clone()
            } else {
                BTreeSet::new()
            },
            keys: keys.keys().cloned().collect(),
            supports: keys,
            state: Some(self),
            invalid,
            report: Default::default(),
        }
        .with_report())
    }

    fn fact(&self, stmt: Statement, decode: &Decode<'_>) -> Option<Clause> {
        use nrese_owl::diagnostics::reserved_vocabulary;
        let [s, p, o] = stmt.triple;
        if self.schema.guard.locked.contains(&stmt.triple) {
            return None;
        }
        if stmt.graph != TermId::DEFAULT_GRAPH.raw()
            && !iri(decode, stmt.graph).is_some_and(|name| !reserved_vocabulary(&name))
        {
            return None;
        }
        let subject = iri(decode, s).filter(|name| !reserved_vocabulary(name))?;
        let predicate = iri(decode, p)?;
        let clause = if predicate == rdf::TYPE.as_str() {
            let class = iri(decode, o).filter(|name| !reserved_vocabulary(name))?;
            Clause::ClassAssertion(Concept::Named(class), subject)
        } else if predicate == owl::DIFFERENT_FROM.as_str() && s != o {
            let object = iri(decode, o).filter(|name| !reserved_vocabulary(name))?;
            Clause::Different(subject, object)
        } else {
            let (property, is_data) = self.schema.guard.property(p)?;
            if reserved_vocabulary(property) {
                return None;
            }
            if is_data {
                data(property, &subject, stmt, decode)?.into_clause()
            } else {
                let object = iri(decode, o).filter(|name| !reserved_vocabulary(name))?;
                Clause::ObjectAssertion(property.to_owned(), subject, object)
            }
        };
        self.schema
            .guard
            .admits(stmt.triple, &clause)
            .then_some(clause)
    }

    pub(super) fn positive(
        &self,
        triple: &Triple,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<bool>> {
        let Some(Clause::ClassAssertion(class, source)) = class_question(triple) else {
            return Ok(None);
        };
        let source = singleton(&source);
        let holds = match &self.schema.proof_kernel {
            None => self
                .sources
                .get(&source)
                .map_or(&self.schema.compiled.t0, |source| &source.closure)
                .contains(&class),
            Some(kernel) => {
                let mut facts = ABox::default();
                self.add_proof_facts(&mut facts, [source.as_str()], stop)?;
                facts.source_closure(kernel, &source).contains(&class)
            }
        };
        Ok(Some(holds))
    }

    fn add_proof_facts<'a>(
        &self,
        facts: &mut ABox,
        sources: impl IntoIterator<Item = &'a str>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<()> {
        for source in sources {
            if let Some(source) = self.sources.get(source) {
                for clause in
                    source.clauses_where(|p| p.supports_completion(self.schema.imports_resolved))
                {
                    check_stop(stop)?;
                    facts.add(clause);
                }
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
                if self
                    .sources
                    .get(&singleton(subject.as_str()))
                    .is_some_and(Source::fixed_data)
                {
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
        self.add_proof_facts(&mut facts, subjects.iter().map(String::as_str), stop)?;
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
            let (a, b) = (singleton(a), singleton(b));
            let pair = if a <= b { (a, b) } else { (b, a) };
            facts.pair_keys(compiled, &pair, &mut keys);
        }
        let Some((key, _)) = keys.first_key_value() else {
            return Ok(Refutation::NoClash);
        };
        let mut statements = self.schema.schema_statements.clone();
        for subject in &subjects {
            if let Some(source) = self.sources.get(subject) {
                statements.extend(source.facts.keys().copied());
                statements.extend(
                    source
                        .fixed
                        .iter()
                        .filter(|p| p.supports_completion(self.schema.imports_resolved))
                        .flat_map(|p| p.support.iter().copied()),
                );
            }
        }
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
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<QlAssessment>> {
        // Imports are bound by the ontology header and version-IRI statements.
        // Those statements cannot pass the fact guard.
        let decode = |id| tx.decode(id);
        let mut touched = BTreeMap::<String, Source>::new();
        let mut pairs = BTreeSet::new();
        let mut changed_data = BTreeMap::new();
        let mut added = false;
        for (insert, quad) in tx
            .deleted()
            .map(|q| (false, q))
            .chain(tx.inserted().map(|q| (true, q)))
        {
            check_stop(stop)?;
            let stmt = statement(quad);
            let Some(clause) = self.fact(stmt, &decode) else {
                return Ok(None);
            };
            added |= insert;
            if let Clause::ObjectAssertion(_, a, b) = &clause {
                let (a, b) = (singleton(a), singleton(b));
                pairs.insert(if a <= b { (a, b) } else { (b, a) });
            }
            let clause = Arc::new(clause);
            for name in subjects(&clause) {
                let source = singleton(name);
                let entry = touched
                    .entry(source.clone())
                    .or_insert_with(|| self.sources.get(&source).cloned().unwrap_or_default());
                if matches!(clause.as_ref(), Clause::DataAssertion(..)) {
                    if entry.fixed_data() {
                        return Ok(None);
                    }
                    changed_data.insert(source, name.to_owned());
                }
                if insert {
                    entry.facts.insert(stmt, Arc::clone(&clause));
                } else if entry.facts.remove(&stmt).is_none() {
                    return Ok(None);
                }
            }
        }
        for (source, name) in changed_data {
            if !touched
                .get_mut(&source)
                .expect("a changed source")
                .read_data(&name, &self.schema, &decode)
            {
                return Ok(None);
            }
        }
        let shortcut = !added && base.verdict == Verdict::Consistent;
        let compiled = &self.schema.compiled;
        let facts = read_incident(&touched, |_| true, stop)?;
        let mut keys = base.supports.clone();
        if !shortcut {
            keys.retain(|key, supports| retain_untouched(key, supports, &touched, &pairs));
            for pair in &pairs {
                check_stop(stop)?;
                facts.pair_keys(compiled, pair, &mut keys);
            }
        }
        for (name, source) in &mut touched {
            check_stop(stop)?;
            source.closure = facts.source_closure(compiled, name);
            if !shortcut {
                facts.source_keys(compiled, name, &source.closure, &mut keys);
            }
        }
        let proof_keys = if let Some(kernel) = &self.schema.proof_kernel {
            let eligible = |p: &Premise| p.supports_completion(self.schema.imports_resolved);
            let proof = read_incident(&touched, eligible, stop)?;
            let mut proof_keys = base
                .certificate
                .as_ref()
                .map_or_else(KeySupports::new, |certificate| certificate.supports.clone());
            proof_keys.retain(|key, supports| retain_untouched(key, supports, &touched, &pairs));
            for name in touched.keys() {
                check_stop(stop)?;
                let closure = proof.source_closure(kernel, name);
                proof.source_keys(kernel, name, &closure, &mut proof_keys);
            }
            for pair in &pairs {
                check_stop(stop)?;
                proof.pair_keys(kernel, pair, &mut proof_keys);
            }
            proof_keys
        } else {
            keys.clone()
        };
        let mut next = self.clone();
        for (name, source) in touched {
            check_stop(stop)?;
            let exists = !source.facts.is_empty() || !source.fixed.is_empty();
            next.sources.put(name, exists.then_some(source));
        }
        let certificate =
            (!proof_keys.is_empty()).then(|| Certificate::new(proof_keys, next.clone()));
        next.assessment(
            keys,
            certificate,
            base.invalid,
            base.unresolved.clone(),
            stop,
        )
        .map(Some)
    }
}

fn read_incident(
    sources: &BTreeMap<String, Source>,
    keep: impl Fn(&Premise) -> bool + Copy,
    stop: &dyn Fn() -> bool,
) -> StoreResult<ABox> {
    let mut facts = ABox::default();
    for source in sources.values() {
        for clause in source.clauses_where(keep) {
            check_stop(stop)?;
            facts.add(clause);
        }
    }
    Ok(facts)
}

fn retain_untouched(
    key: &ClashKey,
    supports: &mut BTreeSet<Support>,
    touched: &BTreeMap<String, Source>,
    pairs: &BTreeSet<(String, String)>,
) -> bool {
    match key.individuals.as_slice() {
        [source] if touched.contains_key(source) => {
            supports.retain(|support| match support {
                Support::Edge => !pairs.contains(&(source.clone(), source.clone())),
                Support::Local => key.denial == "different individuals coincide",
                _ => false,
            });
        }
        [a, b] if pairs.contains(&(a.clone(), b.clone())) => supports.clear(),
        _ => {}
    }
    !supports.is_empty()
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
