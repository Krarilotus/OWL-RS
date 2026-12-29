//! Data ranges as sets of values: each of the ontology's data ranges (and those the
//! engine adds: complements, a literal's singleton) evaluated once into `nrese-xsd`'s
//! value sets.
//!
//! Where a range can't be decided exactly, it is evaluated twice: a superset (`over`) and
//! a subset (`under`), each the right way round under complements. A clash found with the
//! supersets is a clash; a model found where a superset was used is no answer. Why it
//! isn't exact is one of two kinds:
//!
//! - `approximate`: the input isn't OWL 2 DL, or uses what the specification lets an
//!   implementation leave out: a datatype outside the map and not defined, a facet outside
//!   the datatype's facet space or a pattern that isn't a regular expression (*OWL 2
//!   Structural Specification* §11.2, §7.5); a cyclic datatype definition (§11.2); a
//!   literal whose value isn't represented here (a number past 128 bits, more than 18
//!   fractional digits of a second: §4 asks only for XML Schema's minimal lexical forms;
//!   an XML literal not decided);
//! - `limited`: a resource limit: two sets that together combine more patterns and
//!   language ranges than one set of values does (`MAX_PATTERNS`), each kind of text
//!   apart.
//!
//! The data domain holds the map's values and may hold others (*OWL 2 Direct Semantics*
//! §2.2: `rdfs:Literal` is the whole domain, each datatype a part of it). The sets hold the
//! map's values only, so beside them a range says whether it may hold values outside the map
//! (`foreign_over`) and whether it holds every such value (`foreign_under`): a datatype of
//! the map holds none, `rdfs:Literal` all, a complement those its operand doesn't certainly
//! hold, and a datatype outside the map, or an enumeration of a literal of one or of an
//! ill-typed one, may hold some.
//! So a range with no value of the map may still have values, and one that holds every value
//! of the map may still miss a value outside it.

use std::collections::HashMap;

use nrese_exec::Stop;
use nrese_owl::{
    DataRange, DataTerms, Interner, Normalised, NormalisedData, Ontology, Poll, RangeId, Term,
};
use nrese_xsd::owl::{Datatype, Facet, LiteralError, Value, ValueSet, facet};

/// A data range's values: exactly (`over == under`), or between two sets.
#[derive(Debug, Clone)]
pub struct Eval {
    pub over: ValueSet,
    pub under: ValueSet,
    /// Why it isn't exact, if what it is is outside OWL 2 DL (or what the specification
    /// lets an implementation leave out).
    pub approximate: Option<String>,
    /// Why it isn't exact, if a resource limit is.
    pub limited: Option<String>,
    /// Beside `over`: whether it may hold values outside the map (another map's, which a
    /// datatype outside this one may have).
    pub foreign_over: bool,
    /// Beside `under`: whether it holds every value outside the map.
    pub foreign_under: bool,
}

/// Why two sets aren't combined.
pub const TOO_MANY_PATTERNS: &str =
    "a combination of more patterns and language ranges than one set of values holds";

impl Eval {
    fn exact(set: ValueSet) -> Self {
        Self {
            under: set.clone(),
            over: set,
            approximate: None,
            limited: None,
            foreign_over: false,
            foreign_under: false,
        }
    }

    /// `rdfs:Literal`: every value, under every map.
    fn every_value() -> Self {
        Self {
            foreign_over: true,
            foreign_under: true,
            ..Self::exact(ValueSet::all())
        }
    }

    /// Nothing known: every value of the map at most, and values outside it, none certainly.
    fn unknown(why: String) -> Self {
        Self {
            over: ValueSet::all(),
            under: ValueSet::empty(),
            approximate: Some(why),
            limited: None,
            foreign_over: true,
            foreign_under: false,
        }
    }

    pub fn is_exact(&self) -> bool {
        self.approximate.is_none() && self.limited.is_none()
    }

