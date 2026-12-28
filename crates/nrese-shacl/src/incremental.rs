//! Incremental validation (design §7, slice C2): the results a change introduces.
//!
//! A shape's results for a focus node depend only on the statements its paths reach from
//! the node (and from nested shapes' value nodes), on those nodes' types, and on whether
//! the node is a focus node. A changed statement `(s p o)` can therefore only change the
//! results of focus nodes from which `s` or `o` is reachable along a prefix of a path the
//! shape reads: they are found by following those prefixes backwards from `s` and `o`,
//! before and after the change. Nested shapes (`sh:node`, `sh:property`, the logical and
//! qualified components) work on value nodes: their affected nodes are carried back along
//! the parent's path the same way.
//!
//! The affected focus nodes supply the candidate results. A candidate is new only if no
//! validation route in the state before produced it, including routes from unaffected
//! focus nodes. Reverse route searches share a limit of [`MAX_AFFECTED`] pair visits per
//! call. At the limit, the reporting roots are validated whole in the state before.
//!
//! Some shapes can't be bounded this way, and are validated whole: closed shapes (any
//! predicate counts), SPARQL constraints (a query reads anything), and any shape when a
//! changed statement is an `rdfs:subClassOf` (class membership of every node may move).
//! So is a shape whose affected nodes pass [`MAX_AFFECTED`]. When an active target can
//! reach a cycle through active shapes, the difference is taken over both full reports.
//! Changes to equality expansion compare both full reports. Otherwise the walk
//! reads changed statements through their existing equality classes.

use std::borrow::Borrow;
use std::cell::LazyCell;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::sync::Arc;

use nrese_engine::{EncodedQuad, EqualityClasses, GraphSelector, Snapshot, TermId};
use nrese_exec::{Budget, ChargedMap, ChargedVec, POLL_UNITS, Reservation};
use nrese_rdf::Term;
use nrese_sparql::{QueryEvaluationError, ReadView, Resources};

use crate::ValidationView;
use crate::graph::{GraphView, Selection};
use crate::input::reader;
use crate::model::{Constraint, Path, Shape, ShapeRef, Shapes, Target};
use crate::nested_walk::Suspended;
use crate::path;
use crate::report::{ValidationReport, decode};
use crate::validate::{self, RawResult, ResultTerm, Validator};

mod before_routes;
mod reached;
#[cfg(test)]
mod tests;

use before_routes::BeforeRoutes;
use reached::Reached;

/// Affected nodes per shape or reverse route pair visits per call before whole-root
/// validation: following that many nodes back costs about what a full validation does.
pub(crate) const MAX_AFFECTED: usize = 100_000;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS_SUB_CLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";

struct Prepared<'a, V> {
    reader: &'a V,
    snapshot: Option<&'a Snapshot>,
}

fn prepare(
    view: &impl ValidationView,
) -> Result<Prepared<'_, impl ReadView + Sync>, QueryEvaluationError> {
    let snapshot = view.engine_snapshot();
    if snapshot.is_some_and(Snapshot::reads_canonically) {
        return Err(QueryEvaluationError::Unsupported(
            "SHACL validation of canonical equality views".into(),
        ));
    }
    Ok(Prepared {
        reader: reader(view),
        snapshot,
    })
}

/// The results that `changed` (the statements inserted and deleted, asserted and inferred)
/// introduce in `data`: results among the affected focus nodes in `after` that no
/// targeted validation in `before` produced. A change in equality expansion compares
/// both full reports. Both views must share one dictionary (a
/// transaction and its base snapshot do), and `shapes` must be compiled from it.
///
/// Both validations run on `resources` and stop as [`crate::validate`] does: a stop in
/// either state is the outcome, never a difference of partial results.
pub fn validate_changes<V: ValidationView>(
    before: &V,
    after: &V,
    shapes: &V::Compiled,
    data: Selection,
    changed: &[EncodedQuad],
    resources: &Resources,
) -> Result<ValidationReport, QueryEvaluationError> {
    let before = prepare(before)?;
    let after = prepare(after)?;
    validate_prepared_changes(
        [before, after],
        shapes.borrow(),
        data,
        changed,
        resources,
        MAX_AFFECTED,
    )
}

