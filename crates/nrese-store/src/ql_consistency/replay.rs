//! Reproduce the admitted source and pair inputs from the asserted indexes.

use nrese_engine::{QuadPattern, ReadModel, quad::Permutation};
use nrese_rdf::NamedNodeRef;

use super::*;

pub(super) fn source_name(key: &str) -> &str {
    let name = &key[1..key.len() - 1];
    name.strip_prefix('<')
        .and_then(|name| name.strip_suffix('>'))
        .unwrap_or(name)
}

fn source_id(at: &Snapshot, name: &str) -> Option<TermId> {
    at.lookup(NamedNodeRef::new(name).ok()?.into())
}

fn scan<'a>(
    at: &'a Snapshot,
    order: Permutation,
    pattern: QuadPattern,
) -> impl Iterator<Item = EncodedQuad> + use<'a> {
    at.scan_sorted_in(ReadModel::Asserted, &pattern, order)
        .expect("the asserted index has both incidence orders")
}

impl State {
    pub(super) fn fixed_clauses<'a>(
        &'a self,
        key: &str,
        proof: bool,
    ) -> impl Iterator<Item = &'a Clause> {
        self.schema
            .fixed
            .at(key)
            .filter(move |premise| {
                !proof || premise.supports_completion(self.schema.imports_resolved)
            })
            .flat_map(|premise| &premise.clauses)
    }

    fn fixed_atoms(&self, key: &str, proof: bool) -> BTreeSet<Atom> {
        let name = source_name(key);
        self.fixed_clauses(key, proof)
            .filter(|clause| subjects(clause).any(|source| source == name))
            .flat_map(|clause| Atom::at(clause, name).into_iter().flatten())
            .collect()
    }

    pub(super) fn source_keys(
        &self,
        source: &Source,
        key: &str,
        proof: bool,
        keys: &mut KeySupports,
    ) {
        let compiled = self.kernel(proof);
        let fixed = self.fixed_atoms(key, proof);
        if fixed.is_empty() && source.atoms.is_empty() {
            return;
        }
        let atoms = || {
            source
                .atoms
                .keys()
                .filter(|atom| !fixed.contains(atom))
                .chain(&fixed)
        };
        let proof_closure;
        let closure = if proof {
            proof_closure = ABox::closure_of(compiled, atoms());
            &proof_closure
        } else {
            &source.closure
        };
        ABox::keys_at(compiled, key, closure, atoms(), keys);
    }

    pub(super) fn kernel(&self, proof: bool) -> &Compiled {
        if proof {
            self.schema
                .proof_kernel
                .as_ref()
                .unwrap_or(&self.schema.compiled)
        } else {
            &self.schema.compiled
        }
    }

    pub(super) fn close(&self, source: &mut Source, key: &str) {
        let fixed = self.fixed_atoms(key, false);
        source.closure = ABox::closure_of(self.kernel(false), source.atoms.keys().chain(&fixed));
    }

    fn fixed_degree(&self, key: &str) -> usize {
        self.schema
            .fixed
            .at(key)
            .flat_map(|p| &p.support)
            .collect::<BTreeSet<_>>()
            .len()
    }

    fn incident<'a>(
        &self,
        at: &'a Snapshot,
        name: &str,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a> {
        source_id(at, name).into_iter().flat_map(move |id| {
            scan(
                at,
                Permutation::Spog,
                QuadPattern {
                    subject: Some(id),
                    ..QuadPattern::all()
                },
            )
            .chain(
                scan(
                    at,
                    Permutation::Ospg,
                    QuadPattern {
                        object: Some(id),
                        ..QuadPattern::all()
                    },
                )
                .filter(move |quad| quad.subject != id),
            )
        })
    }

    pub(super) fn read_source(
        &self,
        at: &Snapshot,
        key: &str,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Source> {
        let name = source_name(key);
        let mut source = Source {
            degree: self.fixed_degree(key),
            ..Source::default()
        };
        for quad in self.incident(at, name) {
            check_stop(stop)?;
            if let Some(clause) = self.fact(statement(quad), &|id| at.decode(id))
                && subjects(&clause).any(|subject| subject == name)
            {
                source.insert(name, &clause);
            }
        }
        self.close(&mut source, key);
        Ok(source)
    }

    pub(super) fn read_data(
        &self,
        at: &Snapshot,
        key: &str,
        source: &Source,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<BTreeSet<ValueRead>>> {
        let name = source_name(key);
        let Some(id) = source_id(at, name) else {
            return Ok(Some(BTreeSet::new()));
        };
        let properties: BTreeSet<_> = source
            .atoms
            .keys()
            .filter_map(|atom| match atom {
                Atom::Data(property, _) => Some(property.as_str()),
                _ => None,
            })
            .collect();
        let mut facts = Vec::new();
        let decode = |id| at.decode(id);
        for property in properties {
            let predicate = source_id(at, property).expect("an editable data property");
            let pattern = QuadPattern {
                subject: Some(id),
                predicate: Some(predicate),
                ..QuadPattern::all()
            };
            for quad in scan(at, Permutation::Spog, pattern) {
                check_stop(stop)?;
                let stmt = statement(quad);
                if self.schema.guard.locked.contains(&stmt.triple)
                    || !replayable_graph(stmt.graph, &decode)
                {
                    continue;
                }
                let Some(fact) = data(property, name, stmt, &decode)
                    .filter(|_| self.schema.guard.term_is_clear(stmt.triple[2]))
                else {
                    return Ok(None);
                };
                facts.push(fact);
            }
        }
        if facts.is_empty() {
            return Ok(Some(BTreeSet::new()));
        }
        // An editable value's evidence can also refer to a fixed exact value.
        // Replay those reads before filtering out fixed-only evidence.
        for premise in self.schema.fixed.at(key) {
            for clause in &premise.clauses {
                let Clause::DataAssertion(property, owner, value) = clause else {
                    continue;
                };
                if owner != name {
                    continue;
                }
                let Some(predicate) = source_id(at, property) else {
                    continue;
                };
                for &stmt in &premise.support {
                    check_stop(stop)?;
                    if stmt.triple[0] == id.raw()
                        && stmt.triple[1] == predicate.raw()
                        && let Some(fact) = data(property, name, stmt, &decode)
                        && fact.value.as_ref() == Some(value)
                    {
                        facts.push(fact);
                    }
                }
            }
        }
        let mut reading = Reading::default();
        self.schema.data_checks.at_source(
            &mut reading,
            name,
            facts,
            self.schema.evidence.as_ref(),
            &|term| {
                decode(TermId::from_raw(term))
                    .expect("a statement's term")
                    .to_string()
            },
        );
        if !reading.omissions.causes.is_empty()
            || reading
                .premises
                .iter()
                .any(|p| p.clauses.iter().any(|c| !c.abox()))
        {
            return Ok(None);
        }
        Ok(Some(
            reading
                .premises
                .into_iter()
                .filter(|p| {
                    p.support
                        .iter()
                        .any(|stmt| !self.schema.guard.locked.contains(&stmt.triple))
                })
                .flat_map(|p| p.evidence)
                .collect(),
        ))
    }

    pub(super) fn pair_facts(
        &self,
        at: &Snapshot,
        facts: &mut ABox,
        pair: &(String, String),
        endpoints: Option<Endpoints>,
        proof: bool,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<()> {
        if let Some([a, b]) = endpoints {
            for (subject, object) in [(a, b), (b, a)]
                .into_iter()
                .take(if a == b { 1 } else { 2 })
            {
                for quad in scan(
                    at,
                    Permutation::Ospg,
                    QuadPattern {
                        subject: Some(subject),
                        object: Some(object),
                        ..QuadPattern::all()
                    },
                ) {
                    check_stop(stop)?;
                    if let Some(Clause::ObjectAssertion(property, a, b)) =
                        self.fact(statement(quad), &|id| at.decode(id))
                    {
                        facts.add_edge(&property, &a, &b);
                    }
                }
            }
        }
        let (left, right) = (source_name(&pair.0), source_name(&pair.1));
        for clause in self.fixed_clauses(&pair.0, proof) {
            if let Clause::ObjectAssertion(property, a, b) = clause
                && ((a == left && b == right) || (a == right && b == left))
            {
                check_stop(stop)?;
                facts.add_edge(property, a, b);
            }
        }
        Ok(())
    }

    pub(super) fn question_pair(at: &Snapshot, a: &str, b: &str) -> Option<Endpoints> {
        Some([source_id(at, a)?, source_id(at, b)?])
    }

    pub(super) fn stream(
        &mut self,
        at: &Snapshot,
        proof: bool,
        charge: &mut BuildCharge,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<KeySupports> {
        let mut keys = KeySupports::new();
        self.kernel(proof).schema_keys(&mut keys);
        let mut fixed = BTreeMap::new();
        let mut virtual_sources = Vec::new();
        for key in self.schema.fixed.sources.keys() {
            if let Some(id) = source_id(at, source_name(key)) {
                fixed.insert(id, key.clone());
            } else {
                virtual_sources.push(key.clone());
            }
        }
        let mut fixed = fixed.into_iter().peekable();
        let mut outgoing = scan(at, Permutation::Spog, QuadPattern::all()).peekable();
        let mut incoming = scan(at, Permutation::Ospg, QuadPattern::all()).peekable();
        let decode = |id| at.decode(id);
        while let Some(id) = outgoing
            .peek()
            .map(|q| q.subject)
            .into_iter()
            .chain(incoming.peek().map(|q| q.object))
            .chain(fixed.peek().map(|(id, _)| *id))
            .min()
        {
            check_stop(stop)?;
            let name = (id.kind() == TermKind::Iri)
                .then(|| iri(&decode, id.raw()))
                .flatten();
            let key = fixed
                .next_if(|(fixed_id, _)| *fixed_id == id)
                .map(|(_, key)| key)
                .or_else(|| name.as_deref().map(singleton));
            let mut source = Source::default();
            let mut pairs = ABox::default();
            while let Some((quad, from_incoming)) = outgoing
                .next_if(|q| q.subject == id)
                .map(|q| (q, false))
                .or_else(|| incoming.next_if(|q| q.object == id).map(|q| (q, true)))
            {
                check_stop(stop)?;
                if !(from_incoming && quad.subject == id)
                    && let Some(name) = &name
                    && let Some(clause) = self.fact(statement(quad), &decode)
                    && subjects(&clause).any(|subject| subject == name)
                {
                    source.insert(name, &clause);
                    if let Clause::ObjectAssertion(property, a, b) = &clause
                        && id <= quad.subject
                        && id <= quad.object
                    {
                        pairs.add_edge(property, a, b);
                    }
                }
            }
            if let Some(key) = key {
                self.stream_source(
                    at,
                    &key,
                    Some(id),
                    source,
                    pairs,
                    proof,
                    &mut keys,
                    charge,
                    stop,
                )?;
            }
        }
        for key in virtual_sources {
            check_stop(stop)?;
            self.stream_source(
                at,
                &key,
                None,
                Source::default(),
                ABox::default(),
                proof,
                &mut keys,
                charge,
                stop,
            )?;
        }
        Ok(keys)
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_source(
        &mut self,
        at: &Snapshot,
        key: &str,
        id: Option<TermId>,
        mut source: Source,
        mut pairs: ABox,
        proof: bool,
        keys: &mut KeySupports,
        charge: &mut BuildCharge,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<()> {
        let name = source_name(key);
        for clause in self.fixed_clauses(key, proof) {
            check_stop(stop)?;
            match clause {
                Clause::ObjectAssertion(property, a, b) => {
                    let other = if a == name { b } else { a };
                    if (id, name) <= (source_id(at, other), other.as_str()) {
                        pairs.add_edge(property, a, b);
                    }
                }
                Clause::Different(..) => pairs.add(clause),
                _ => {}
            }
        }
        pairs.edge_keys(self.kernel(proof), keys, stop)?;
        if !proof {
            self.close(&mut source, key);
        }
        self.source_keys(&source, key, proof, keys);
        if !proof {
            source.degree += self.fixed_degree(key);
            if source.degree > self.schema.hub_degree {
                source.data_reads = self.read_data(at, key, &source, stop)?.unwrap_or_default();
                source.kept = Some(Arc::new(charge.take(source.kept_bytes(key))?));
                self.sources.put(key.to_owned(), Some(source));
            }
        }
        Ok(())
    }

    pub(in crate::ql_consistency) fn certificate_evidence(
        &self,
        at: &Snapshot,
        key: &ClashKey,
    ) -> CertificateEvidence {
        let mut statements = self.schema.schema_statements.clone();
        let mut reads = self.schema.fixed_reads.clone();
        for key in &key.individuals {
            let name = source_name(key);
            let mut source = Source::default();
            for quad in self.incident(at, name) {
                let stmt = statement(quad);
                if let Some(clause) = self.fact(stmt, &|id| at.decode(id))
                    && subjects(&clause).any(|subject| subject == name)
                {
                    statements.insert(stmt);
                    source.insert(name, &clause);
                }
            }
            if let Some(read) = self
                .read_data(at, key, &source, &|| false)
                .expect("uninterrupted evidence read")
            {
                reads.extend(read);
            }
            for premise in self
                .schema
                .fixed
                .at(key)
                .filter(|p| p.supports_completion(self.schema.imports_resolved))
            {
                statements.extend(premise.support.iter().copied());
                reads.extend(premise.evidence.iter().cloned());
            }
        }
        (statements, reads)
    }
}
