//! What a shape reads, with the shapes its active references reach.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use nrese_engine::TermId;
use nrese_exec::{Budget, ChargedMap, ChargedVec};
use nrese_sparql::{QueryEvaluationError, Resources};

use crate::model::{Constraint, Path, Shape, ShapeRef, Shapes, Target};

/// Adds the predicates `shape` reads (paths, property pairs, targets) to `read`, through
/// nested shapes; `false` if it can read any predicate (closed, SPARQL).
pub(super) fn predicates(
    shapes: &Shapes,
    root: ShapeRef,
    read: &mut BTreeSet<TermId>,
    resources: &Resources,
    budget: &Budget,
) -> Result<bool, QueryEvaluationError> {
    each_reached(shapes, root, resources, budget, |shape| {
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
                Constraint::Closed(_) | Constraint::Sparql(_) => return ControlFlow::Break(()),
                Constraint::Equals(p)
                | Constraint::Disjoint(p)
                | Constraint::LessThan(p)
                | Constraint::LessThanOrEquals(p) => {
                    read.insert(*p);
                }
                _ => {}
            }
        }
        ControlFlow::Continue(())
    })
}

/// Whether `root` or a shape its active references reach has a SPARQL check.
pub(super) fn reaches_sparql(
    shapes: &Shapes,
    root: ShapeRef,
    resources: &Resources,
    budget: &Budget,
) -> Result<bool, QueryEvaluationError> {
    let sparql = |constraint: &Constraint| matches!(constraint, Constraint::Sparql(_));
    let none = each_reached(shapes, root, resources, budget, |shape| {
        match shape.constraints.iter().any(sparql) {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        }
    })?;
    Ok(!none)
}

/// Gives `visit` the shape `root` and those its active references reach, each once, until it
/// breaks: whether it saw them all.
fn each_reached(
    shapes: &Shapes,
    root: ShapeRef,
    resources: &Resources,
    budget: &Budget,
    mut visit: impl FnMut(&Shape) -> ControlFlow<()>,
) -> Result<bool, QueryEvaluationError> {
    let mut seen = ChargedMap::new(budget);
    let mut pending = ChargedVec::new(budget);
    let mut current = root;
    loop {
        resources.check()?;
        let shape = &shapes.shapes[current];
        if visit(shape).is_break() {
            return Ok(false);
        }
        for constraint in &shape.constraints {
            let Constraint::Nested(nested) = constraint else {
                continue;
            };
            for child in nested.references() {
                if child != root
                    && !shapes.shapes[child].deactivated
                    && seen.get_or_insert_with(child, || ())?.1
                {
                    pending.push(child)?;
                }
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