fn validate_prepared_changes<V: ReadView + Sync>(
    views: [Prepared<'_, V>; 2],
    shapes: &Shapes,
    data: Selection,
    changed: &[EncodedQuad],
    resources: &Resources,
    route_limit: usize,
) -> Result<ValidationReport, QueryEvaluationError> {
    let [before, after] = &views;
    if let Some(report) =
        validate_data_incrementally(&views, shapes, data, changed, resources, route_limit)?
    {
        return Ok(report);
    }
    validate_data_full(before.reader, after.reader, shapes, data, resources)
}

#[cfg(test)]
pub(crate) fn validate_changes_with_probe<V: ReadView + Sync>(
    readers: [&V; 2],
    shapes: &Shapes,
    data: Selection,
    changed: &[EncodedQuad],
    resources: &Resources,
    route_limit: usize,
) -> Result<ValidationReport, QueryEvaluationError> {
    let views = readers.map(|reader| Prepared {
        reader,
        snapshot: reader.snapshot(),
    });
    validate_prepared_changes(views, shapes, data, changed, resources, route_limit)
}

/// The affected walk, or `None` when all roots need whole validation.
fn validate_data_incrementally<V: ReadView + Sync>(
    [before, after]: &[Prepared<'_, V>; 2],
    shapes: &Shapes,
    data: Selection,
    changed: &[EncodedQuad],
    resources: &Resources,
    route_limit: usize,
) -> Result<Option<ValidationReport>, QueryEvaluationError> {
    resources.check()?;
    if equality_changes(before.snapshot, after.snapshot) {
        return Ok(None);
    }
    let classes = match before.snapshot {
        Some(snapshot) if !changed.is_empty() => snapshot
            .equality_classes_visiting(&|_| resources.check().is_ok())
            .map_err(|_| QueryEvaluationError::Cancelled)?
            .filter(|classes| !classes.is_empty()),
        _ => None,
    };
    let (before, after) = (before.reader, after.reader);
    let classes = classes.as_deref();
    let default_copies = in_selection(data, TermId::DEFAULT_GRAPH);
    // A SPARQL constraint can read any graph by its name ([`Selection::query_dataset`]): beside
    // one, no change is left out for its graph.
    let any_graph = LazyCell::new(|| shapes.uses_sparql());
    let mut selected = Vec::new();
    for chunk in changed.chunks(CHECK_EVERY) {
        resources.check()?;
        selected.extend(
            chunk
                .iter()
                .copied()
                .filter(|quad| row_selected(data, *quad, classes, default_copies) || *any_graph),
        );
    }
    let changed = selected;
    if shapes.has_cycles && !changed.is_empty() {
        // A cycle can carry a change arbitrarily far. A finding can also be reached from
        // several targets, so a finding reached by a new route may already be in the report.
        return Ok(None);
    }
    let graph_before =
        GraphView::new(before, data).with_cancellation(resources.cancellation.as_ref());
    let graph_after =
        GraphView::new(after, data).with_cancellation(resources.cancellation.as_ref());
    let sub_class_of = graph_after.iri(RDFS_SUB_CLASS_OF);
    let mut classes_moved = false;
    if let Some(predicate) = sub_class_of {
        let class = classes.and_then(|classes| classes.class_of(predicate));
        for chunk in changed.chunks(CHECK_EVERY) {
            resources.check()?;
            if chunk.iter().any(|q| {
                q.predicate == predicate
                    || class
                        .is_some_and(|members| members.binary_search(&q.predicate.raw()).is_ok())
            }) {
                classes_moved = true;
                break;
            }
        }
    }
    // Both states tell a query's terms stored or computed by the state after's dictionary:
    // one term, one form in both ([`ResultTerm`]).
    let frontier = |term: &Term| graph_after.lookup(term);
    // The state before's focus-node failures are matched against the state after's by key,
    // where its own evaluation of a shape's nodes (not a route probe) makes them; none is
    // kept. Declared before the validators, so dropped after them.
    let matches = validate::Matches::new(resources);
    matches.open(false);
    let validator_before = Validator::matching(before, shapes, data, resources, &matches)
        .with_frontier(&frontier)
        .comparing();
    let validator_after = Validator::new(after, shapes, data, resources)
        .comparing()
        .keyed();
    let mut introduced: BTreeSet<RawResult> = BTreeSet::new();
    if !changed.is_empty() {
        let walk_budget = resources.memory.part();
        let mut before_routes = None;
        let rdf_type = graph_after.iri(RDF_TYPE);
        let focus = |affected: &Option<Reached<'_>>, validator_focus: Vec<TermId>| match affected {
            Some(nodes) => validator_focus
                .into_iter()
                .take_while(|_| resources.check().is_ok())
                .filter(|node| nodes.contains(node))
                .collect::<Vec<_>>(),
            None => validator_focus,
        };
        let work = |shape: ShapeRef, nodes: Vec<TermId>| -> Vec<(ShapeRef, TermId)> {
            nodes
                .into_iter()
                .take_while(|_| resources.check().is_ok())
                .map(|node| (shape, node))
                .collect()
        };
        // A root's earlier evaluation, its results charged to the state before's validator.
        let earlier = |shape: ShapeRef, affected: &Option<Reached<'_>>| {
            validator_before.validate_all(&work(
                shape,
                focus(
                    affected,
                    validator_before.focus_nodes(&shapes.shapes[shape]),
                ),
            ))
        };
        // A root's later results against its earlier evaluation: those it introduces are
        // kept, the others freed.
        let mut compare = |shape: ShapeRef,
                           affected: &Option<Reached<'_>>,
                           after_results: Vec<RawResult>|
         -> Result<(), QueryEvaluationError> {
            let before_results = earlier(shape, affected);
            resources.check()?;
            // Charged per result found, so counted before the set drops repeated ones.
            let mut before_bytes = 0;
            let mut before = BTreeSet::new();
            for (i, result) in before_results.into_iter().enumerate() {
                if i % CHECK_EVERY == 0 {
                    resources.check()?;
                }
                before_bytes += result.retained_bytes();
                before.insert(result);
            }
            // Results kept are charged to their state's validator; those dropped here are
            // returned to it once freed.
            let already_checked = |root, focus| {
                root == shape && affected.as_ref().is_none_or(|nodes| nodes.contains(&focus))
            };
            let mut dropped = 0;
            for (i, result) in after_results.into_iter().enumerate() {
                if i % CHECK_EVERY == 0 {
                    resources.check()?;
                }
                if validator_before.has_stopped() {
                    break;
                }
                if before.contains(&result) || introduced.contains(&result) {
                    dropped += result.retained_bytes();
                    continue;
                }
                if before_routes.is_none() {
                    before_routes = Some(BeforeRoutes::new(
                        shapes,
                        &walk_budget,
                        resources,
                        route_limit,
                    )?);
                }
                let routes = before_routes
                    .as_mut()
                    .expect("the reverse shape references");
                if routes.contains(&validator_before, &graph_before, &result, already_checked)? {
                    dropped += result.retained_bytes();
                    continue;
                }
                introduced.insert(result);
            }
            validator_after.release(dropped);
            drop(before);
            validator_before.release(before_bytes);
            Ok(())
        };
        // Each root's results are compared as it is taken, one root at a time, with no
        // earlier failure matched. The failures are matched once every root's later ones are
        // indexed, against every earlier failure whatever route made it: where the later side
        // failed at a focus node, the earlier side runs once more for each root that can
        // fail there, its results freed root by root, so neither the order of the roots nor
        // a route the change removed decides which failures remain.
        for shape in shapes.targeted() {
            // After a stop in either state the difference means nothing: it is the outcome.
            if validator_after.stopped() || validator_before.stopped() {
                break;
            }
            let after_focus = validator_after.focus_nodes(&shapes.shapes[shape]);
            resources.check()?;
            if after_focus.is_empty() {
                continue;
            }
            let affected = if classes_moved {
                None
            } else {
                let seeds = seeds(
                    shapes,
                    shape,
                    &changed,
                    rdf_type,
                    classes,
                    resources,
                    &walk_budget,
                )?;
                match seeds {
                    Some(seeds) => affected(
                        shapes,
                        shape,
                        seeds.as_slice(),
                        &graph_before,
                        &graph_after,
                        &walk_budget,
                    )?
                    .filter(|nodes| nodes.len() <= MAX_AFFECTED),
                    None if classes.is_some() => return Ok(None),
                    None => None,
                }
            };
            resources.check()?;
            let made = validator_after.focus_failures();
            let after_results =
                validator_after.validate_all(&work(shape, focus(&affected, after_focus)));
            resources.check()?;
            if after_results.is_empty() && validator_after.focus_failures() == made {
                continue;
            }
            compare(shape, &affected, after_results)?;
        }
        let stopped = || validator_after.stopped() || validator_before.stopped();
        if validator_after.focus_failures() > 0 && !stopped() {
            validator_after.index_failures(&matches)?;
            for shape in shapes.targeted() {
                if stopped() {
                    break;
                }
                // Only a root whose active references reach a SPARQL check can fail at a
                // focus node (the traversal tells a closed shape alike): each such root's
                // earlier side whole, whatever its later side found.
                if predicates(shapes, shape, &mut BTreeSet::new(), resources, &walk_budget)? {
                    continue;
                }
                matches.open(true);
                let results = earlier(shape, &None);
                matches.open(false);
                let mut bytes = 0;
                for (i, result) in results.iter().enumerate() {
                    if i % CHECK_EVERY == 0 {
                        resources.check()?;
                    }
                    bytes += result.retained_bytes();
                }
                drop(results);
                validator_before.release(bytes);
                resources.check()?;
            }
        }
    }
    // A stop in either state is the outcome: what was introduced is freed before the
    // validators (and their charges) go.
    if validator_after.has_stopped() || validator_before.has_stopped() {
        introduced.clear();
    }
    // Only the state after reports its failures, less those the state before matched; the
    // report takes them over with their charge.
    let (mut failures, held_after) = validator_after.into_failures()?;
    let (earlier_failures, held_before) = validator_before.into_failures()?;
    drop(earlier_failures);
    validate::subtract(&mut failures, matches, resources)?;
    let raw: Vec<RawResult> = introduced.into_iter().collect();
    // The raw results are freed as they are decoded, then their charges returned.
    let report = decode(after, shapes, raw, failures, resources);
    drop((held_after, held_before));
    report.map(Some)
}