    fn combines(&self, other: &Eval) -> bool {
        self.over.combines(&other.over) && self.under.combines(&other.under)
    }

    /// The intersection; past `MAX_PATTERNS`, which only the map's texts have, bounded by
    /// this one's superset and the empty subset.
    fn and(self, other: &Eval) -> Self {
        let approximate = self
            .approximate
            .clone()
            .or_else(|| other.approximate.clone());
        let limited = self.limited.clone().or_else(|| other.limited.clone());
        if !self.combines(other) {
            return Self {
                over: self.over,
                under: ValueSet::empty(),
                approximate,
                limited: Some(TOO_MANY_PATTERNS.into()),
                foreign_over: self.foreign_over && other.foreign_over,
                foreign_under: self.foreign_under && other.foreign_under,
            };
        }
        Self {
            over: self.over.intersection(&other.over),
            under: self.under.intersection(&other.under),
            approximate,
            limited,
            foreign_over: self.foreign_over && other.foreign_over,
            foreign_under: self.foreign_under && other.foreign_under,
        }
    }

    /// The union; past `MAX_PATTERNS`, bounded by every value of the map and this one's
    /// subset.
    fn or(self, other: &Eval) -> Self {
        let approximate = self
            .approximate
            .clone()
            .or_else(|| other.approximate.clone());
        let limited = self.limited.clone().or_else(|| other.limited.clone());
        if !self.combines(other) {
            return Self {
                over: ValueSet::all(),
                under: self.under,
                approximate,
                limited: Some(TOO_MANY_PATTERNS.into()),
                foreign_over: self.foreign_over || other.foreign_over,
                foreign_under: self.foreign_under || other.foreign_under,
            };
        }
        Self {
            over: self.over.union(&other.over),
            under: self.under.union(&other.under),
            approximate,
            limited,
            foreign_over: self.foreign_over || other.foreign_over,
            foreign_under: self.foreign_under || other.foreign_under,
        }
    }

    /// The complement: what this one certainly holds, it certainly doesn't, and the other
    /// way round, outside the map as within it.
    pub fn not(&self) -> Self {
        Self {
            over: self.under.complement(),
            under: self.over.complement(),
            approximate: self.approximate.clone(),
            limited: self.limited.clone(),
            foreign_over: !self.foreign_under,
            foreign_under: !self.foreign_over,
        }
    }

    /// Whether it has no value under any map: none of the map's, and none outside it.
    pub fn is_empty(&self) -> bool {
        self.over.is_empty() && !self.foreign_over
    }

    /// Whether it holds every value under every map: all of the map's, and every value
    /// outside it.
    pub fn holds_every_value(&self) -> bool {
        self.foreign_under && self.under.complement().is_empty()
    }
}

/// The data ranges of a program, evaluated.
#[derive(Debug, Clone, Default)]
pub struct Ranges {
    table: Interner<DataRange>,
    data: DataTerms,
    /// Datatype definitions: a datatype is its range.
    definitions: HashMap<Term, RangeId>,
    evals: Vec<Eval>,
}

impl Ranges {
    /// The ranges of `normalised` (of `ontology`), with its literals and definitions.
    pub fn new(ontology: &Ontology, normalised: &Normalised) -> Self {
        Self::new_within(ontology, normalised, &mut Poll::unstopped()).expect("never stops")
    }

    /// [`Self::new`], each range, term and definition copied a unit of `poll`'s.
    pub fn new_within(
        ontology: &Ontology,
        normalised: &Normalised,
        poll: &mut Poll<'_>,
    ) -> Result<Self, Stop> {
        Ok(Self {
            table: normalised.ranges.cloned_within(poll)?,
            data: ontology.data.cloned_within(poll)?,
            definitions: poll.collect(normalised.definitions.iter().copied())?,
            evals: Vec::new(),
        })
    }

