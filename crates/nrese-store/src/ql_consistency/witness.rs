//! Witness clauses for qualified existentials and partially known data values.

use std::collections::{BTreeMap, BTreeSet};

use nrese_exec::{Budget, Reservation};
use nrese_owl::{Literal, Statement, Term};
use nrese_xsd::owl::{Datatype, LiteralError, Value};

use super::Cause;
use super::admission::Reading;
use super::datatype::{self, QlDatatype};
use super::kept::{Heap, tree_bytes};
use super::kernel::{Clause, Compiled, Concept, Role};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ValueRead {
    Membership(Term, QlDatatype, bool),
    Identity(Term, Term),
}

#[derive(Debug)]
pub(super) struct Premise {
    pub clauses: Vec<Clause>,
    pub support: BTreeSet<Statement>,
    pub evidence: BTreeSet<ValueRead>,
    pub local: bool,
    pub sound: bool,
}

impl Premise {
    pub(super) fn supports_completion(&self, imports_resolved: bool) -> bool {
        self.sound && (self.local || imports_resolved)
    }

    fn join(&mut self, other: Self) {
        self.support.extend(other.support);
        self.evidence.extend(other.evidence);
        self.local &= other.local;
        self.sound &= other.sound;
    }
}

/// A fresh role limits the filler of the particular edge the inclusion requires.
pub(super) fn require(left: &Concept, role: Role, right: Concept, out: &mut Vec<Clause>) {
    match right {
        Concept::Top => out.push(Clause::IncludeClass(left.clone(), Concept::Exists(role))),
        Concept::Bottom => out.push(Clause::IncludeClass(left.clone(), Concept::Bottom)),
        _ => {
            let helper = Role::new(
                &format!("witness edge<{}, {}>", role.id(), right.id()),
                false,
            );
            out.push(Clause::IncludeClass(
                left.clone(),
                Concept::Exists(helper.clone()),
            ));
            out.push(Clause::IncludeObjectProperty(helper.clone(), role));
            out.push(Clause::IncludeClass(
                Concept::Exists(helper.inverse()),
                right,
            ));
        }
    }
}

pub(super) struct DataAssertion {
    property: String,
    source: String,
    pub(super) term: Term,
    datatype: Option<Datatype>,
    pub(super) value: Option<Value>,
    decimal_integer: Option<bool>,
    premise: Premise,
}

impl DataAssertion {
    pub(super) fn source(&self) -> &str {
        &self.source
    }

    pub(super) fn read(
        property: String,
        source: String,
        term: Term,
        literal: &Literal,
        premise: Premise,
    ) -> Option<Self> {
        let datatype = literal.datatype.as_deref().and_then(Datatype::from_iri);
        let value = match datatype
            .map(|datatype| Value::parse(&literal.lexical, datatype, literal.language.as_deref()))
        {
            Some(Ok(value)) => Some(value),
            Some(Err(LiteralError::IllTyped(_))) => return None,
            Some(Err(LiteralError::Unsupported(_))) | None => None,
        };
        // The shared parser has already checked the decimal grammar before an
        // overflow. Its fractional digits still decide integer membership.
        let decimal_integer = (datatype == Some(Datatype::Decimal) && value.is_none()).then(|| {
            literal
                .lexical
                .split_once('.')
                .is_none_or(|(_, fraction)| fraction.bytes().all(|digit| digit == b'0'))
        });
        Some(Self {
            property,
            source,
            term,
            datatype,
            value,
            decimal_integer,
            premise,
        })
    }

    pub(super) fn opaque(&self) -> bool {
        self.datatype.is_none()
    }

    pub(super) fn is_exact(&self) -> bool {
        self.value.is_some()
    }

    pub(super) fn into_clause(self) -> Clause {
        Clause::DataAssertion(
            self.property,
            self.source,
            self.value.expect("an exact value"),
        )
    }
}

/// A check asks for either read separately. An unavailable answer to one does not
/// erase the other.
pub(super) trait Evidence: std::fmt::Debug + Send + Sync {
    fn exact_reads_decided(&self) -> bool {
        false
    }

    fn member(&self, fact: &DataAssertion, expected: QlDatatype) -> Option<bool>;
    /// Two keyed values have a decided identity read, true exactly when their
    /// keys agree. An unkeyed value still needs the general evidence read.
    fn value_key<'v>(&self, term: Term, value: Option<&'v Value>) -> Option<&'v Value>;
    fn identical(
        &self,
        left: (Term, Option<&Value>),
        right: (Term, Option<&Value>),
    ) -> Option<bool>;
}