fn equality_changes(before: Option<&Snapshot>, after: Option<&Snapshot>) -> bool {
    before
        .zip(after)
        .is_some_and(|(before, after)| !before.shares_equality(after))
}

fn validate_data_full<V: ReadView + Sync>(
    before: &V,
    after: &V,
    shapes: &Shapes,
    data: Selection,
    resources: &Resources,
) -> Result<ValidationReport, QueryEvaluationError> {
    // Change reports are sets in raw result order ([`unique`]).
    let ((results, failures, held), _) =
        validate_full_difference(before, Some(shapes), after, shapes, data, resources)?;
    let report = decode(after, shapes, results, failures, resources);
    drop(held);
    report
}

/// The results a change of the shapes introduces in `data`: full validation against
/// `shapes_after` in `after`, less what full validation against `shapes_before` found in
/// `before` (`None`: the shapes didn't compile before, so nothing was found, and the whole
/// later validation is the outcome), each finding once, with the failures of the state
/// after less its focus-node failures the state before had too. Both views must share one
/// dictionary, and each set of shapes be compiled from it. Runs on `resources` as
/// [`crate::validate`] does.
///
/// The state before is validated only to tell the state after's results and focus-node
/// failures apart: not at all when the state after has neither, and making no failure but
/// one the state after has. So a commit that removes what failed (an unsupported
/// `sh:entailment`, a broken constraint) can't be refused by what it removes, and one that
/// leaves a focus-node failure as it was isn't refused for it. A graph-wide failure (an
/// unsupported `sh:entailment`) is the state after's whatever was before.
///
/// A result is the same finding in either compilation when its focus node, path, value,
/// shape (by node), component, source constraint, the shape's severity and the messages in
/// effect (the result's own, else the shape's) are: compared in place, nothing copied
/// (`Key`). The comparison's own storage is charged to `resources` before it is filled,
/// and it checks `resources` as it goes; only the results introduced are decoded.
pub fn validate_shapes_change<V: ValidationView>(
    before: &V,
    shapes_before: Option<&V::Compiled>,
    after: &V,
    shapes_after: &V::Compiled,
    data: Selection,
    resources: &Resources,
) -> Result<ValidationReport, QueryEvaluationError> {
    validate_shapes_change_with_outcome(before, shapes_before, after, shapes_after, data, resources)
        .map(|(report, _)| report)
}

