//! Check the selected OWL reading on one object and exact OWL data values.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nrese_dl::datatypes::Ranges;
use nrese_engine::{AssertedIdentity, Snapshot, TermId};
use nrese_exec::{Budget, Reservation};
use nrese_owl::{
    Axiom, Characteristic, ClassExpr, DataRange, DataTerms, ExprId, Ontology, RangeId, Term,
};
use nrese_xsd::owl::{Datatype, Value, ValueSet};

use super::admission::SelectedDelta;
use super::kept::{Heap, reserve};
use super::witness::Evidence;
use super::{Cause, Omissions, check_stop};
use crate::StoreResult;

const INTERPRETATION_VERSION: u32 = 1;
const DATATYPE_MAP_VERSION: u32 = 1;
const SELECTION: &str = "asserted union with default OWL 2 mapping";

#[cfg(test)]
#[path = "singleton_replay_tests.rs"]
pub(super) mod replay;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoundModel {
    publication: AssertedIdentity,
    recipe: Arc<Recipe>,
}

impl BoundModel {
    pub(super) fn bind(&mut self, publication: AssertedIdentity) {
        self.publication = publication;
    }

    pub(super) fn is_at(&self, publication: AssertedIdentity) -> bool {
        self.publication == publication
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Recipe {
    interpretation: u32,
    datatype_map: u32,
    selection: &'static str,
    projection: BTreeSet<(String, String)>,
    projection_supports: BTreeMap<(String, String), BTreeSet<String>>,
    imports: BTreeSet<String>,
    values: BTreeSet<SchemaValue>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SchemaValue {
    property: String,
    value: Value,
    witness: bool,
    support: BTreeSet<String>,
}

impl Heap for SchemaValue {
    fn heap(&self) -> usize {
        self.property.heap() + self.value.heap() + self.support.heap()
    }
}

#[derive(Default)]
struct Schema {
    below: BTreeMap<Term, BTreeSet<Term>>,
    edges: BTreeMap<(Term, Term), BTreeSet<usize>>,
    restrictions: BTreeMap<Term, BTreeSet<RangeId>>,
    bounded: BTreeMap<Term, usize>,
    seeds: BTreeSet<(Term, Term, usize)>,
    witnesses: BTreeSet<(Term, RangeId, usize)>,
    definitions: BTreeMap<Term, RangeId>,
}

impl Schema {
    fn bound(&mut self, property: Term, limit: u32) {
        let bound = self.bounded.entry(property).or_insert(limit as usize);
        *bound = (*bound).min(limit as usize);
    }

    fn includes(&mut self, property: Term, into: Term, at: usize) {
        self.below.entry(property).or_default().insert(into);
        self.edges.entry((property, into)).or_default().insert(at);
    }

    fn object(ontology: &Ontology, property: nrese_owl::ObjProp) -> Option<()> {
        (Some(property.named()) != ontology.builtin.bottom_object).then_some(())
    }

    fn data(ontology: &Ontology, property: Term) -> Option<()> {
        (Some(property) != ontology.builtin.bottom_data
            && Some(property) != ontology.builtin.top_data)
            .then_some(())
    }

    fn classes(
        &mut self,
        ontology: &Ontology,
        root: &[ExprId],
        source: usize,
        stop: &dyn Fn() -> bool,
    ) -> Option<()> {
        use ClassExpr::*;
        let mut pending = root.to_vec();
        let mut seen = BTreeSet::new();
        while let Option::Some(id) = pending.pop() {
            if stop() {
                return None;
            }
            if !seen.insert(id) {
                continue;
            }
            match ontology.class(id) {
                Class(_) | Thing => {}
                Nothing | Not(_) => return None,
                OneOf(names) if names.is_empty() => return None,
                OneOf(_) => {}
                Or(items) if items.is_empty() => return None,
                And(items) | Or(items) => pending.extend(items),
                Some(role, filler)
                | All(role, filler)
                | Min(0 | 1, role, filler)
                | Max(1.., role, filler)
                | Exact(1, role, filler) => {
                    Self::object(ontology, *role)?;
                    pending.push(*filler);
                }
                HasValue(role, _) | HasSelf(role) => Self::object(ontology, *role)?,
                Min(..) | Max(..) | Exact(..) => return None,
                DataAll(property, range) => {
                    Self::data(ontology, *property)?;
                    self.restrictions
                        .entry(*property)
                        .or_default()
                        .insert(*range);
                }
                DataHasValue(property, value) => {
                    Self::data(ontology, *property)?;
                    self.seeds.insert((*property, *value, source));
                }
                DataSome(property, range)
                | DataMin(1, property, range)
                | DataExact(1, property, range) => {
                    Self::data(ontology, *property)?;
                    self.witnesses.insert((*property, *range, source));
                    if matches!(ontology.class(id), DataExact(..)) {
                        self.bound(*property, 1);
                    }
                }
                DataMin(0, property, _) => Self::data(ontology, *property)?,
                DataMax(limit @ 1.., property, _) => {
                    Self::data(ontology, *property)?;
                    self.bound(*property, *limit);
                }
                DataMin(..) | DataMax(..) | DataExact(..) => return None,
            }
        }
        Option::Some(())
    }

    fn axiom(&mut self, ontology: &Ontology, at: usize, stop: &dyn Fn() -> bool) -> Option<()> {
        use Axiom::*;
        match &ontology.axioms[at] {
            Declaration(..) | SameIndividual(_) => {}
            SubClassOf(a, b) => self.classes(ontology, &[*a, *b], at, stop)?,
            EquivalentClasses(classes) => self.classes(ontology, classes, at, stop)?,
            SubObjectPropertyOf(chain, into) => {
                for role in chain.iter().chain([into]) {
                    Self::object(ontology, *role)?;
                }
            }
            EquivalentObjectProperties(roles) => {
                for &role in roles {
                    Self::object(ontology, role)?;
                }
            }
            InverseObjectProperties(a, b) => {
                Self::object(ontology, *a)?;
                Self::object(ontology, *b)?;
            }
            ObjectPropertyDomain(role, class) | ObjectPropertyRange(role, class) => {
                Self::object(ontology, *role)?;
                self.classes(ontology, &[*class], at, stop)?;
            }
            ObjectCharacteristic(Characteristic::Asymmetric | Characteristic::Irreflexive, _) => {
                return None;
            }
            ObjectCharacteristic(_, role) => Self::object(ontology, *role)?,
            SubDataPropertyOf(property, into) => {
                Self::data(ontology, *property)?;
                if Some(*into) != ontology.builtin.top_data {
                    Self::data(ontology, *into)?;
                    self.includes(*property, *into, at);
                }
            }
            EquivalentDataProperties(properties) => {
                for &p in properties {
                    Self::data(ontology, p)?;
                    for &q in properties {
                        self.includes(p, q, at);
                    }
                }
            }
            DataPropertyDomain(property, class) => {
                Self::data(ontology, *property)?;
                self.classes(ontology, &[*class], at, stop)?;
            }
            DataPropertyRange(property, range) => {
                Self::data(ontology, *property)?;
                self.restrictions
                    .entry(*property)
                    .or_default()
                    .insert(*range);
            }
            FunctionalDataProperty(property) => {
                Self::data(ontology, *property)?;
                self.bound(*property, 1);
            }
            DatatypeDefinition(term, range) => {
                if self.definitions.insert(*term, *range).is_some() {
                    return None;
                }
            }
            HasKey(class, roles, properties) => {
                self.classes(ontology, &[*class], at, stop)?;
                for &role in roles {
                    Self::object(ontology, role)?;
                }
                for &property in properties {
                    Self::data(ontology, property)?;
                }
            }
            ClassAssertion(class, _)
                if matches!(
                    ontology.class(*class),
                    ClassExpr::Class(_) | ClassExpr::Thing
                ) => {}
            ClassAssertion(class, _) => self.classes(ontology, &[*class], at, stop)?,
            ObjectPropertyAssertion(property, ..) => {
                Self::object(ontology, nrese_owl::ObjProp::Named(*property))?;
            }
            DataPropertyAssertion(property, ..) => Self::data(ontology, *property)?,
            DisjointClasses(_)
            | DisjointUnion(..)
            | DisjointObjectProperties(_)
            | DisjointDataProperties(_)
            | NegativeObjectPropertyAssertion(..)
            | NegativeDataPropertyAssertion(..)
            | DifferentIndividuals(_) => return None,
        }
        Some(())
    }

    fn project(&self, property: Term) -> BTreeSet<Term> {
        let mut reached = BTreeSet::new();
        let mut work = vec![property];
        while let Some(p) = work.pop() {
            if reached.insert(p)
                && let Some(supers) = self.below.get(&p)
            {
                work.extend(supers);
            }
        }
        reached
    }
}

fn value(literal: &nrese_owl::Literal) -> Option<Value> {
    let datatype = Datatype::from_iri(literal.datatype.as_deref()?)?;
    Value::parse(&literal.lexical, datatype, literal.language.as_deref()).ok()
}

#[derive(Debug)]
struct RangeInputs {
    expressions: Vec<DataRange>,
    terms: DataTerms,
    definitions: BTreeMap<Term, RangeId>,
}

impl RangeInputs {
    fn evaluate(&self) -> Ranges {
        let mut ranges = Ranges::from_parts(
            Default::default(),
            self.terms.clone(),
            self.definitions
                .iter()
                .map(|(&term, &range)| (term, range))
                .collect(),
        );
        for expression in &self.expressions {
            ranges.intern(expression.clone());
        }
        ranges.finish();
        ranges
    }

    fn heap(&self) -> usize {
        self.expressions.capacity() * size_of::<DataRange>()
            + self
                .expressions
                .iter()
                .map(|range| match range {
                    DataRange::And(ranges) | DataRange::Or(ranges) => {
                        ranges.capacity() * size_of::<RangeId>()
                    }
                    DataRange::OneOf(terms) => terms.heap(),
                    DataRange::Restriction(_, facets) => facets.heap(),
                    _ => 0,
                })
                .sum::<usize>()
            + self.terms.iris.capacity() * (size_of::<(Term, String)>() + 1) * 2
            + self.terms.iris.values().map(Heap::heap).sum::<usize>()
            + self.terms.literals.capacity() * (size_of::<(Term, nrese_owl::Literal)>() + 1) * 2
            + self
                .terms
                .literals
                .values()
                .map(|literal| {
                    literal.lexical.heap() + literal.datatype.heap() + literal.language.heap()
                })
                .sum::<usize>()
            + super::kept::tree_bytes::<(Term, RangeId)>(self.definitions.len())
    }
}

fn schema_ranges(ontology: &Ontology, schema: &Schema) -> Option<(Ranges, RangeInputs)> {
    let mut data = DataTerms {
        iris: ontology.data.iris.clone(),
        ..DataTerms::default()
    };
    let defined_names = schema
        .definitions
        .keys()
        .map(|term| ontology.data.iris.get(term))
        .collect::<Option<BTreeSet<_>>>()?;
    if !defined_names.is_empty()
        && ontology.data.literals.values().any(|literal| {
            literal
                .datatype
                .as_ref()
                .is_some_and(|iri| defined_names.contains(iri))
        })
    {
        return None;
    }
    for index in 0..ontology.ranges.len() as u32 {
        match ontology.range(RangeId(index)) {
            DataRange::Or(items) if items.is_empty() => return None,
            DataRange::Not(_) => return None,
            DataRange::OneOf(terms) if terms.is_empty() => return None,
            DataRange::OneOf(terms) => {
                for term in terms {
                    data.literals
                        .insert(*term, ontology.data.literals.get(term)?.clone());
                }
            }
            DataRange::Restriction(datatype, facets) => {
                if schema.definitions.contains_key(datatype) {
                    return None;
                }
                for (_, term) in facets {
                    data.literals
                        .insert(*term, ontology.data.literals.get(term)?.clone());
                }
            }
            _ => {}
        }
    }
    let inputs = RangeInputs {
        expressions: (0..ontology.ranges.len() as u32)
            .map(|id| ontology.range(RangeId(id)).clone())
            .collect(),
        terms: data,
        definitions: schema.definitions.clone(),
    };
    let ranges = inputs.evaluate();
    (0..ontology.ranges.len() as u32)
        .all(|id| ranges.eval(RangeId(id)).is_exact())
        .then_some((ranges, inputs))
}

fn read_support(snapshot: &Snapshot, ontology: &Ontology, at: usize) -> Option<BTreeSet<String>> {
    use nrese_engine::{GraphSelector, QuadPattern, ReadModel};

    let mut result = BTreeSet::new();
    for source in ontology.sources.get(at)? {
        // The mapper attributes a shared expression's supporting triples to
        // the axiom that first reads it. The asserted anchor identifies the
        // axiom in any term order. Replay reads its expression from the view.
        let &[s, p, o] = source.triples.first()?;
        let id = TermId::from_raw;
        let pattern = QuadPattern {
            subject: Some(id(s)),
            predicate: Some(id(p)),
            object: Some(id(o)),
            graph: GraphSelector::Exact(id(source.graph)),
        };
        snapshot
            .quads_for_pattern_in(ReadModel::Asserted, &pattern)
            .next()?;
        result.insert(lexical(snapshot, source.graph, [s, p, o])?);
    }
    (!result.is_empty()).then_some(result)
}

fn lexical(snapshot: &Snapshot, graph: Term, [s, p, o]: [Term; 3]) -> Option<String> {
    let decode = |term| snapshot.decode(TermId::from_raw(term));
    let graph = if graph == TermId::DEFAULT_GRAPH.raw() {
        String::new()
    } else {
        format!(" {}", decode(graph)?)
    };
    Some(format!(
        "{} {} {}{graph} .",
        decode(s)?,
        decode(p)?,
        decode(o)?
    ))
}

fn agrees(evidence: &dyn Evidence, left: Term, right: Term, value: &Value) -> bool {
    left == right || evidence.identical((left, Some(value)), (right, Some(value))) == Some(true)
}

#[derive(Debug)]
struct Plan {
    recipe: Arc<Recipe>,
    allowed: BTreeMap<Term, Vec<RangeId>>,
    ranges: Option<RangeInputs>,
    bounds: BTreeMap<Term, usize>,
    projected_bounds: BTreeMap<Term, BTreeSet<Term>>,
    witnesses: BTreeMap<Term, usize>,
    evidence: Arc<dyn Evidence>,
    budget: Arc<Budget>,
    _kept: Reservation,
}

impl Plan {
    fn exceeds_bound(&self, property: Term, row: Option<&Row>) -> bool {
        let values = row.map_or(0, |row| row.supports.len());
        values + self.witnesses.get(&property).copied().unwrap_or(0) > self.bounds[&property]
    }
}

#[derive(Clone, Debug, Default)]
struct Row {
    supports: BTreeMap<Value, BTreeMap<Term, usize>>,
    kept: Option<Arc<Reservation>>,
}

impl Row {
    fn add(&mut self, term: Term, value: &Value, occurrences: usize) -> Term {
        let terms = self.supports.entry(value.clone()).or_default();
        let representative = terms.first_key_value().map_or(term, |(&term, _)| term);
        *terms.entry(term).or_default() += occurrences;
        representative
    }

    fn remove(&mut self, term: Term, value: &Value) -> Option<()> {
        let terms = self.supports.get_mut(value)?;
        let count = terms.get_mut(&term)?;
        *count = count.checked_sub(1)?;
        if *count == 0 {
            terms.remove(&term);
            if terms.is_empty() {
                self.supports.remove(value);
            }
        }
        Some(())
    }

    fn charge(&mut self, budget: &Arc<Budget>) -> StoreResult<()> {
        self.kept = Some(Arc::new(reserve(
            budget,
            size_of::<Self>() + self.supports.heap(),
        )?));
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(super) struct Checked {
    plan: Arc<Plan>,
    rows: BTreeMap<Term, Arc<Row>>,
    failures: usize,
    exceeded_bounds: usize,
    missing_identity: BTreeSet<Term>,
    difference_supports: usize,
}

impl Checked {
    #[cfg(test)]
    pub(super) fn assert_rows(&self, fresh: &Self) {
        let actual = self.rows.iter().map(|(p, row)| (p, &row.supports));
        let expected = fresh.rows.iter().map(|(p, row)| (p, &row.supports));
        assert!(actual.eq(expected), "singleton value and lexical supports");
        assert_eq!(self.plan.recipe, fresh.plan.recipe, "singleton recipe");
        assert_eq!(self.plan.bounds, fresh.plan.bounds, "singleton bounds");
        assert_eq!(
            self.plan.witnesses, fresh.plan.witnesses,
            "singleton witnesses"
        );
        assert_eq!(self.failures, fresh.failures, "singleton range failures");
        assert_eq!(
            self.exceeded_bounds, fresh.exceeded_bounds,
            "singleton bound failures"
        );
        assert_eq!(
            self.missing_identity, fresh.missing_identity,
            "singleton identity gaps"
        );
        assert_eq!(
            self.difference_supports, fresh.difference_supports,
            "singleton differences"
        );
    }

    #[cfg(test)]
    pub(super) fn bounded_values(&self, property: Term) -> BTreeSet<Value> {
        self.rows
            .get(&property)
            .into_iter()
            .flat_map(|row| row.supports.keys().cloned())
            .collect()
    }

    pub(super) fn model(
        &self,
        publication: AssertedIdentity,
        omissions: &mut Omissions,
    ) -> Result<BoundModel, Decline> {
        for &term in &self.missing_identity {
            omissions.value_gap(term, Cause::Unsupported);
        }
        if self.difference_supports != 0 {
            return Err(Decline::Assertion);
        }
        if !self.missing_identity.is_empty() {
            return Err(Decline::Identity);
        }
        if self.failures != 0 || self.exceeded_bounds != 0 {
            return Err(Decline::Values);
        }
        if !eligible(omissions) {
            return Err(Decline::Ineligible);
        }
        Ok(BoundModel {
            publication,
            recipe: Arc::clone(&self.plan.recipe),
        })
    }

    pub(super) fn advance(
        &self,
        changes: impl IntoIterator<Item = (bool, SelectedDelta)>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<Self>> {
        if !self.missing_identity.is_empty() {
            return Ok(None);
        }
        let mut next = self.clone();
        let mut dirty = BTreeSet::new();
        let mut ranges = None;
        for (insert, change) in changes {
            check_stop(stop)?;
            let (property, term, value) = match change {
                SelectedDelta::Data(property, term, value) => (property, term, value),
                SelectedDelta::Difference => {
                    if insert {
                        next.difference_supports += 1;
                    } else if let Some(remaining) = next.difference_supports.checked_sub(1) {
                        next.difference_supports = remaining;
                    } else {
                        return Ok(None);
                    }
                    continue;
                }
            };
            if self.plan.allowed.get(&property).is_some_and(|constraints| {
                let evaluated = ranges.get_or_insert_with(|| {
                    self.plan
                        .ranges
                        .as_ref()
                        .expect("the kept constraints have their datatype inputs")
                        .evaluate()
                });
                constraints
                    .iter()
                    .any(|&range| !evaluated.eval(range).under.contains(&value))
            }) {
                if insert {
                    next.failures += 1;
                } else {
                    let Some(failures) = next.failures.checked_sub(1) else {
                        return Ok(None);
                    };
                    next.failures = failures;
                }
            }
            if let Some(bounds) = self.plan.projected_bounds.get(&property) {
                for &q in bounds {
                    let row = Arc::make_mut(next.rows.entry(q).or_default());
                    if insert {
                        let other = row.add(term, &value, 1);
                        if !agrees(self.plan.evidence.as_ref(), other, term, &value) {
                            return Ok(None);
                        }
                    } else if row.remove(term, &value).is_none() {
                        return Ok(None);
                    }
                    dirty.insert(q);
                }
            }
        }
        for q in dirty {
            let row = next.rows.get_mut(&q).expect("the changed row");
            next.exceeded_bounds -= usize::from(
                self.plan
                    .exceeds_bound(q, self.rows.get(&q).map(AsRef::as_ref)),
            );
            next.exceeded_bounds += usize::from(self.plan.exceeds_bound(q, Some(row)));
            if row.supports.is_empty() {
                next.rows.remove(&q);
            } else {
                Arc::make_mut(row).charge(&self.plan.budget)?;
            }
        }
        Ok(Some(next))
    }

    pub(super) fn heap(&self) -> usize {
        super::kept::tree_bytes::<(Term, Arc<Row>)>(self.rows.len()) + self.missing_identity.heap()
    }
}

pub(super) fn eligible(omissions: &Omissions) -> bool {
    omissions
        .causes
        .iter()
        .all(|cause| matches!(cause, Cause::OmittedPositive | Cause::OmittedNegative))
        && omissions.values.is_empty()
}

pub(super) struct Draft {
    recipe: Recipe,
    allowed: BTreeMap<Term, Vec<RangeId>>,
    ranges: Option<RangeInputs>,
    bounds: BTreeMap<Term, usize>,
    projected_bounds: BTreeMap<Term, BTreeSet<Term>>,
    witnesses: BTreeMap<Term, usize>,
    rows: BTreeMap<Term, Row>,
    failures: usize,
    missing_identity: BTreeSet<Term>,
    difference_supports: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decline {
    Schema,
    Assertion,
    UnreadableData,
    Ineligible,
    Identity,
    Values,
}

#[cfg(test)]
pub(super) fn check(
    selected: &super::admission::Selected<'_>,
    snapshot: &Snapshot,
    omissions: &Omissions,
    evidence: Arc<dyn Evidence>,
    budget: &Arc<Budget>,
    stop: &dyn Fn() -> bool,
) -> StoreResult<Result<Checked, Decline>> {
    if !eligible(omissions) {
        return Ok(Err(Decline::Ineligible));
    }
    let draft = match prepare(selected, snapshot, evidence.as_ref(), stop) {
        Ok(draft) => draft,
        Err(decline) => {
            check_stop(stop)?;
            return Ok(Err(decline));
        }
    };
    retain(draft, evidence, budget, stop).map(Ok)
}

pub(super) fn retain(
    draft: Draft,
    evidence: Arc<dyn Evidence>,
    budget: &Arc<Budget>,
    stop: &dyn Fn() -> bool,
) -> StoreResult<Checked> {
    let Draft {
        recipe,
        allowed,
        ranges,
        bounds,
        projected_bounds,
        witnesses,
        rows,
        failures,
        missing_identity,
        difference_supports,
    } = draft;
    let allowed_bytes = super::kept::tree_bytes::<(Term, Vec<RangeId>)>(allowed.len())
        + allowed
            .values()
            .map(|ranges| ranges.capacity() * size_of::<RangeId>())
            .sum::<usize>()
        + ranges.as_ref().map_or(0, RangeInputs::heap);
    let kept = reserve(
        budget,
        size_of::<Plan>()
            + size_of::<Recipe>()
            + size_of_val(evidence.as_ref())
            + 2 * size_of::<usize>()
            + recipe.projection.heap()
            + recipe.projection_supports.heap()
            + recipe.values.heap()
            + recipe.imports.heap()
            + allowed_bytes
            + bounds.heap()
            + projected_bounds.heap()
            + witnesses.heap(),
    )?;
    let plan = Arc::new(Plan {
        recipe: Arc::new(recipe),
        allowed,
        ranges,
        bounds,
        projected_bounds,
        witnesses,
        evidence,
        budget: Arc::clone(budget),
        _kept: kept,
    });
    let exceeded_bounds = plan
        .bounds
        .keys()
        .filter(|&&property| plan.exceeds_bound(property, rows.get(&property)))
        .count();
    let mut kept_rows = BTreeMap::new();
    for (property, mut row) in rows {
        check_stop(stop)?;
        row.charge(budget)?;
        kept_rows.insert(property, Arc::new(row));
    }
    Ok(Checked {
        plan,
        rows: kept_rows,
        failures,
        exceeded_bounds,
        missing_identity,
        difference_supports,
    })
}

/// The one-element interpretation's property projection and ranges, ready to
/// consume data assertions without retaining a separate list of the assertions.
pub(super) struct Reduction {
    draft: Draft,
    ranges: Ranges,
    intersections: BTreeMap<Term, ValueSet>,
    witness_inputs: BTreeSet<(Term, RangeId, usize)>,
    unproved: BTreeMap<Term, BTreeMap<Term, Term>>,
    plan_decline: Decline,
}

impl Reduction {
    pub(super) fn assertion_bytes(&self, property: Term, term: Term, value: &Value) -> usize {
        use super::kept::{tree_bytes, tree_entry};
        self.draft
            .projected_bounds
            .get(&property)
            .into_iter()
            .flatten()
            .map(|target| {
                let row = self.draft.rows.get(target);
                let lexical = row.and_then(|row| row.supports.get(value));
                let mut bytes = if row.is_none() {
                    tree_bytes::<(Term, Row)>(1)
                } else {
                    0
                };
                if lexical.is_none() {
                    bytes += tree_bytes::<(Value, BTreeMap<Term, usize>)>(1) + value.heap();
                }
                if lexical.is_none_or(|terms| !terms.contains_key(&term)) {
                    bytes += tree_bytes::<(Term, usize)>(1) + tree_entry::<(Term, Term)>();
                }
                bytes
            })
            .sum()
    }

    pub(super) fn new(
        ontology: &Ontology,
        snapshot: &Snapshot,
        evidence: &dyn Evidence,
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, Decline> {
        let mut schema = Schema::default();
        let mut fact_dependent = false;
        let mut difference_supports = 0;
        for (at, axiom) in ontology.axioms.iter().enumerate() {
            if stop() {
                return Err(Decline::Assertion);
            }
            if matches!(axiom, Axiom::DifferentIndividuals(..)) {
                // The fixed interpretation fails while any difference is asserted.
                // Keep the plan so deleting the last support can restore the model.
                difference_supports += ontology.sources[at].len().max(1);
                continue;
            }
            let assertion = matches!(
                axiom,
                Axiom::ClassAssertion(..)
                    | Axiom::ObjectPropertyAssertion(..)
                    | Axiom::DataPropertyAssertion(..)
                    | Axiom::NegativeObjectPropertyAssertion(..)
                    | Axiom::NegativeDataPropertyAssertion(..)
                    | Axiom::SameIndividual(..)
            );
            schema.axiom(ontology, at, stop).ok_or(if assertion {
                Decline::Assertion
            } else {
                Decline::Schema
            })?;
            fact_dependent |= matches!(axiom, Axiom::ClassAssertion(class, _)
                if !matches!(ontology.class(*class), ClassExpr::Class(_) | ClassExpr::Thing));
        }
        let plan_decline = if fact_dependent {
            Decline::Assertion
        } else {
            Decline::Schema
        };
        let (ranges, range_inputs) = schema_ranges(ontology, &schema).ok_or(plan_decline)?;
        let properties = schema
            .below
            .keys()
            .chain(schema.restrictions.keys())
            .chain(schema.bounded.keys())
            .copied()
            .chain(schema.below.values().flatten().copied())
            .chain(schema.seeds.iter().map(|&(p, _, _)| p))
            .chain(schema.witnesses.iter().map(|&(p, _, _)| p))
            .collect::<BTreeSet<_>>();
        let projected = properties
            .iter()
            .map(|&p| (p, schema.project(p)))
            .collect::<BTreeMap<_, _>>();
        let mut intersections = BTreeMap::new();
        let mut allowed = BTreeMap::new();
        for (&p, supers) in &projected {
            let restrictions = supers
                .iter()
                .filter_map(|q| schema.restrictions.get(q))
                .flatten()
                .copied()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            if let Some((&first, rest)) = restrictions.split_first() {
                let mut set = ranges.eval(first).under.clone();
                for &range in rest {
                    let range = &ranges.eval(range).under;
                    if !set.combines(range) {
                        return Err(plan_decline);
                    }
                    set = set.intersection(range);
                }
                intersections.insert(p, set);
                allowed.insert(p, restrictions);
            }
        }
        let name = |term| match snapshot.decode(TermId::from_raw(term))? {
            nrese_rdf::Term::NamedNode(node) => Some(node.into_string()),
            _ => None,
        };
        let mut recipe = Recipe {
            interpretation: INTERPRETATION_VERSION,
            datatype_map: DATATYPE_MAP_VERSION,
            selection: SELECTION,
            projection: BTreeSet::new(),
            projection_supports: BTreeMap::new(),
            imports: imports(snapshot).ok_or(Decline::Schema)?,
            values: BTreeSet::new(),
        };
        for (&p, supers) in &projected {
            for &q in supers {
                recipe
                    .projection
                    .insert((name(p).ok_or(plan_decline)?, name(q).ok_or(plan_decline)?));
            }
        }
        for (&(p, q), axioms) in &schema.edges {
            let mut supports = BTreeSet::new();
            for &at in axioms {
                supports.extend(read_support(snapshot, ontology, at).ok_or(Decline::Schema)?);
            }
            recipe.projection_supports.insert(
                (name(p).ok_or(plan_decline)?, name(q).ok_or(plan_decline)?),
                supports,
            );
        }
        let projected_bounds = projected
            .iter()
            .filter_map(|(&p, supers)| {
                let bounded = supers
                    .iter()
                    .filter(|q| schema.bounded.contains_key(q))
                    .copied()
                    .collect::<BTreeSet<_>>();
                (!bounded.is_empty()).then_some((p, bounded))
            })
            .collect::<BTreeMap<_, _>>();
        let mut reduction = Self {
            draft: Draft {
                recipe,
                ranges: (!allowed.is_empty()).then_some(range_inputs),
                allowed,
                bounds: schema.bounded,
                projected_bounds,
                witnesses: BTreeMap::new(),
                rows: BTreeMap::new(),
                failures: 0,
                missing_identity: BTreeSet::new(),
                difference_supports,
            },
            ranges,
            intersections,
            witness_inputs: schema.witnesses,
            unproved: BTreeMap::new(),
            plan_decline,
        };
        for (property, term, at) in schema.seeds {
            let v = ontology
                .data
                .literals
                .get(&term)
                .and_then(value)
                .ok_or(plan_decline)?;
            if !reduction.accepts(property, &v) {
                return Err(plan_decline);
            }
            reduction.put(property, term, &v, 1, evidence);
            reduction.draft.recipe.values.insert(SchemaValue {
                property: name(property).ok_or(plan_decline)?,
                value: v,
                witness: false,
                support: read_support(snapshot, ontology, at).ok_or(plan_decline)?,
            });
        }
        Ok(reduction)
    }

    fn put(
        &mut self,
        property: Term,
        term: Term,
        value: &Value,
        copies: usize,
        evidence: &dyn Evidence,
    ) {
        for &target in self
            .draft
            .projected_bounds
            .get(&property)
            .into_iter()
            .flatten()
        {
            let other = self
                .draft
                .rows
                .entry(target)
                .or_default()
                .add(term, value, copies);
            if !agrees(evidence, other, term, value) {
                self.unproved.entry(target).or_default().insert(term, other);
            }
        }
    }

    fn accepts(&self, property: Term, value: &Value) -> bool {
        self.intersections
            .get(&property)
            .is_none_or(|set| set.contains(value))
    }

    pub(super) fn assertion(
        &mut self,
        property: Term,
        term: Term,
        value: Option<&Value>,
        copies: usize,
        evidence: &dyn Evidence,
    ) -> Result<(), Decline> {
        let value = value.ok_or(Decline::UnreadableData)?;
        if copies == 0 {
            return Err(Decline::Assertion);
        }
        if !self.accepts(property, value) {
            self.draft.failures += copies;
        }
        self.put(property, term, value, copies, evidence);
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        ontology: &Ontology,
        snapshot: &Snapshot,
    ) -> Result<Draft, Decline> {
        let name = |term| match snapshot.decode(TermId::from_raw(term))? {
            nrese_rdf::Term::NamedNode(node) => Some(node.into_string()),
            _ => None,
        };
        let decline = self.plan_decline;
        for (property, filler, at) in self.witness_inputs {
            let range = &self.ranges.eval(filler).under;
            let set = match self.intersections.get(&property) {
                Some(allowed) if allowed.combines(range) => allowed.intersection(range),
                Some(_) => return Err(decline),
                None => range.clone(),
            };
            let v = set.sample(1).into_iter().next().ok_or(decline)?;
            if !set.contains(&v) {
                return Err(decline);
            }
            for &target in self
                .draft
                .projected_bounds
                .get(&property)
                .into_iter()
                .flatten()
            {
                *self.draft.witnesses.entry(target).or_default() += 1;
            }
            self.draft.recipe.values.insert(SchemaValue {
                property: name(property).ok_or(decline)?,
                value: v,
                witness: true,
                support: read_support(snapshot, ontology, at).ok_or(decline)?,
            });
        }
        for (target, unproved) in self.unproved {
            let required = self.draft.rows[&target].supports.len()
                + self.draft.witnesses.get(&target).copied().unwrap_or(0);
            let limit = self.draft.bounds[&target];
            if required <= limit && required + unproved.len() > limit {
                self.draft
                    .missing_identity
                    .extend(unproved.into_iter().flat_map(|(a, b)| [a, b]));
            }
        }
        Ok(self.draft)
    }
}

#[cfg(test)]
fn prepare(
    selected: &super::admission::Selected<'_>,
    snapshot: &Snapshot,
    evidence: &dyn Evidence,
    stop: &dyn Fn() -> bool,
) -> Result<Draft, Decline> {
    let ontology = selected.ontology;
    let mut reduction = Reduction::new(ontology, snapshot, evidence, stop)?;
    for fact in &selected.data {
        if stop() {
            return Err(Decline::Assertion);
        }
        let Axiom::DataPropertyAssertion(property, _, term) = ontology.axioms[fact.axiom] else {
            unreachable!("admission selects the data assertions");
        };
        reduction.assertion(
            property,
            term,
            fact.value.as_ref(),
            ontology.sources[fact.axiom].len(),
            evidence,
        )?;
    }
    reduction.finish(ontology, snapshot)
}

fn imports(snapshot: &Snapshot) -> Option<BTreeSet<String>> {
    use nrese_engine::{QuadPattern, ReadModel};
    use nrese_rdf::NamedNodeRef;
    let id = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    let Some(predicate) = id("http://www.w3.org/2002/07/owl#imports") else {
        return Some(BTreeSet::new());
    };
    let pattern = |predicate, subject, object| QuadPattern {
        subject,
        predicate: Some(predicate),
        object,
        ..QuadPattern::all()
    };
    let read = |quad: nrese_engine::EncodedQuad| {
        lexical(
            snapshot,
            quad.graph.raw(),
            [quad.subject.raw(), quad.predicate.raw(), quad.object.raw()],
        )
    };
    let ontology = id("http://www.w3.org/2002/07/owl#Ontology");
    let rdf_type = id("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let version = id("http://www.w3.org/2002/07/owl#versionIRI");
    let mut links = BTreeSet::new();
    for arc in snapshot.quads_for_pattern_in(ReadModel::Asserted, &pattern(predicate, None, None)) {
        links.insert(read(arc)?);
        if let Some((rdf_type, ontology)) = rdf_type.zip(ontology) {
            for header in snapshot.quads_for_pattern_in(
                ReadModel::Asserted,
                &pattern(rdf_type, Some(arc.object), Some(ontology)),
            ) {
                links.insert(read(header)?);
            }
        }
        if let Some(version) = version {
            for header in snapshot.quads_for_pattern_in(
                ReadModel::Asserted,
                &pattern(version, None, Some(arc.object)),
            ) {
                links.insert(read(header)?);
            }
        }
    }
    Some(links)
}
