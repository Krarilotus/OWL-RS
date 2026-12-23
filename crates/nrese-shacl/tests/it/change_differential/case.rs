use std::collections::HashSet;

use nrese_engine::{
    EncodedQuad, EncodedTriple, Engine, EngineConfig, GraphSelector, Snapshot, Transaction,
};
use nrese_rdf::{GraphName, NamedNode, NamedNodeRef, Quad, Term};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_shacl::{
    Selection, Shapes, SparqlFreeShapes, StoredRead, ValidationReport, ValidationView, compile,
    validate, validate_changes, validate_shapes_change,
};
use nrese_sparql::{CancellationToken, QueryEvaluationError, Resources};

use super::gaps::EntryPoint;
use super::observe::{Observation, Observer};
use super::stops::{Outcome, Stop, Trip};

const PREFIXES: &str = "
    @prefix ex: <http://example.com/> .
    @prefix sh: <http://www.w3.org/ns/shacl#> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
    @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
";

pub(super) fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{local}"))
}

pub(super) fn quads(turtle: &str) -> Vec<Quad> {
    RdfParser::from_format(RdfFormat::TriG)
        .for_slice(format!("{PREFIXES}{turtle}").as_bytes())
        .map(|quad| quad.expect("case RDF"))
        .collect()
}

fn shape_quads(turtle: &str) -> Vec<Quad> {
    quads(turtle)
        .into_iter()
        .map(|quad| Quad::new(quad.subject, quad.predicate, quad.object, ex("shapes")))
        .collect()
}

/// A second order of the fresh names in `quads`: the terms, each once, the last to occur first.
/// A store given them first ([`name`]) numbers most pairs of them the other way round. Not every
/// pair: a term the store names on its own keeps its place, and so may one that a later change
/// brings in.
pub(crate) fn in_reverse<'a>(quads: impl IntoIterator<Item = &'a Quad>) -> Vec<Term> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for quad in quads {
        let graph = match &quad.graph_name {
            GraphName::NamedNode(node) => Some(node.clone().into()),
            GraphName::BlankNode(node) => Some(node.clone().into()),
            GraphName::DefaultGraph => None,
        };
        let triple = [
            quad.subject.clone().into(),
            quad.predicate.clone().into(),
            quad.object.clone(),
        ];
        terms.extend(
            (triple.into_iter().chain(graph)).filter(|term: &Term| seen.insert(term.clone())),
        );
    }
    terms.reverse();
    terms
}

/// Gives `terms` their ids in `engine`, in this order; no statement holds them yet.
pub(crate) fn name(engine: &Engine, terms: &[Term]) {
    let tx = engine.transaction();
    for term in terms {
        tx.intern(term.as_ref());
    }
}

#[derive(Clone, Default)]
pub(super) struct Step {
    pub add: Vec<Quad>,
    pub remove: Vec<Quad>,
    pub infer: Vec<Quad>,
    pub retract: Vec<Quad>,
    pub shapes: Option<String>,
}

impl Step {
    pub fn insert(turtle: &str) -> Self {
        Self {
            add: quads(turtle),
            ..Self::default()
        }
    }

    pub fn delete(turtle: &str) -> Self {
        Self {
            remove: quads(turtle),
            ..Self::default()
        }
    }

    /// Whether the step edits the shapes graph: its shapes, or any asserted quad in it, with
    /// whatever else the step changes. Such a step goes through the shapes change entry point
    /// too, as the store sends it.
    pub fn edits_the_shapes_graph(&self) -> bool {
        let in_shapes = |quad: &Quad| quad.graph_name == GraphName::NamedNode(ex("shapes"));
        self.shapes.is_some() || self.add.iter().chain(&self.remove).any(in_shapes)
    }
}

#[derive(Clone)]
pub(super) struct Case {
    pub asserted: Vec<Quad>,
    pub inferred: Vec<Quad>,
    pub shapes: Option<String>,
    pub steps: Vec<Step>,
    pub fresh_value: bool,
    pub equality: bool,
    pub stop: Option<(EntryPoint, Stop)>,
    /// Stops every validation of the case once cancelled: a shrink attempt's deadline.
    pub cancellation: Option<CancellationToken>,
}

impl Case {
    pub fn new(shapes: impl Into<String>, data: &str, step: Step) -> Self {
        Self {
            asserted: quads(data),
            inferred: vec![],
            shapes: Some(shapes.into()),
            steps: vec![step],
            fresh_value: false,
            equality: false,
            stop: None,
            cancellation: None,
        }
    }

    fn resources(&self) -> Resources {
        Resources {
            cancellation: self.cancellation.clone(),
            ..Resources::default()
        }
    }