/// The introduced findings, and whether the full validation of `after` found nothing.
pub fn validate_shapes_change_with_outcome<V: ValidationView>(
    before: &V,
    shapes_before: Option<&V::Compiled>,
    after: &V,
    shapes_after: &V::Compiled,
    data: Selection,
    resources: &Resources,
) -> Result<(ValidationReport, bool), QueryEvaluationError> {
    let before = prepare(before)?;
    let after = prepare(after)?;
    let (before, after) = (before.reader, after.reader);
    let shapes_after = shapes_after.borrow();
    let ((later, failures, held_after), clean) = validate_full_difference(
        before,
        shapes_before.map(Borrow::borrow),
        after,
        shapes_after,
        data,
        resources,
    )?;
    // The raw results are freed as they are decoded, then their charges returned.
    let report = decode(after, shapes_after, later, failures, resources);
    drop(held_after);
    report.map(|report| (report, clean))
}

fn validate_full_difference<V: ReadView + Sync>(
    before: &V,
    shapes_before: Option<&Shapes>,
    after: &V,
    shapes_after: &Shapes,
    data: Selection,
    resources: &Resources,
) -> Result<(validate::Kept, bool), QueryEvaluationError> {
    // A fresh value among its results has its comparison form, its term kept for the report.
    let purpose = validate::Purpose::Change {
        failures_too: shapes_before.is_some(),
    };
    let (raw, mut failures, held_after) =
        validate::validate_raw(after, shapes_after, data, resources, purpose)?;
    let clean = raw.is_empty() && failures.list.is_empty();
    // Declared after their charge, so dropped before it, whatever the outcome.
    let mut later = raw;
    if let Some(shapes_before) = shapes_before
        && (!later.is_empty() || !failures.keys.is_empty())
    {
        // Both states tell a query's terms stored or computed by the state after's
        // dictionary, which the state after's own ids (its shapes' paths included) are of.
        let graph_after = GraphView::new(after, data);
        let frontier = |term: &Term| graph_after.lookup(term);
        // A focus-node failure the earlier shapes gave too is not the change's: one copy
        // for each the state before had, by key. Graph-wide failures stay, whatever was before.
        let matches = validate::Matches::new(resources);
        let matching = !failures.keys.is_empty();
        matches.index(std::mem::take(&mut failures.keys), resources)?;
        let (earlier, held_before) = validate::validate_raw_results(
            before,
            shapes_before,
            data,
            resources,
            &frontier,
            matching.then_some(&matches),
        )?;
        let kept = introduced(&earlier, shapes_before, later, shapes_after, resources);
        // The earlier results are freed, then their charge returned.
        drop(earlier);
        drop(held_before);
        later = kept?;
        validate::subtract(&mut failures, matches, resources)?;
    }
    Ok((
        (
            unique(later, shapes_after, resources)?,
            failures,
            held_after,
        ),
        clean,
    ))
}