#[derive(Clone, Debug)]
pub(super) struct OwlValues;

impl Evidence for OwlValues {
    fn exact_reads_decided(&self) -> bool {
        true
    }

    fn member(&self, fact: &DataAssertion, expected: QlDatatype) -> Option<bool> {
        if expected == Datatype::Literal {
            return Some(true);
        }
        if let Some(value) = &fact.value {
            return Some(datatype::member(value, expected));
        }
        if let Some(integer) = fact.decimal_integer
            && (expected == Datatype::Integer
                || (!integer && expected == Datatype::NonNegativeInteger))
        {
            return Some(integer);
        }
        let declared = fact.datatype?;
        let known = if declared.integer_bounds().is_some() {
            if datatype::within(declared, Datatype::Integer) {
                declared
            } else {
                Datatype::Integer
            }
        } else {
            declared
        };
        if datatype::within(known, expected) {
            Some(true)
        } else {
            // Every type supported here is either nested in the requested range,
            // contains it, or is disjoint from it. Only the second needs the value.
            datatype::from_iri(&known.iri())
                .filter(|&known| !datatype::within(expected, known))
                .map(|_| false)
        }
    }

    fn value_key<'v>(&self, _term: Term, value: Option<&'v Value>) -> Option<&'v Value> {
        value
    }

    fn identical(
        &self,
        left: (Term, Option<&Value>),
        right: (Term, Option<&Value>),
    ) -> Option<bool> {
        #[cfg(test)]
        super::tests::IDENTITY_READS.with(|count| count.set(count.get() + 1));
        Some(left.1? == right.1?)
    }
}

#[derive(Default)]
struct Reads {
    yes: BTreeSet<QlDatatype>,
    no: BTreeSet<QlDatatype>,
    gap: bool,
}

impl Reads {
    fn member(&mut self, answer: Option<bool>, datatype: QlDatatype, range: bool) {
        match answer {
            Some(true) => {
                self.yes.insert(datatype);
            }
            Some(false) if range => {
                self.no.insert(datatype);
            }
            Some(false) => {}
            None => self.gap = true,
        }
    }
}

/// The value operations read the admitted schema before helper axioms are built.
pub(super) struct DataChecks {
    supers: BTreeMap<String, BTreeSet<String>>,
    ranges: BTreeMap<String, BTreeSet<Vec<QlDatatype>>>,
    disjoint: BTreeSet<(String, String)>,
    datatypes: BTreeMap<String, BTreeSet<QlDatatype>>,
}

impl Heap for DataChecks {
    fn heap(&self) -> usize {
        self.supers.heap() + self.ranges.heap() + self.disjoint.heap() + self.datatypes.heap()
    }
}

impl DataChecks {
    pub(super) fn new(premises: &[Premise], stop: &dyn Fn() -> bool) -> crate::StoreResult<Self> {
        let schema = premises
            .iter()
            .flat_map(|premise| &premise.clauses)
            .collect::<Vec<_>>();
        let Compiled { upd, rng, disd, .. } = Compiled::new(&schema, stop)?;
        let mut datatypes = BTreeMap::<String, BTreeSet<QlDatatype>>::new();
        for clause in schema {
            if let Clause::IncludeClass(left, right) | Clause::DisjointClass(left, right) = clause {
                for concept in [left, right] {
                    if let Concept::DataExists(property, range) = concept {
                        datatypes
                            .entry(property.clone())
                            .or_default()
                            .extend(range.iter().copied());
                    }
                }
            }
        }
        Ok(Self {
            supers: upd,
            ranges: rng,
            disjoint: disd,
            datatypes,
        })
    }

    #[cfg(test)]
    pub(super) fn read(
        &self,
        reading: &mut Reading,
        facts: Vec<DataAssertion>,
        name: &dyn Fn(Term) -> String,
        stop: &dyn Fn() -> bool,
        evidence: &dyn Evidence,
    ) -> crate::StoreResult<()> {
        let mut sources = BTreeMap::<String, Vec<DataAssertion>>::new();
        for assertion in facts {
            sources
                .entry(assertion.source.clone())
                .or_default()
                .push(assertion);
        }
        for (source, facts) in sources {
            super::check_stop(stop)?;
            self.at_source(reading, &source, facts, evidence, name);
        }
        Ok(())
    }

    pub(super) fn at_source(
        &self,
        reading: &mut Reading,
        source: &str,
        facts: Vec<DataAssertion>,
        evidence: &dyn Evidence,
        name: &dyn Fn(Term) -> String,
    ) {
        self.at_source_within(reading, source, facts, evidence, name, None)
            .expect("unbudgeted evidence read");
    }

