//! Evaluate the claimed interpretation against the selected OWL axioms.

use super::*;
use nrese_engine::{QuadPattern, ReadModel};
use nrese_owl::{BuiltinProperties, ObjProp, Treatments};
use nrese_rdf::NamedNodeRef;

pub(crate) fn manifest(snapshot: &Snapshot) -> BTreeSet<String> {
    snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(|quad| {
            lexical(
                snapshot,
                quad.graph.raw(),
                [quad.subject.raw(), quad.predicate.raw(), quad.object.raw()],
            )
            .expect("an asserted quad has lexical terms")
        })
        .collect()
}

pub(crate) fn same_recipe(left: &BoundModel, right: &BoundModel) -> bool {
    left.recipe == right.recipe
}

pub(crate) fn shares_recipe(left: &BoundModel, right: &BoundModel) -> bool {
    Arc::ptr_eq(&left.recipe, &right.recipe)
}

pub(crate) fn verifies(snapshot: &Snapshot, bound: &BoundModel) -> bool {
    if !bound.is_at(snapshot.asserted_identity()) {
        return false;
    }
    evaluate(snapshot, &bound.recipe).unwrap_or(false)
}

fn evaluate(snapshot: &Snapshot, recipe: &Recipe) -> Option<bool> {
    let asserted = manifest(snapshot);
    if recipe.interpretation != INTERPRETATION_VERSION
        || recipe.datatype_map != DATATYPE_MAP_VERSION
        || recipe.selection != SELECTION
        || imports(snapshot)? != recipe.imports
        || crate::dl::query::unread_imports(snapshot, None, &|| false)
            .next()
            .is_some()
        || !recipe
            .projection_supports
            .values()
            .flatten()
            .chain(recipe.values.iter().flat_map(|value| &value.support))
            .all(|statement| asserted.contains(statement))
    {
        return Some(false);
    }
    let (ontology, _) = crate::dl::source::read_premise(
        snapshot,
        &Budget::unlimited(),
        &Treatments::default(),
        true,
    )
    .ok()?;
    let definitions = ontology
        .axioms
        .iter()
        .filter_map(|axiom| match *axiom {
            Axiom::DatatypeDefinition(name, range) => Some((name, range)),
            _ => None,
        })
        .collect();
    let mut ranges =
        Ranges::from_parts(ontology.ranges.clone(), ontology.data.clone(), definitions);
    ranges.finish();
    if !(0..ontology.ranges.len() as u32).all(|i| ranges.eval(RangeId(i)).is_exact()) {
        return Some(false);
    }
    let property = |name: &str| {
        snapshot
            .lookup(NamedNodeRef::new_unchecked(name).into())
            .map(TermId::raw)
    };
    let mut rows = BTreeMap::<Term, BTreeSet<Value>>::new();
    for axiom in &ontology.axioms {
        if let Axiom::DataPropertyAssertion(p, _, term) = *axiom {
            rows.entry(p).or_default().insert(ranges.value(term).ok()?);
        }
    }
    for seed in &recipe.values {
        rows.entry(property(&seed.property)?)
            .or_default()
            .insert(seed.value.clone());
    }
    let sources = rows.clone();
    for (from, into) in &recipe.projection {
        if let Some(source) = sources.get(&property(from)?) {
            rows.entry(property(into)?)
                .or_default()
                .extend(source.iter().cloned());
        }
    }
    let model = Interpretation {
        ontology: &ontology,
        ranges,
        rows,
    };
    for seed in &recipe.values {
        let p = property(&seed.property)?;
        for anchor in &seed.support {
            let justified = ontology.axioms.iter().enumerate().any(|(i, axiom)| {
                ontology.sources[i].iter().any(|source| {
                    source
                        .triples
                        .first()
                        .and_then(|&triple| lexical(snapshot, source.graph, triple))
                        .as_ref()
                        == Some(anchor)
                }) && model.justifies_value(axiom, p, seed)
            });
            if !justified {
                return Some(false);
            }
        }
    }
    Some(ontology.axioms.iter().all(|axiom| model.axiom(axiom)))
}

struct Interpretation<'a> {
    ontology: &'a Ontology,
    ranges: Ranges,
    rows: BTreeMap<Term, BTreeSet<Value>>,
}