/// `results` with one witness for each finding ([`Key`]: SHACL 1.0 §2.1.3 makes a shape's
/// focus nodes a set, so a result reached from two targets is one), in raw result order.
fn unique(
    mut results: Vec<RawResult>,
    shapes: &Shapes,
    resources: &Resources,
) -> Result<Vec<RawResult>, QueryEvaluationError> {
    fn order(a: &RawResult, b: &RawResult, shapes: &Shapes) -> Ordering {
        Key { result: a, shapes }.order(&Key { result: b, shapes })
    }
    resources.check()?;
    results.sort_unstable_by(|a, b| order(a, b, shapes));
    resources.check()?;
    results.dedup_by(|a, b| order(a, b, shapes).is_eq());
    results.sort_unstable();
    resources.check()?;
    Ok(results)
}

/// A message in effect, borrowed, as it is compared: a stored one by id, before any a query
/// computed, which compare by their term (a message is a literal: it holds no blank node, so
/// its term is its comparison form).
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum MessageKey<'r> {
    Stored(TermId),
    Computed(&'r Term),
}

/// A result as the same finding in any compilation of the shapes ([`validate_shapes_change`]):
/// borrowed, so comparing copies nothing.
struct Key<'r> {
    result: &'r RawResult,
    shapes: &'r Shapes,
}

impl<'r> Key<'r> {
    fn shape(&self) -> &'r Shape {
        &self.shapes.shapes[self.result.shape]
    }

    /// The messages in effect: the result's own, else its shape's (stored ones), in the
    /// order [`ResultTerm`] compares them.
    fn messages(&self) -> impl Iterator<Item = MessageKey<'r>> {
        let (own, shape) = match &self.result.messages {
            Some(own) => (own.as_slice(), &[][..]),
            None => (&[][..], self.shape().messages.as_slice()),
        };
        own.iter()
            .map(|message| match message {
                ResultTerm::Stored(id) => MessageKey::Stored(*id),
                ResultTerm::Computed(computed) => MessageKey::Computed(&computed.term),
            })
            .chain(shape.iter().map(|&id| MessageKey::Stored(id)))
    }

    fn order(&self, other: &Self) -> Ordering {
        let (a, b) = (self.result, other.result);
        a.focus
            .cmp(&b.focus)
            .then_with(|| a.component.cmp(&b.component))
            .then_with(|| self.shape().node.cmp(&other.shape().node))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.value.cmp(&b.value))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| self.shape().severity.cmp(&other.shape().severity))
            .then_with(|| self.messages().cmp(other.messages()))
    }
}