    /// The ranges of `normalised` with only the literals they name: for a reader of the
    /// ranges alone (the upper bound), not a copy of every literal the input asserts.
    pub(crate) fn of_ranges<A>(data: &DataTerms, normalised: &NormalisedData<A>) -> Self {
        let table = normalised
            .ranges
            .cloned_within(&mut Poll::unstopped())
            .expect("never stops");
        let definitions = normalised.definitions.iter().copied().collect();
        let mut ranges = Self::from_parts(table, DataTerms::default(), definitions);
        ranges.data.iris = data.iris.clone();
        for id in 0..normalised.ranges.len() as u32 {
            let named: Vec<Term> = match normalised.ranges.get(id) {
                DataRange::OneOf(values) => values.clone(),
                DataRange::Restriction(_, facets) => facets.iter().map(|&(_, v)| v).collect(),
                _ => continue,
            };
            let literals = named
                .into_iter()
                .filter_map(|t| Some((t, data.literals.get(&t)?.clone())));
            ranges.data.literals.extend(literals);
        }
        ranges
    }

    /// Ranges from their parts (the theory's tests build them so).
    pub fn from_parts(
        table: Interner<DataRange>,
        data: DataTerms,
        definitions: HashMap<Term, RangeId>,
    ) -> Self {
        Self {
            table,
            data,
            definitions,
            evals: Vec::new(),
        }
    }

    pub fn intern(&mut self, range: DataRange) -> RangeId {
        RangeId(self.table.intern(range))
    }

    pub fn get(&self, id: RangeId) -> &DataRange {
        self.table.get(id.0)
    }

    /// Whether `id` is `rdfs:Literal` (every value: no constraint).
    pub fn is_literal(&self, id: RangeId) -> bool {
        matches!(self.get(id), DataRange::Literal)
    }

    /// Whether `id` is an undefined datatype that has a value under every reading.
    pub fn is_valued(&self, id: RangeId) -> bool {
        matches!(self.get(id), DataRange::Datatype(t) if !self.definitions.contains_key(t)
            && (self.data.iris.get(t))
                .is_some_and(|iri| nrese_owl::vocab::VALUED_DATATYPES.contains(&iri.as_str())))
    }

    /// Whether no clash of data values is there only for want of a value outside the map, which
    /// the theory doesn't count (`DatatypeTheory`). It could be one where every
    /// constraint on a value allows a value outside. So all of those together have to leave more
    /// values of the map than a run has nodes. Each range is asked, and its complement, which a
    /// branch may state; those that take few values away, as an enumeration's or a literal's
    /// complement, don't count: all of them together take fewer than are asked for.
    pub fn leave_room(&self) -> bool {
        let mut taken = ValueSet::empty();
        for range in &self.evals {
            for side in [range, &range.not()] {
                let takes = side.over.complement();
                if !side.foreign_over || takes.count().below(1 << 16) {
                    continue;
                }
                if !taken.combines(&takes) {
                    return false;
                }
                taken = taken.union(&takes);
            }
        }
        taken.complement().count().at_least(1 << 63)
    }

    /// Evaluates every range (call once all are interned).
    pub fn finish(&mut self) {
        self.finish_within(&mut Poll::unstopped())
            .expect("never stops")
    }

    /// [`Self::finish`], each range and each range a range's value reads a unit of `poll`'s.
    pub fn finish_within(&mut self, poll: &mut Poll<'_>) -> Result<(), Stop> {
        let mut evals: Vec<Option<Eval>> = vec![None; self.table.len()];
        for id in 0..self.table.len() as u32 {
            poll.tick(1)?;
            self.compute(RangeId(id), &mut evals, poll)?;
        }
        self.evals = poll.collect(evals.into_iter().map(|e| e.expect("evaluated")))?;
        Ok(())
    }

    pub fn eval(&self, id: RangeId) -> &Eval {
        &self.evals[id.0 as usize]
    }

    /// The value of the literal `term`.
    pub fn value(&self, term: Term) -> Result<Value, String> {
        self.read(term).map_err(|(why, _)| why)
    }