    /// The shapes at the start, then those each step sets.
    fn shapes_rdf(&self) -> Vec<Vec<Quad>> {
        std::iter::once(&self.shapes)
            .chain(self.steps.iter().map(|step| &step.shapes))
            .map(|turtle| shape_quads(turtle.as_deref().unwrap_or_default()))
            .collect()
    }

    pub fn run(&self) -> Result<Vec<Evaluation>, String> {
        self.run_naming(&[], &self.shapes_rdf())
    }

    /// [`Self::run`], then the same case in a store given a second order of its fresh names
    /// ([`in_reverse`], for which every step's shapes come before the data's changes). Both read
    /// one parse of the shapes, so a blank node has one label in both.
    pub fn run_in_both_orders(&self) -> Result<[Vec<Evaluation>; 2], String> {
        let shapes = self.shapes_rdf();
        let edits = (self.steps.iter())
            .flat_map(|step| [&step.remove, &step.add, &step.retract, &step.infer]);
        let quads = std::iter::once(&self.asserted)
            .chain(&shapes)
            .chain([&self.inferred])
            .chain(edits)
            .flatten();
        let reversed = in_reverse(quads);
        Ok([
            self.run_naming(&[], &shapes)?,
            (self.run_naming(&reversed, &shapes))
                .map_err(|error| format!("in the second order: {error}"))?,
        ])
    }

    /// Runs the case in a store that names the terms `first` before any other.
    fn run_naming(&self, first: &[Term], shapes: &[Vec<Quad>]) -> Result<Vec<Evaluation>, String> {
        let engine = Engine::new(EngineConfig::default()).map_err(|error| error.to_string())?;
        name(&engine, first);
        let mut shapes_rdf = &shapes[0];
        let mut tx = engine.transaction();
        let same_as = self.equality.then(|| {
            tx.intern(NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#sameAs").into())
        });
        tx.read_equality_as(same_as);
        // Keep the graph's name in the dictionary even for an empty set of shapes.
        tx.insert(Quad::new(ex("shapes"), ex("graph"), ex("shapes"), ex("shapes")).as_ref());
        for quad in self.asserted.iter().chain(shapes_rdf) {
            tx.insert(quad.as_ref());
        }
        for quad in &self.inferred {
            tx.insert_inferred(inferred(&tx, quad));
        }
        tx.commit().map_err(|error| error.to_string())?;
        let mut before = engine.snapshot();
        let shapes_id = before
            .lookup(ex("shapes").as_ref().into())
            .expect("shapes graph");
        let data = Selection::of(GraphSelector::Any).excluding(shapes_id);
        let shape_graph = Selection::asserted(GraphSelector::Exact(shapes_id));
        let compile_shapes = |snapshot: &Snapshot| {
            compile(snapshot, shape_graph).map_err(|errors| format!("case shapes: {errors:?}"))
        };
        let mut compiled = self
            .shapes
            .as_ref()
            .map(|_| compile_shapes(&before))
            .transpose()?;
        let mut evaluations = Vec::new();
        for (index, step) in self.steps.iter().enumerate() {
            // An error names its step and the validation it came from.
            let at = |phase: &'static str| {
                move |error: String| format!("step {}, {phase}: {error}", index + 1)
            };
            let mut tx = engine.transaction();
            if step.shapes.is_some() {
                for quad in shapes_rdf {
                    // Transaction::remove resolves the quad and calls remove_encoded.
                    tx.remove(quad.as_ref());
                }
                shapes_rdf = &shapes[index + 1];
                for quad in shapes_rdf {
                    tx.insert(quad.as_ref());
                }
            }
            for quad in &step.remove {
                tx.remove(quad.as_ref());
            }
            for quad in &step.add {
                tx.insert(quad.as_ref());
            }
            for quad in &step.retract {
                tx.remove_inferred(inferred(&tx, quad));
            }
            for quad in &step.infer {
                tx.insert_inferred(inferred(&tx, quad));
            }
            let changed = tx
                .inserted()
                .chain(tx.deleted())
                .chain(
                    tx.inferred_inserted()
                        .chain(tx.inferred_deleted())
                        .map(EncodedTriple::in_default_graph),
                )
                .collect::<Vec<_>>();
            (tx.commit().map_err(|error| error.to_string())).map_err(at("commit"))?;
            let after = engine.snapshot();
            let observer = Observer::new(&before, &after, self.fresh_value);
            let empty = Shapes::default();
            let shapes_before = compiled.as_ref().unwrap_or(&empty);
            let reference = |snapshot, shapes| {
                let report = validate(snapshot, shapes, data, &self.resources())
                    .map_err(|error| format!("reference stopped: {error}"))?;
                observer.observe(&report)
            };
            let full_before = reference(&before, shapes_before).map_err(at("full before"))?;
            let full_after = reference(&after, shapes_before).map_err(at("full after"))?;
            let observe = |entry, next_shapes: Option<&Shapes>| {
                let prior = if next_shapes.is_some() {
                    compiled.as_ref()
                } else {
                    Some(shapes_before)
                };
                let stop = self
                    .stop
                    .filter(|(api, _)| *api == entry)
                    .map(|(_, stop)| stop);
                let resources = stop.map_or_else(|| self.resources(), Stop::resources);
                let (result, tripped) = if let Some(endpoint @ (Stop::Before | Stop::After)) = stop
                {
                    let trip = Trip::new(resources.cancellation.as_ref().expect("stop token"));
                    let stop = || trip.stop();
                    let keep_reading = || false;
                    let [earlier, later]: [&(dyn Fn() -> bool + Sync); 2] =
                        if endpoint == Stop::Before {
                            [&stop, &keep_reading]
                        } else {
                            [&keep_reading, &stop]
                        };
                    let core = |snapshot| {
                        compile_shapes(snapshot).map(|shapes| {
                            SparqlFreeShapes::new(shapes).expect("cancellation uses core shapes")
                        })
                    };
                    let before_core = prior.map(|_| core(&before)).transpose()?;
                    let after_core = next_shapes.map(|_| core(&after)).transpose()?;
                    let result = check(
                        &StoredRead::new(&before, &|_| true, earlier),
                        &StoredRead::new(&after, &|_| true, later),
                        before_core.as_ref(),
                        after_core.as_ref(),
                        data,
                        &changed,
                        &resources,
                    );
                    (result, Some((endpoint, trip.tripped())))
                } else {
                    (
                        check(
                            &before,
                            &after,
                            prior,
                            next_shapes,
                            data,
                            &changed,
                            &resources,
                        ),
                        None,
                    )
                };
                match (result, tripped) {
                    (Ok(report), _) => observer.observe(&report).map(Outcome::Report),
                    (Err(QueryEvaluationError::MemoryLimit(_)), _) => Ok(Outcome::MemoryLimit),
                    (Err(QueryEvaluationError::Cancelled), Some((endpoint, tripped))) => {
                        Ok(Outcome::Cancelled {
                            before: endpoint == Stop::Before && tripped,
                            after: endpoint == Stop::After && tripped,
                        })
                    }
                    (Err(error), _) => Err(error.to_string()),
                }
            };
            evaluations.push(Evaluation {
                step: index + 1,
                entry: EntryPoint::Data,
                before: full_before.clone(),
                after: full_after,
                actual: observe(EntryPoint::Data, None).map_err(at("Data"))?,
            });
            if step.edits_the_shapes_graph() {
                let shapes_after = compile_shapes(&after).map_err(at("shapes after"))?;
                let full_after =
                    reference(&after, &shapes_after).map_err(at("full after, Shapes"))?;
                evaluations.push(Evaluation {
                    step: index + 1,
                    entry: EntryPoint::Shapes,
                    before: full_before,
                    after: full_after,
                    actual: observe(EntryPoint::Shapes, Some(&shapes_after))
                        .map_err(at("Shapes"))?,
                });
                compiled = Some(shapes_after);
            }
            before = after;
        }
        Ok(evaluations)
    }
}