/// The results of `later` (validated against `shapes_after`) that no result of `earlier`
/// (against `shapes_before`) is the same finding as ([`Key`]); the others are freed. The
/// earlier keys' storage is charged before it is filled; `resources` is checked every
/// [`CHECK_EVERY`] keys. A refusal or a cancellation is the outcome.
fn introduced(
    earlier: &[RawResult],
    shapes_before: &Shapes,
    mut later: Vec<RawResult>,
    shapes_after: &Shapes,
    resources: &Resources,
) -> Result<Vec<RawResult>, QueryEvaluationError> {
    let mut held = Reservation::new(Arc::new(resources.memory.part()));
    held.charge(earlier.len() * std::mem::size_of::<Key<'_>>())?;
    let mut keys: Vec<Key<'_>> = Vec::with_capacity(earlier.len());
    for (i, result) in earlier.iter().enumerate() {
        if i % CHECK_EVERY == 0 {
            resources.check()?;
        }
        keys.push(Key {
            result,
            shapes: shapes_before,
        });
    }
    resources.check()?;
    keys.sort_unstable_by(Key::order);
    resources.check()?;
    // In place: the later results kept stay where they are, the others are freed.
    let mut checked = 0;
    let mut stop = None;
    later.retain(|result| {
        if stop.is_some() {
            return false;
        }
        if checked % CHECK_EVERY == 0
            && let Err(error) = resources.check()
        {
            stop = Some(error);
            return false;
        }
        checked += 1;
        let key = Key {
            result,
            shapes: shapes_after,
        };
        keys.binary_search_by(|earlier| earlier.order(&key))
            .is_err()
    });
    // The keys go before their charge.
    drop(keys);
    drop(held);
    match stop {
        Some(stop) => Err(stop),
        None => Ok(later),
    }
}

/// How many items the walk and comparison handle between resource checks.
const CHECK_EVERY: usize = 4096;

fn in_selection(data: Selection, graph: TermId) -> bool {
    let selected = match data.graphs {
        GraphSelector::Exact(selected) => graph == selected,
        GraphSelector::AnyNamed => !graph.is_default_graph(),
        _ => true,
    };
    selected && !data.excluded.contains(&Some(graph))
}

fn row_selected(
    data: Selection,
    quad: EncodedQuad,
    classes: Option<&EqualityClasses>,
    default_copies: bool,
) -> bool {
    if in_selection(data, quad.graph) {
        return true;
    }
    let Some(classes) = classes else {
        return false;
    };
    let graph_selected = classes
        .class_of(quad.graph)
        .is_some_and(|class| match data.graphs {
            GraphSelector::Exact(id) => {
                in_selection(data, id) && class.binary_search(&id.raw()).is_ok()
            }
            _ => class
                .iter()
                .any(|&id| in_selection(data, TermId::from_raw(id))),
        });
    // Inferred rows are in the default graph. A named assertion can hide an expanded
    // default copy on insertion or show it again on deletion.
    graph_selected
        || default_copies
            && !quad.graph.is_default_graph()
            && [quad.subject, quad.predicate, quad.object]
                .into_iter()
                .any(|term| classes.class_of(term).is_some())
}

/// The nodes of the changed statements that can matter to `shape`: subjects and objects
/// of statements whose predicate the shape (with its nested shapes) reads, or that decide
/// its targets. `None` for any predicate.
fn seeds<'a>(
    shapes: &Shapes,
    shape: ShapeRef,
    changed: &[EncodedQuad],
    rdf_type: Option<TermId>,
    classes: Option<&EqualityClasses>,
    resources: &Resources,
    budget: &'a Budget,
) -> Result<Option<Reached<'a>>, QueryEvaluationError> {
    let mut read = BTreeSet::new();
    let bounded = predicates(shapes, shape, &mut read, resources, budget)?;
    if let Some(rdf_type) = rdf_type {
        read.insert(rdf_type);
    }
    let cancelled = |_| QueryEvaluationError::Cancelled;
    let ticker = resources.stop().ticker().map_err(cancelled)?;
    let tick = || ticker.tick(1).map_err(cancelled);
    let check = || ticker.check().map_err(cancelled);
    let mut nodes = Reached::new(budget);
    for chunk in changed.chunks(POLL_UNITS as usize) {
        let mut batch = ChargedVec::new(budget);
        for quad in chunk {
            tick()?;
            let mut matches = !bounded || read.contains(&quad.predicate);
            if !matches && let Some(class) = classes.and_then(|c| c.class_of(quad.predicate)) {
                for id in &read {
                    tick()?;
                    matches = class.binary_search(&id.raw()).is_ok();
                    if matches {
                        break;
                    }
                }
            }
            if !matches {
                continue;
            }
            if batch.capacity() - batch.len() < 2 {
                check()?;
                batch.reserve(2)?;
                check()?;
            }
            // One key per class or singleton, so sorting deduplicates both.
            let endpoints = [quad.subject, quad.object]
                .map(|term| classes.map_or(term, |classes| classes.representative(term)));
            batch.extend_from_slice(&endpoints)?;
        }
        check()?;
        let batch = Reached::from_unsorted(batch, nodes.is_empty())?;
        check()?;
        if let Some(classes) = classes {
            // A reached representative means the entire class is already in nodes.
            // Count the whole batch before allocating room for any members.
            let mut room = MAX_AFFECTED - nodes.len();
            for &term in batch.as_slice() {
                tick()?;
                if !nodes.contains(&term) {
                    let count = classes.members_of(&term.raw()).len();
                    let Some(left) = room.checked_sub(count) else {
                        return Ok(None);
                    };
                    room = left;
                }
            }
            let mut reserve = MAX_AFFECTED - room - nodes.len();
            let merge =
                |nodes: &mut Reached<'a>, term: TermId, skip: usize, reserve: &mut usize| {
                    let key = term.raw();
                    let members = classes.members_of(&key);
                    if members.len() <= 1 {
                        return Ok(true);
                    }
                    // Reserve the batch's full growth once if it expands a class.
                    // For singletons alone the batch union makes its own reservation.
                    let additional = std::mem::take(reserve);
                    if additional != 0 {
                        check()?;
                        nodes.reserve_exact(additional)?;
                        check()?;
                    }
                    nodes.union_sorted_terms(
                        members[skip..].iter().copied().map(TermId::from_raw),
                        MAX_AFFECTED,
                        tick,
                        check,
                    )
                };
            if nodes.is_empty() {
                nodes = batch;
                reserve -= nodes.len();
                if reserve != 0 {
                    // Classes are sorted with their representative first. Walking the
                    // original keys backwards leaves the earlier keys in place.
                    for index in (0..nodes.len()).rev() {
                        tick()?;
                        let term = nodes.as_slice()[index];
                        if !merge(&mut nodes, term, 1, &mut reserve)? {
                            return Ok(None);
                        }
                    }
                }
                continue;
            }
            for &term in batch.as_slice() {
                tick()?;
                if !nodes.contains(&term) && !merge(&mut nodes, term, 0, &mut reserve)? {
                    return Ok(None);
                }
            }
        }
        if nodes.is_empty() {
            nodes = batch;
        } else if !nodes.union_sorted_terms(
            batch.as_slice().iter().copied(),
            MAX_AFFECTED,
            tick,
            check,
        )? {
            return Ok(None);
        }
    }
    Ok(Some(nodes))
}