impl Interpretation<'_> {
    fn justifies_value(&self, axiom: &Axiom, property: Term, seed: &SchemaValue) -> bool {
        use Axiom::*;
        let roots = match axiom {
            SubClassOf(a, b) => vec![*a, *b],
            EquivalentClasses(items) => items.clone(),
            ObjectPropertyDomain(_, class)
            | ObjectPropertyRange(_, class)
            | DataPropertyDomain(_, class)
            | ClassAssertion(class, _)
            | HasKey(class, ..) => vec![*class],
            _ => return false,
        };
        roots
            .into_iter()
            .any(|class| self.justifies_in_class(class, property, seed))
    }

    fn justifies_in_class(&self, class: ExprId, p: Term, seed: &SchemaValue) -> bool {
        use ClassExpr::*;
        match self.ontology.class(class) {
            And(items) | Or(items) => items.iter().any(|&id| self.justifies_in_class(id, p, seed)),
            Some(_, filler)
            | All(_, filler)
            | Min(_, _, filler)
            | Max(_, _, filler)
            | Exact(_, _, filler) => self.justifies_in_class(*filler, p, seed),
            DataSome(property, range)
            | DataMin(1, property, range)
            | DataExact(1, property, range) => {
                seed.witness && p == *property && self.member(&seed.value, *range)
            }
            DataHasValue(property, term) => {
                !seed.witness
                    && p == *property
                    && self
                        .ranges
                        .value(*term)
                        .is_ok_and(|value| value == seed.value)
            }
            _ => false,
        }
    }

    fn role(&self, property: ObjProp) -> bool {
        Some(property.named()) != self.ontology.builtin.bottom_object
    }

    fn ordinary(&self, property: Term) -> impl Iterator<Item = &Value> {
        self.rows.get(&property).into_iter().flatten()
    }

    fn member(&self, value: &Value, range: RangeId) -> bool {
        self.ranges.eval(range).under.contains(value)
    }

    fn data_count(&self, property: Term, range: RangeId) -> usize {
        self.ordinary(property)
            .filter(|value| self.member(value, range))
            .count()
    }

    fn class(&self, expression: ExprId) -> bool {
        use ClassExpr::*;
        match self.ontology.class(expression) {
            Class(_) | Thing => true,
            Nothing => false,
            And(items) => items.iter().all(|&item| self.class(item)),
            Or(items) => items.iter().any(|&item| self.class(item)),
            Not(item) => !self.class(*item),
            OneOf(names) => !names.is_empty(),
            Some(property, filler) => self.role(*property) && self.class(*filler),
            All(property, filler) => !self.role(*property) || self.class(*filler),
            HasValue(property, _) | HasSelf(property) => self.role(*property),
            Min(count, property, filler) => {
                (*count as usize) <= usize::from(self.role(*property) && self.class(*filler))
            }
            Max(count, property, filler) => {
                (*count as usize) >= usize::from(self.role(*property) && self.class(*filler))
            }
            Exact(count, property, filler) => {
                (*count as usize) == usize::from(self.role(*property) && self.class(*filler))
            }
            DataSome(property, filler) => self.data_count(*property, *filler) > 0,
            DataAll(property, filler) => self.ordinary(*property).all(|v| self.member(v, *filler)),
            DataHasValue(property, term) => self.data_has(*property, *term),
            DataMin(count, property, filler) => {
                self.data_count(*property, *filler) >= *count as usize
            }
            DataMax(count, property, filler) => {
                self.data_count(*property, *filler) <= *count as usize
            }
            DataExact(count, property, filler) => {
                self.data_count(*property, *filler) == *count as usize
            }
        }
    }

    fn data_has(&self, property: Term, term: Term) -> bool {
        self.ranges.value(term).is_ok_and(|value| {
            Some(property) == self.ontology.builtin.top_data
                || self.ordinary(property).any(|held| held == &value)
        })
    }

    fn data_inclusion(&self, property: Term, into: Term) -> bool {
        let BuiltinProperties {
            top_data,
            bottom_data,
            ..
        } = self.ontology.builtin;
        if Some(into) == top_data || Some(property) == bottom_data {
            return true;
        }
        if Some(property) == top_data {
            return false;
        }
        self.ordinary(property)
            .all(|v| self.ordinary(into).any(|w| v == w))
    }

    fn axiom(&self, axiom: &Axiom) -> bool {
        use Axiom::*;
        match axiom {
            Declaration(..) | SameIndividual(_) | HasKey(..) => true,
            SubClassOf(a, b) => !self.class(*a) || self.class(*b),
            EquivalentClasses(items) => all_equal(items.iter().map(|&class| self.class(class))),
            DisjointClasses(items) => items.iter().filter(|&&class| self.class(class)).count() <= 1,
            DisjointUnion(name, items) => {
                let covered = items.iter().filter(|&&class| self.class(class)).count();
                covered <= 1 && self.class(*name) == (covered == 1)
            }
            SubObjectPropertyOf(chain, property) => {
                !chain.iter().all(|&role| self.role(role)) || self.role(*property)
            }
            EquivalentObjectProperties(items) => {
                all_equal(items.iter().map(|&role| self.role(role)))
            }
            DisjointObjectProperties(items) => {
                items.iter().filter(|&&role| self.role(role)).count() <= 1
            }
            InverseObjectProperties(a, b) => self.role(*a) == self.role(*b),
            ObjectPropertyDomain(role, class) | ObjectPropertyRange(role, class) => {
                !self.role(*role) || self.class(*class)
            }
            ObjectCharacteristic(
                Characteristic::Irreflexive | Characteristic::Asymmetric,
                role,
            ) => !self.role(*role),
            ObjectCharacteristic(Characteristic::Reflexive, role) => self.role(*role),
            ObjectCharacteristic(_, _) => true,
            SubDataPropertyOf(a, b) => self.data_inclusion(*a, *b),
            EquivalentDataProperties(items) => items
                .iter()
                .all(|&a| items.iter().all(|&b| self.data_inclusion(a, b))),
            DisjointDataProperties(items) => items.iter().enumerate().all(|(i, &a)| {
                items[i + 1..]
                    .iter()
                    .all(|&b| self.ordinary(a).all(|v| self.ordinary(b).all(|w| v != w)))
            }),
            DataPropertyDomain(property, class) => {
                self.ordinary(*property).next().is_none() || self.class(*class)
            }
            DataPropertyRange(property, range) => {
                self.ordinary(*property).all(|v| self.member(v, *range))
            }
            FunctionalDataProperty(property) => self.ordinary(*property).nth(1).is_none(),
            DatatypeDefinition(_, range) => self.ranges.eval(*range).is_exact(),
            ClassAssertion(expression, _) => self.class(*expression),
            ObjectPropertyAssertion(property, ..) => self.role(ObjProp::Named(*property)),
            NegativeObjectPropertyAssertion(property, ..) => !self.role(ObjProp::Named(*property)),
            DataPropertyAssertion(property, _, term) => self.data_has(*property, *term),
            NegativeDataPropertyAssertion(property, _, term) => !self.data_has(*property, *term),
            DifferentIndividuals(items) => items.len() < 2,
        }
    }
}