    /// [`Self::value`]; where there is none, why, and whether the literal surely has a value of
    /// the map all the same: its datatype is one of the map's and its form one of the
    /// datatype's, only the value isn't represented here.
    fn read(&self, term: Term) -> Result<Value, (String, bool)> {
        let unknown = |why| (why, false);
        let Some(literal) = self.data.literals.get(&term) else {
            let why = format!("term {term} isn't a literal the source gives");
            return Err(unknown(why));
        };
        let iri = literal.datatype.as_deref().ok_or_else(|| {
            unknown(format!(
                "the source gives no datatype of {:?}",
                literal.lexical
            ))
        })?;
        let datatype = Datatype::from_iri(iri)
            .ok_or_else(|| unknown(format!("{iri} isn't a datatype of the OWL 2 datatype map")))?;
        Value::parse(&literal.lexical, datatype, literal.language.as_deref()).map_err(|e| match e {
            LiteralError::IllTyped(why) => unknown(format!("an ill-typed literal: {why}")),
            LiteralError::Unsupported(why) => (why, true),
        })
    }

    fn datatype(&self, term: Term) -> Result<Datatype, String> {
        let iri = self
            .data
            .iris
            .get(&term)
            .ok_or_else(|| format!("datatype term {term} has no IRI the source gives"))?;
        Datatype::from_iri(iri).ok_or_else(|| format!("{iri} isn't in the OWL 2 datatype map"))
    }