/// Adds the predicates `shape` reads (paths, property pairs, targets) to `read`, through
/// nested shapes; `false` if it can read any predicate (closed, SPARQL).
fn predicates(
    shapes: &Shapes,
    root: ShapeRef,
    read: &mut BTreeSet<TermId>,
    resources: &Resources,
    budget: &Budget,
) -> Result<bool, QueryEvaluationError> {
    let mut seen = ChargedMap::new(budget);
    let mut pending = ChargedVec::new(budget);
    let mut current = root;
    loop {
        resources.check()?;
        let shape = &shapes.shapes[current];
        if let Some(path) = &shape.path {
            path_predicates(path, read);
        }
        for target in &shape.targets {
            if let Target::SubjectsOf(p) | Target::ObjectsOf(p) = target {
                read.insert(*p);
            }
        }
        for constraint in &shape.constraints {
            match constraint {
                Constraint::Closed(_) | Constraint::Sparql(_) => return Ok(false),
                Constraint::Equals(p)
                | Constraint::Disjoint(p)
                | Constraint::LessThan(p)
                | Constraint::LessThanOrEquals(p) => {
                    read.insert(*p);
                }
                Constraint::Nested(nested) => {
                    for child in nested.references() {
                        if child != root
                            && !shapes.shapes[child].deactivated
                            && seen.get_or_insert_with(child, || ())?.1
                        {
                            pending.push(child)?;
                        }
                    }
                }
                _ => {}
            }
        }
        let Some(next) = pending.last().copied() else {
            return Ok(true);
        };
        pending.truncate(pending.len() - 1);
        current = next;
    }
}

fn path_predicates(path: &Path, read: &mut BTreeSet<TermId>) {
    match path {
        Path::Predicate(p) => {
            read.insert(*p);
        }
        Path::Inverse(inner)
        | Path::ZeroOrMore(inner)
        | Path::OneOrMore(inner)
        | Path::ZeroOrOne(inner) => path_predicates(inner, read),
        Path::Sequence(parts) | Path::Alternative(parts) => {
            parts.iter().for_each(|part| path_predicates(part, read));
        }
    }
}

struct AffectedFrame<'a> {
    parent: Option<ShapeRef>,
    constraint: usize,
    member: usize,
    reached: Reached<'a>,
}

impl<'a> AffectedFrame<'a> {
    fn new(parent: Option<ShapeRef>, budget: &'a Budget) -> Self {
        Self {
            parent,
            constraint: 0,
            member: 0,
            reached: Reached::new(budget),
        }
    }

    /// Resumes at the next child, or signals a constraint that reads the whole graph.
    fn next_child(&mut self, shape: &Shape) -> Result<Option<ShapeRef>, ()> {
        for constraint in &shape.constraints[self.constraint..] {
            match constraint {
                Constraint::Closed(_) | Constraint::Sparql(_) => return Err(()),
                Constraint::Nested(nested) => {
                    if let Some(child) = nested.reference(self.member) {
                        self.member += 1;
                        return Ok(Some(child));
                    }
                }
                _ => {}
            }
            self.constraint += 1;
            self.member = 0;
        }
        Ok(None)
    }
}

/// The nodes whose validation against `root` (as a focus or value node) `seeds` can
/// change, in either state; `None` if unbounded. Shape references are acyclic here.
fn affected<'a, V: ReadView>(
    shapes: &Shapes,
    root: ShapeRef,
    seeds: &[TermId],
    before: &GraphView<'_, V>,
    after: &GraphView<'_, V>,
    budget: &'a Budget,
) -> Result<Option<Reached<'a>>, QueryEvaluationError> {
    if seeds.len() > MAX_AFFECTED || before.cancelled() {
        return Ok(None);
    }
    let mut callers = Suspended::new(budget);
    let mut current = root;
    let mut frame = AffectedFrame::new(None, budget);
    loop {
        let shape = &shapes.shapes[current];
        match frame.next_child(shape) {
            Err(()) => return Ok(None),
            Ok(Some(child)) => {
                if before.cancelled() {
                    return Ok(None);
                }
                if shapes.shapes[child].deactivated {
                    continue;
                }
                if child == current || callers.contains(&child) {
                    return Ok(None);
                }
                callers.park(current, frame)?;
                frame = AffectedFrame::new(Some(current), budget);
                current = child;
            }
            Ok(None) => {
                let Some(nodes) = affected_through_path(
                    shape.path.as_ref(),
                    seeds,
                    frame.reached,
                    before,
                    after,
                    budget,
                )?
                else {
                    return Ok(None);
                };
                let Some(parent) = frame.parent else {
                    return Ok(Some(nodes));
                };
                current = parent;
                frame = callers.resume(&parent);
                frame.reached.union(nodes)?;
            }
        }
    }
}