    pub(super) fn at_source_within(
        &self,
        reading: &mut Reading,
        source: &str,
        facts: Vec<DataAssertion>,
        evidence: &dyn Evidence,
        name: &dyn Fn(Term) -> String,
        scratch: Option<&mut Reservation<&Budget>>,
    ) -> crate::StoreResult<()> {
        data_at_source(reading, source, facts, self, evidence, name, scratch)
    }
}

fn data_at_source(
    reading: &mut Reading,
    source: &str,
    facts: Vec<DataAssertion>,
    checks: &DataChecks,
    evidence: &dyn Evidence,
    name: &dyn Fn(Term) -> String,
    mut scratch: Option<&mut Reservation<&Budget>>,
) -> crate::StoreResult<()> {
    let mut charge = |bytes| -> crate::StoreResult<()> {
        if let Some(scratch) = &mut scratch {
            scratch.charge(bytes)?;
        }
        Ok(())
    };
    charge(
        tree_bytes::<(Term, Reads)>(facts.len())
            + tree_bytes::<(Term, Vec<DataAssertion>)>(facts.len())
            + 2 * facts.len() * size_of::<DataAssertion>(),
    )?;
    for fact in &facts {
        charge(
            2 * (fact.premise.heap() + fact.property.heap() + fact.value.heap())
                + checks.supers.get(&fact.property).map_or(0, Heap::heap),
        )?;
    }
    let mut reads = BTreeMap::<Term, Reads>::new();
    let mut identities = BTreeSet::new();
    let supers = facts
        .iter()
        .map(|fact| {
            checks
                .supers
                .get(&fact.property)
                .cloned()
                .unwrap_or_else(|| BTreeSet::from([fact.property.clone()]))
        })
        .collect::<Vec<_>>();
    for (fact, properties) in facts.iter().zip(&supers) {
        let read = reads.entry(fact.term).or_default();
        for property in properties {
            for range in checks.ranges.get(property).into_iter().flatten() {
                // Each conjunct must hold, and a known false conjunct suffices.
                for &datatype in range {
                    charge(tree_growth(&read.yes) + tree_growth(&read.no))?;
                    read.member(evidence.member(fact, datatype), datatype, true);
                }
            }
            for &datatype in checks.datatypes.get(property).into_iter().flatten() {
                charge(tree_growth(&read.yes))?;
                read.member(evidence.member(fact, datatype), datatype, false);
            }
        }
    }
    if !checks.disjoint.is_empty() {
        charge(
            tree_bytes::<(&str, BTreeSet<&str>)>(checks.disjoint.len())
                + checks.disjoint.len() * tree_bytes::<&str>(1)
                + tree_bytes::<(&Value, Vec<usize>)>(facts.len())
                + 3 * facts.len() * size_of::<usize>(),
        )?;
        let mut disjoint = BTreeMap::<&str, BTreeSet<&str>>::new();
        for (left, right) in &checks.disjoint {
            disjoint.entry(left).or_default().insert(right);
        }
        let mut groups = BTreeMap::<&Value, Vec<usize>>::new();
        let mut unkeyed = Vec::new();
        for (index, fact) in facts.iter().enumerate() {
            if !supers[index]
                .iter()
                .any(|property| disjoint.contains_key(property.as_str()))
            {
                continue;
            }
            if let Some(key) = evidence.value_key(fact.term, fact.value.as_ref()) {
                groups.entry(key).or_default().push(index);
            } else {
                unkeyed.push(index);
            }
        }
        let mut property_pairs = BTreeMap::new();
        let mut read_pair = |i: usize, j: usize| -> crate::StoreResult<()> {
            #[cfg(test)]
            super::tests::DATA_IDENTITY_PAIRS.with(|count| count.set(count.get() + 1));
            let (i, j) = (i.min(j), i.max(j));
            let (left, right) = (&facts[i], &facts[j]);
            if left.term == right.term {
                return Ok(());
            }
            let properties = (left.property.as_str(), right.property.as_str());
            if !property_pairs.contains_key(&properties) {
                charge(tree_bytes::<((&str, &str), bool)>(1))?;
            }
            if !*property_pairs.entry(properties).or_insert_with(|| {
                supers[i].iter().any(|a| {
                    disjoint.get(a.as_str()).is_some_and(|partners| {
                        supers[j].iter().any(|b| partners.contains(b.as_str()))
                    })
                })
            }) {
                return Ok(());
            }
            match evidence.identical(
                (left.term, left.value.as_ref()),
                (right.term, right.value.as_ref()),
            ) {
                Some(true) => {
                    let pair = (left.term.min(right.term), left.term.max(right.term));
                    if !identities.contains(&pair) {
                        charge(tree_growth(&identities))?;
                        identities.insert(pair);
                    }
                }
                Some(false) => {}
                None => {
                    reads.entry(left.term).or_default().gap = true;
                    reads.entry(right.term).or_default().gap = true;
                }
            }
            Ok(())
        };
        for group in groups.values() {
            for (offset, &i) in group.iter().enumerate() {
                for &j in &group[offset + 1..] {
                    read_pair(i, j)?;
                }
            }
        }
        for (offset, &i) in unkeyed.iter().enumerate() {
            for &j in groups.values().flatten().chain(&unkeyed[offset + 1..]) {
                read_pair(i, j)?;
            }
        }
    }
    for fact in &facts {
        if reads[&fact.term].gap {
            let cause = if fact.opaque() {
                Cause::UnknownDatatype
            } else {
                Cause::Unsupported
            };
            reading.omissions.value_gap(fact.term, cause);
        }
    }
    let mut by_term: BTreeMap<Term, Vec<DataAssertion>> = BTreeMap::new();
    for fact in facts {
        by_term.entry(fact.term).or_default().push(fact);
    }
    while let Some((term, mut assertions)) = by_term.pop_first() {
        let mut group = BTreeSet::from([term]);
        let mut found = true;
        while found {
            found = false;
            for &(left, right) in &identities {
                if group.contains(&left) {
                    found |= group.insert(right);
                } else if group.contains(&right) {
                    found |= group.insert(left);
                }
            }
        }
        assertions.extend(
            group
                .iter()
                .filter_map(|term| by_term.remove(term))
                .flatten(),
        );
        let membership = group.iter().flat_map(|&term| {
            let read = &reads[&term];
            read.yes
                .iter()
                .map(move |&datatype| ValueRead::Membership(term, datatype, true))
                .chain(
                    read.no
                        .iter()
                        .map(move |&datatype| ValueRead::Membership(term, datatype, false)),
                )
        });
        let same_value = identities
            .iter()
            .filter(|(left, _)| group.contains(left))
            .map(|&(left, right)| ValueRead::Identity(left, right));
        let evidence = membership.chain(same_value).collect::<BTreeSet<_>>();
        if assertions
            .iter()
            .any(|fact| reads[&fact.term].gap || fact.value.is_none())
        {
            reading.premises.push(translate(
                source,
                group.into_iter().map(name).collect(),
                assertions,
                evidence,
            ));
        } else {
            for mut fact in assertions {
                let value = fact.value.take().expect("the value is represented");
                fact.premise
                    .clauses
                    .push(Clause::DataAssertion(fact.property, fact.source, value));
                fact.premise.evidence.extend(evidence.iter().cloned());
                reading.premises.push(fact.premise);
            }
        }
    }
    Ok(())
}

