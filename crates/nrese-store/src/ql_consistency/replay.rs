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

    pub(super) fn fixed_atoms(
        &self,
        key: &str,
        proof: bool,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<BTreeSet<Atom>> {
        let name = source_name(key);
        let mut atoms = BTreeSet::new();
        for clause in self.fixed_clauses(key, proof) {
            check_stop(stop)?;
            if subjects(clause).any(|source| source == name) {
                atoms.extend(Atom::at(clause, name).into_iter().flatten());
            }
        }
        Ok(atoms)
    }

    pub(super) fn source_keys(
        &self,
        source: &Source,
        key: &str,
        proof: bool,
        keys: &mut KeySupports,
        stop: &dyn Fn() -> bool,
        countdown: &mut Countdown<'_>,
    ) -> StoreResult<()> {
        let compiled = self.kernel(proof);
        let fixed = self.fixed_atoms(key, proof, stop)?;
        if fixed.is_empty() && source.atoms.is_empty() {
            return Ok(());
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
            source.closure.as_ref()
        };
        ABox::keys_at(compiled, key, closure, atoms(), keys, countdown)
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

    pub(super) fn close(
        &self,
        source: &mut Source,
        key: &str,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<()> {
        #[cfg(test)]
        super::hub_tests::CLOSURE_REBUILDS.with(|count| count.set(count.get() + 1));
        let fixed = self.fixed_atoms(key, false, stop)?;
        source.closure = Arc::new(ABox::closure_of(
            self.kernel(false),
            source.atoms.keys().chain(&fixed),
        ));
        Ok(())
    }

    pub(super) fn data_seeds_survive(
        &self,
        source: &Source,
        mut removed: BTreeSet<Concept>,
    ) -> bool {
        // A remaining direct witness suffices to keep the closure. Limit the
        // search to the ordinary-source bound before taking the rebuild path.
        for atom in source.atoms.keys().take(self.schema.hub_degree) {
            if let Atom::Data(property, value) = atom {
                for seed in self.schema.compiled.data_seeds(property, value) {
                    removed.remove(&seed);
                }
                if removed.is_empty() {
                    return true;
                }
            }
        }
        false
    }

    fn fixed_degree(&self, key: &str) -> usize {
        self.schema
            .fixed
            .at(key)
            .flat_map(|p| &p.support)
            .collect::<BTreeSet<_>>()
            .len()
    }

    fn incident_facts<'a>(
        &'a self,
        at: &'a Snapshot,
        name: &'a str,
        stop: &'a dyn Fn() -> bool,
    ) -> impl Iterator<Item = StoreResult<(Statement, Clause)>> + use<'a> {
        let different = at.lookup(owl::DIFFERENT_FROM.into());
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
            .filter_map(move |quad| {
                if let Err(error) = check_stop(stop) {
                    return Some(Err(error));
                }
                if quad.subject != id && !self.incoming_fact(quad.predicate, different) {
                    return None;
                }
                let stmt = statement(quad);
                let clause = map_fact(
                    &self.schema.guard,
                    stmt,
                    &|term| at.decode(term),
                    Some((id, name)),
                )?;
                let incident = subjects(&clause).any(|subject| subject == name);
                incident.then_some(Ok((stmt, clause)))
            })
        })
    }

    fn incoming_fact(&self, predicate: TermId, different: Option<TermId>) -> bool {
        different == Some(predicate)
            || self
                .schema
                .guard
                .replay_property(predicate.raw())
                .is_some_and(|(_, data)| !data)
    }

    pub(super) fn read_atoms(
        &self,
        at: &Snapshot,
        name: &str,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<BTreeSet<Atom>> {
        let mut atoms = BTreeSet::new();
        for fact in self.incident_facts(at, name, stop) {
            let (_, clause) = fact?;
            atoms.extend(Atom::at(&clause, name).into_iter().flatten());
        }
        Ok(atoms)
    }

    pub(super) fn read_source(
        &self,
        at: &Snapshot,
        key: &str,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Source> {
        #[cfg(test)]
        super::hub_tests::SOURCE_READS.with(|count| count.set(count.get() + 1));
        let name = source_name(key);
        let mut source = Source {
            degree: self.fixed_degree(key),
            ..Source::default()
        };
        for fact in self.incident_facts(at, name, stop) {
            let (_, clause) = fact?;
            source.record(name, &clause);
        }
        self.close(&mut source, key, stop)?;
        Ok(source)
    }

    pub(super) fn data_write_is_safe(
        &self,
        at: &Snapshot,
        key: &str,
        source: &Source,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<bool> {
        Ok(self
            .read_data(at, key, source, stop, true)?
            .is_some_and(|reading| {
                reading.omissions.causes.is_empty()
                    && reading
                        .premises
                        .iter()
                        .all(|premise| premise.clauses.iter().all(Clause::abox))
            }))
    }

    fn read_data(
        &self,
        at: &Snapshot,
        key: &str,
        source: &Source,
        stop: &dyn Fn() -> bool,
        require_complete: bool,
    ) -> StoreResult<Option<Reading>> {
        let name = source_name(key);
        let Some(id) = source_id(at, name) else {
            return Ok(Some(Reading::default()));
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
                let fact = data(property, name, stmt, &decode)
                    .filter(|_| self.schema.guard.term_is_clear(stmt.triple[2]));
                if require_complete && fact.is_none() {
                    return Ok(None);
                }
                facts.extend(fact);
            }
        }
        if facts.is_empty() {
            return Ok(Some(Reading::default()));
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
        Ok(Some(reading))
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
        scratch: Option<&Budget>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<KeySupports> {
        let mut keys = KeySupports::new();
        let mut countdown = Countdown::new(stop)?;
        self.kernel(proof).schema_keys(&mut keys, &mut countdown)?;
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
        let different = at.lookup(owl::DIFFERENT_FROM.into());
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
            let mut binding = scratch.map(Reservation::new);
            while let Some((quad, from_incoming)) = outgoing
                .next_if(|q| q.subject == id)
                .map(|q| (q, false))
                .or_else(|| incoming.next_if(|q| q.object == id).map(|q| (q, true)))
            {
                check_stop(stop)?;
                if (!from_incoming
                    || (quad.subject != id && self.incoming_fact(quad.predicate, different)))
                    && let Some(name) = &name
                    && let Some(clause) = map_fact(
                        &self.schema.guard,
                        statement(quad),
                        &decode,
                        Some((id, name)),
                    )
                    && subjects(&clause).any(|subject| subject == name)
                {
                    charge_fact(&mut binding, &clause)?;
                    source.record(name, &clause);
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
                    &mut binding,
                    stop,
                    &mut countdown,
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
                &mut scratch.map(Reservation::new),
                stop,
                &mut countdown,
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
        binding: &mut Option<Reservation<&Budget>>,
        stop: &dyn Fn() -> bool,
        countdown: &mut Countdown<'_>,
    ) -> StoreResult<()> {
        let name = source_name(key);
        for clause in self.fixed_clauses(key, proof) {
            check_stop(stop)?;
            charge_fact(binding, clause)?;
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
        pairs.edge_keys(self.kernel(proof), keys, stop, countdown)?;
        if !source.atoms.is_empty() || self.schema.fixed.sources.contains_key(key) {
            if !proof {
                self.close(&mut source, key, stop)?;
            }
            self.source_keys(&source, key, proof, keys, stop, countdown)?;
        }
        if !proof {
            source.degree += self.fixed_degree(key);
            if source.degree > self.schema.hub_degree {
                source.atoms.retain(&mut |bytes| charge.take(bytes))?;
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
            for fact in self.incident_facts(at, name, &|| false) {
                let (stmt, clause) = fact.expect("uninterrupted evidence read");
                statements.insert(stmt);
                source.record(name, &clause);
            }
            let reading = self
                .read_data(at, key, &source, &|| false, false)
                .expect("uninterrupted evidence read")
                .expect("partial evidence reads are retained");
            reads.extend(
                reading
                    .premises
                    .into_iter()
                    .filter(|premise| {
                        premise
                            .support
                            .iter()
                            .any(|stmt| !self.schema.guard.locked.contains(&stmt.triple))
                    })
                    .flat_map(|premise| premise.evidence),
            );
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

fn charge_fact(binding: &mut Option<Reservation<&Budget>>, clause: &Clause) -> StoreResult<()> {
    if let Some(binding) = binding {
        // A local atom and its closure entry, and the pair's endpoints and
        // role if this binding owns the edge.
        let charge = binding.charge(4 * (tree_entry::<(Atom, usize)>() + clause.heap()));
        #[cfg(test)]
        if charge.is_err() {
            super::super::tests::BINDING_REFUSALS.with(|count| count.set(count.get() + 1));
        }
        charge?;
    }
    Ok(())
}