fn affected_through_path<'a, V: ReadView>(
    path: Option<&Path>,
    seeds: &[TermId],
    mut reached: Reached<'a>,
    before: &GraphView<'_, V>,
    after: &GraphView<'_, V>,
    budget: &'a Budget,
) -> Result<Option<Reached<'a>>, QueryEvaluationError> {
    let Some(path) = path else {
        // A node shape's value is its focus node.
        reached.union_sorted(seeds)?;
        return Ok(Some(reached));
    };
    // Value nodes affected, and the seeds anywhere along the path: back along every
    // prefix of it, in both states. Seeds from the change are already sorted and unique.
    let input = if reached.is_empty() {
        seeds
    } else {
        reached.union_sorted(seeds)?;
        reached.as_slice()
    };
    // Where the path may match with no step, a value node is its own focus node.
    let own = if path::may_be_empty(path) {
        input
    } else {
        seeds
    };
    let mut out = Reached::from_sorted(budget, own)?;
    let mut add = |nodes| {
        // A cancelled scan can return a partial set. Let the caller surface the stop.
        if before.cancelled() {
            return Ok(false);
        }
        let nodes = Reached::adopt(budget, nodes)?;
        out.union_sorted(nodes.as_slice())?;
        Ok::<_, QueryEvaluationError>(out.len() <= MAX_AFFECTED)
    };
    for prefix in prefixes(&normalised(path)) {
        if before.cancelled() {
            return Ok(None);
        }
        if !add(path::back(before, &prefix, input))? || !add(path::back(after, &prefix, input))? {
            return Ok(None);
        }
    }
    Ok(Some(out))
}

/// `path` with inverses pushed down to predicates, so that its prefixes are sequences of
/// forward and backward steps.
fn normalised(path: &Path) -> Path {
    fn inverse(path: &Path) -> Path {
        match path {
            Path::Predicate(_) => Path::Inverse(Box::new(path.clone())),
            Path::Inverse(inner) => normalised(inner),
            Path::Sequence(parts) => Path::Sequence(parts.iter().rev().map(inverse).collect()),
            Path::Alternative(parts) => Path::Alternative(parts.iter().map(inverse).collect()),
            Path::ZeroOrMore(inner) => Path::ZeroOrMore(Box::new(inverse(inner))),
            Path::OneOrMore(inner) => Path::OneOrMore(Box::new(inverse(inner))),
            Path::ZeroOrOne(inner) => Path::ZeroOrOne(Box::new(inverse(inner))),
        }
    }
    match path {
        Path::Predicate(_) => path.clone(),
        Path::Inverse(inner) => inverse(inner),
        Path::Sequence(parts) => Path::Sequence(parts.iter().map(normalised).collect()),
        Path::Alternative(parts) => Path::Alternative(parts.iter().map(normalised).collect()),
        Path::ZeroOrMore(inner) => Path::ZeroOrMore(Box::new(normalised(inner))),
        Path::OneOrMore(inner) => Path::OneOrMore(Box::new(normalised(inner))),
        Path::ZeroOrOne(inner) => Path::ZeroOrOne(Box::new(normalised(inner))),
    }
}

/// Every non-empty prefix of a (normalised) path: the paths along which a node can reach
/// a statement the path reads.
fn prefixes(path: &Path) -> Vec<Path> {
    match path {
        Path::Predicate(_) | Path::Inverse(_) => vec![path.clone()],
        Path::Sequence(parts) => {
            let mut out = Vec::new();
            for (k, part) in parts.iter().enumerate() {
                for tail in prefixes(part) {
                    let mut steps = parts[..k].to_vec();
                    steps.push(tail);
                    out.push(if steps.len() == 1 {
                        steps.pop().expect("one step")
                    } else {
                        Path::Sequence(steps)
                    });
                }
            }
            out
        }
        Path::Alternative(parts) => parts.iter().flat_map(prefixes).collect(),
        // Any number of whole repetitions, then a prefix of one more.
        Path::ZeroOrMore(inner) | Path::OneOrMore(inner) => prefixes(inner)
            .into_iter()
            .map(|tail| Path::Sequence(vec![Path::ZeroOrMore(inner.clone()), tail]))
            .collect(),
        Path::ZeroOrOne(inner) => prefixes(inner),
    }
}