fn check<V: ValidationView>(
    before: &V,
    after: &V,
    shapes_before: Option<&V::Compiled>,
    shapes_after: Option<&V::Compiled>,
    data: Selection,
    changed: &[EncodedQuad],
    resources: &Resources,
) -> Result<ValidationReport, QueryEvaluationError> {
    if let Some(shapes_after) = shapes_after {
        validate_shapes_change(before, shapes_before, after, shapes_after, data, resources)
    } else {
        validate_changes(
            before,
            after,
            shapes_before.expect("data change shapes"),
            data,
            changed,
            resources,
        )
    }
}

fn inferred(tx: &Transaction<'_>, quad: &Quad) -> EncodedTriple {
    let quad = quad.as_ref();
    assert!(quad.graph_name.is_default_graph());
    EncodedTriple::new(
        tx.intern(quad.subject.into()),
        tx.intern(quad.predicate.into()),
        tx.intern(quad.object),
    )
}

pub(super) struct Evaluation {
    pub step: usize,
    pub entry: EntryPoint,
    pub before: Observation,
    pub after: Observation,
    pub actual: Outcome,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validation_tests::FRESH_VALUE_SHAPES;

    // Spec: an error names its step and the validation it came from, so shrinking can't
    // pass it off as the same error at another step.
    #[test]
    fn an_error_names_its_step() {
        let mut case = Case::new(FRESH_VALUE_SHAPES, "", Step::default());
        // A query's fresh value where the case expects none is an error, here at step 2.
        case.steps.push(Step::insert("ex:a ex:p ex:b ."));
        let error = case.run().err().expect("an unexpected fresh value");
        assert!(error.starts_with("step 2, full after: "), "{error}");
    }
}