    /// `id`'s value, with a stack of its own (the nesting depth is no call depth): each range
    /// from its operands' values in order, a defined datatype from its definition's. Every
    /// value found is kept in `evals`, so each range is worked out once; one met inside itself,
    /// by a cyclic definition, is unknown there.
    fn compute(
        &self,
        id: RangeId,
        evals: &mut [Option<Eval>],
        poll: &mut Poll<'_>,
    ) -> Result<Eval, Stop> {
        /// What a range waits for: its operands' values (with the value so far and the
        /// operands left), its one operand's, or its definition's.
        enum Waiting {
            And(Eval, std::vec::IntoIter<RangeId>),
            Or(Eval, std::vec::IntoIter<RangeId>),
            Not,
            Definition,
        }
        let mut waiting: Vec<(RangeId, Waiting)> = Vec::new();
        // The value of a range while it waits for another: what it has met inside itself.
        let within = || Some(Eval::unknown("a cyclic datatype definition".into()));
        let mut next = id;
        'compute: loop {
            poll.tick(1)?;
            let mut found = if let Some(Some(e)) = evals.get(next.0 as usize) {
                Some(e.clone())
            } else {
                let found = match self.get(next).clone() {
                    DataRange::Literal => Some(Eval::every_value()),
                    DataRange::Datatype(t) => match self.definitions.get(&t) {
                        Some(&def) => {
                            evals[next.0 as usize] = within();
                            waiting.push((next, Waiting::Definition));
                            next = def;
                            continue 'compute;
                        }
                        None => Some(match self.datatype(t) {
                            Ok(Datatype::Literal) => Eval::every_value(),
                            Ok(d) => Eval::exact(ValueSet::of(d)),
                            Err(why) => Eval::unknown(why),
                        }),
                    },
                    DataRange::And(xs) => {
                        let all = Eval::every_value();
                        evals[next.0 as usize] = within();
                        waiting.push((next, Waiting::And(all, xs.into_iter())));
                        None
                    }
                    DataRange::Or(xs) => {
                        let none = Eval::exact(ValueSet::empty());
                        evals[next.0 as usize] = within();
                        waiting.push((next, Waiting::Or(none, xs.into_iter())));
                        None
                    }
                    DataRange::Not(x) => {
                        evals[next.0 as usize] = within();
                        waiting.push((next, Waiting::Not));
                        next = x;
                        continue 'compute;
                    }
                    DataRange::OneOf(literals) => {
                        let mut values = Vec::with_capacity(literals.len());
                        let mut approximate = None;
                        // A literal of a datatype outside the map may be a value outside it, and
                        // of an ill-typed one nothing is known; a value of the map's that isn't
                        // represented here is still the map's.
                        let mut foreign = false;
                        for l in literals {
                            poll.tick(1)?;
                            match self.read(l) {
                                Ok(v) => values.push(v),
                                Err((why, of_the_map)) => {
                                    foreign |= !of_the_map;
                                    approximate.get_or_insert(why);
                                }
                            }
                        }
                        let under = ValueSet::enumeration(values);
                        Some(match approximate {
                            None => Eval::exact(under),
                            Some(why) => Eval {
                                under,
                                foreign_over: foreign,
                                ..Eval::unknown(why)
                            },
                        })
                    }
                    DataRange::Restriction(t, facets) => Some(self.restriction(t, &facets)),
                };
                if let Some(eval) = &found {
                    evals[next.0 as usize] = Some(eval.clone());
                }
                found
            };
            // Up through what waits, as far as it has every operand's value.
            loop {
                let Some((id, waits)) = waiting.pop() else {
                    return Ok(found.expect("the range's value"));
                };
                let (waits, operand) = match waits {
                    Waiting::And(e, mut rest) => {
                        let e = match found.take() {
                            Some(other) => e.and(&other),
                            None => e,
                        };
                        let operand = rest.next();
                        (Waiting::And(e, rest), operand)
                    }
                    Waiting::Or(e, mut rest) => {
                        let e = match found.take() {
                            Some(other) => e.or(&other),
                            None => e,
                        };
                        let operand = rest.next();
                        (Waiting::Or(e, rest), operand)
                    }
                    other => (other, None),
                };
                if let Some(operand) = operand {
                    waiting.push((id, waits));
                    next = operand;
                    continue 'compute;
                }
                let eval = match waits {
                    Waiting::And(e, _) | Waiting::Or(e, _) => e,
                    Waiting::Not => found.take().expect("the operand's value").not(),
                    Waiting::Definition => found.take().expect("the definition's value"),
                };
                evals[id.0 as usize] = Some(eval.clone());
                found = Some(eval);
            }
        }
    }

    fn restriction(&self, t: Term, facets: &[(Term, Term)]) -> Eval {
        let d = match self.datatype(t) {
            Ok(d) => d,
            Err(why) => return Eval::unknown(why),
        };
        let mut e = match d {
            // No facet is `rdfs:Literal`'s: what one leaves of the domain isn't known.
            Datatype::Literal => Eval {
                foreign_under: facets.is_empty(),
                ..Eval::every_value()
            },
            d => Eval::exact(ValueSet::of(d)),
        };
        for &(f, v) in facets {
            let decided = (|| -> Result<ValueSet, String> {
                let iri = self
                    .data
                    .iris
                    .get(&f)
                    .ok_or_else(|| format!("facet term {f} has no IRI the source gives"))?;
                let facet_kind =
                    Facet::from_iri(iri).ok_or_else(|| format!("{iri} isn't a facet"))?;
                let value = self.value(v)?;
                facet(d, facet_kind, &value)
                    .ok_or_else(|| format!("the facet {iri} on {d:?} isn't decided"))
            })();
            match decided {
                Ok(set) if !(e.over.combines(&set) && e.under.combines(&set)) => {
                    // Past the patterns one set holds: without the facet, a superset.
                    e.under = ValueSet::empty();
                    e.limited.get_or_insert(TOO_MANY_PATTERNS.into());
                }
                Ok(set) => {
                    e.over = e.over.intersection(&set);
                    e.under = e.under.intersection(&set);
                }
                Err(why) => {
                    // Without the facet: a superset; nothing certain below it.
                    e.under = ValueSet::empty();
                    e.approximate.get_or_insert(why);
                }
            }
        }
        e
    }
}