fn tree_growth<T>(set: &BTreeSet<T>) -> usize {
    tree_bytes::<T>(set.len() + 1) - tree_bytes::<T>(set.len())
}

fn translate(
    source: &str,
    terms: BTreeSet<String>,
    facts: Vec<DataAssertion>,
    evidence: BTreeSet<ValueRead>,
) -> Premise {
    let property = format!("witness data property<{source:?}, {terms:?}>");
    let owner = Concept::Named(format!("witness data source<{source:?}, {terms:?}>"));
    let mut premise = Premise {
        clauses: Vec::new(),
        support: BTreeSet::new(),
        evidence,
        local: true,
        sound: true,
    };
    for fact in facts {
        premise
            .clauses
            .push(Clause::IncludeDataProperty(property.clone(), fact.property));
        premise.join(fact.premise);
    }
    for read in &premise.evidence {
        match *read {
            ValueRead::Membership(_, datatype, true) => {
                premise
                    .clauses
                    .push(Clause::DataRange(property.clone(), vec![datatype]));
            }
            ValueRead::Membership(_, datatype, false) => {
                let absent = Concept::DataExists(property.clone(), vec![datatype]);
                premise
                    .clauses
                    .push(Clause::IncludeClass(absent, Concept::Bottom));
            }
            ValueRead::Identity(..) => {}
        }
    }
    premise
        .clauses
        .push(Clause::ClassAssertion(owner.clone(), source.to_owned()));
    premise.clauses.push(Clause::IncludeClass(
        owner,
        Concept::DataExists(property, vec![Datatype::Literal]),
    ));
    premise
}