fn all_equal(mut values: impl Iterator<Item = bool>) -> bool {
    values
        .next()
        .is_none_or(|first| values.all(|value| value == first))
}

/// A defined datatype can stand for a range. The RDF syntax cannot use its
/// alias as a literal's tag or as the base of a facet restriction.
#[test]
fn defined_datatypes_only_stand_for_ranges() {
    let (alias, integer, facet, term) = (1, 2, 3, 4);
    let alias_name = "urn:fixture:defined";
    let mut ontology = Ontology::default();
    ontology.data.iris.insert(alias, alias_name.to_owned());
    ontology
        .data
        .iris
        .insert(integer, Datatype::Integer.iri().to_owned());
    let defined_by = RangeId(ontology.ranges.intern(DataRange::Datatype(integer)));
    let use_alias = RangeId(ontology.ranges.intern(DataRange::Datatype(alias)));
    let schema = Schema {
        definitions: BTreeMap::from([(alias, defined_by)]),
        ..Schema::default()
    };
    let (ranges, _) = schema_ranges(&ontology, &schema).expect("a defined range can be expanded");
    assert!(
        ranges
            .eval(use_alias)
            .under
            .contains(&Value::parse("1", Datatype::Integer, None).unwrap())
    );

    ontology.data.literals.insert(
        term,
        nrese_owl::Literal {
            lexical: "1".to_owned(),
            datatype: Some(alias_name.to_owned()),
            language: None,
        },
    );
    assert!(schema_ranges(&ontology, &schema).is_none());
    ontology.data.literals.insert(
        term,
        nrese_owl::Literal {
            lexical: "1".to_owned(),
            datatype: Some(Datatype::Integer.iri().to_owned()),
            language: None,
        },
    );
    ontology.data.iris.insert(
        facet,
        "http://www.w3.org/2001/XMLSchema#minInclusive".to_owned(),
    );
    ontology
        .ranges
        .intern(DataRange::Restriction(alias, vec![(facet, term)]));
    assert!(schema_ranges(&ontology, &schema).is_none());
}
