//! Depth-first validation of nested shapes, with a continuation for each active caller.

use nrese_engine::TermId;
use nrese_exec::{Budget, BudgetExceeded, Grant};
use nrese_sparql::{QueryEvaluationError, ReadView};

use super::{TaskResults, Validator};
use crate::model::{Component, Constraint, Logical, NestedConstraint, Nesting, ShapeRef};
use crate::nested_walk::Suspended;
use crate::path;

type Check = (ShapeRef, TermId);

struct Frame {
    check: Check,
    path_values: Option<Vec<TermId>>,
    retained_path: usize,
    constraint: usize,
    nested: NestedCheck,
    /// A conformance probe has its own results. Save the caller's probe results, if any,
    /// while it runs; a property check instead uses the caller's results directly.
    saved_results: Option<TaskResults>,
    probe: bool,
}

/// The frames of the active branch stay where they are, root first, and a finished frame's
/// slot is used again: a frame is never moved whole, which at every node cost more than the
/// recursion it replaced.
pub(super) struct Walk<'a> {
    frames: Vec<Frame>,
    depth: usize,
    /// The callers' checks, for the test of a pair repeated on the active branch.
    callers: Suspended<'a, Check, ()>,
    /// The frames' slots and the parked callers' path values: one grant, one spare. A
    /// stopped walk drops its frames before returning their charges.
    held: Grant<&'a Budget>,
}

impl<'a> Walk<'a> {
    pub(super) fn new(budget: &'a Budget) -> Self {
        Self {
            frames: Vec::new(),
            depth: 0,
            callers: Suspended::new(budget),
            held: Grant::new(budget),
        }
    }

    /// Starts `check`'s frame on top of the active branch, its slot charged when it is new.
    fn enter(
        &mut self,
        check: Check,
        path_values: Option<Vec<TermId>>,
        probe: bool,
    ) -> Result<(), BudgetExceeded> {
        if self.depth == self.frames.len() {
            if self.frames.len() == self.frames.capacity() {
                let more = self.frames.capacity().max(4);
                self.held.take(more * std::mem::size_of::<Frame>())?;
                self.frames.reserve_exact(more);
            }
            self.frames.push(Frame {
                check,
                path_values,
                retained_path: 0,
                constraint: 0,
                nested: NestedCheck::default(),
                saved_results: None,
                probe,
            });
        } else {
            let frame = &mut self.frames[self.depth];
            (frame.check, frame.path_values, frame.probe) = (check, path_values, probe);
            (frame.constraint, frame.nested) = (0, NestedCheck::default());
        }
        self.depth += 1;
        Ok(())
    }

    /// Parks the top frame while a child runs, its path values charged until it finishes.
    fn park(&mut self) -> Result<(), BudgetExceeded> {
        let frame = &mut self.frames[self.depth - 1];
        if frame.retained_path == 0
            && let Some(values) = &frame.path_values
            && values.capacity() > 0
        {
            let bytes = values.capacity() * std::mem::size_of::<TermId>();
            self.held.take(bytes)?;
            frame.retained_path = bytes;
        }
        self.callers.park(frame.check, ())
    }

    /// Ends the top frame and resumes its caller's, if there is one.
    fn finish(&mut self) -> Option<&mut Frame> {
        self.depth -= 1;
        let frame = &mut self.frames[self.depth];
        frame.path_values = None;
        let bytes = std::mem::take(&mut frame.retained_path);
        if bytes > 0 {
            self.held.give_back(bytes);
        }
        let caller = self.frames[..self.depth].last_mut()?;
        self.callers.resume(&caller.check);
        Some(caller)
    }
}

impl<V: ReadView> Validator<'_, V> {
    pub(super) fn validate_node(
        &self,
        shape: ShapeRef,
        focus: TermId,
        results: &mut TaskResults,
        walk: &mut Walk<'_>,
    ) {
        if self.stopped() || self.shapes.shapes[shape].deactivated {
            return;
        }

        debug_assert_eq!(walk.depth, 0, "a walk ends where it began unless stopped");
        if let Err(refused) = walk.enter((shape, focus), self.path_values((shape, focus)), false) {
            let _ = self.stop.set(QueryEvaluationError::MemoryLimit(refused));
            return;
        }
        let mut temporary: Option<TaskResults> = None;
        let mut conformed = None;
        loop {
            let frame = &mut walk.frames[walk.depth - 1];
            let check = frame.check;
            let (shape, focus) = check;
            let compiled = &self.shapes.shapes[shape];
            let Some(constraint) = compiled.constraints.get(frame.constraint) else {
                let probe = frame.probe;
                let Some(caller) = walk.finish() else {
                    return;
                };
                if probe {
                    let finished = temporary.take().expect("the probe's results");
                    conformed = Some(finished.list.is_empty());
                    temporary = caller.saved_results.take();
                }
                continue;
            };
            let values = frame
                .path_values
                .as_deref()
                .unwrap_or_else(|| std::slice::from_ref(&focus));
            let output = temporary.as_mut().unwrap_or(&mut *results);
            if let Constraint::Nested(nested) = constraint {
                let visit =
                    frame
                        .nested
                        .visit(nested, values, conformed.take(), |component, value| {
                            self.keep(output, self.core_result(shape, focus, component, value));
                        });
                if let Some((child, probe)) = visit {
                    // Poll at every nested call. Only a repeat of the same pair on the
                    // active branch conforms by recursion, even if other branches visited it.
                    if self.stopped() {
                        return;
                    }
                    if self.shapes.shapes[child.0].deactivated
                        || child == check
                        || walk.callers.contains(&child)
                    {
                        conformed = probe.then_some(true);
                        continue;
                    }
                    // A property shape that nests none reports its results in place, as its
                    // frame would have: the usual node shape's sh:property needs no frame. A
                    // caller with path values parks, so the walk charges them while they wait.
                    if !probe && self.leaves[child.0] && frame.path_values.is_none() {
                        let values = self.path_values(child);
                        let values = values.as_deref().unwrap_or(std::slice::from_ref(&child.1));
                        for constraint in &self.shapes.shapes[child.0].constraints {
                            self.check_local(child.0, child.1, values, constraint, output);
                        }
                        continue;
                    }
                    if probe {
                        frame.saved_results =
                            temporary.replace(TaskResults::new(&self.results_budget));
                    }
                    let entered = walk
                        .park()
                        .and_then(|()| walk.enter(child, self.path_values(child), probe));
                    if let Err(refused) = entered {
                        let _ = self.stop.set(QueryEvaluationError::MemoryLimit(refused));
                        return;
                    }
                    continue;
                }
                frame.nested = NestedCheck::default();
            } else {
                self.check_local(shape, focus, values, constraint, output);
            }
            frame.constraint += 1;
        }
    }

    fn path_values(&self, (shape, focus): Check) -> Option<Vec<TermId>> {
        self.shapes.shapes[shape]
            .path
            .as_ref()
            .map(|path| path::values(&self.graph, path, focus))
    }
}

/// Where a constraint paused to check a value against a nested shape.
#[derive(Default)]
struct NestedCheck {
    value: usize,
    member: usize,
    matches: usize,
    qualified: u64,
}

impl NestedCheck {
    /// Advances until the next child to check or the constraint is complete. The boolean
    /// says whether the child tests conformance or reports its own results (sh:property).
    fn visit(
        &mut self,
        nested: &NestedConstraint,
        values: &[TermId],
        mut conformed: Option<bool>,
        mut emit: impl FnMut(Component, Option<TermId>),
    ) -> Option<(Check, bool)> {
        if matches!(nested.kind, Nesting::Property) {
            let value = *values.get(self.value)?;
            self.value += 1;
            let shape = nested.reference(0).expect("a property shape");
            return Some(((shape, value), false));
        }

        while let Some(&value) = values.get(self.value) {
            let decided = conformed
                .take()
                .and_then(|ok| self.member_answer(nested.kind, ok));
            let ok = if let Some(ok) = decided {
                ok
            } else if let Some(shape) = nested.reference(self.member) {
                self.member += 1;
                return Some(((shape, value), true));
            } else {
                match nested.kind {
                    Nesting::Logical(Logical::And) | Nesting::Qualified { .. } => true,
                    Nesting::Logical(Logical::Or) => false,
                    Nesting::Logical(Logical::Xone) => self.matches == 1,
                    Nesting::Not | Nesting::Node => {
                        unreachable!("a single member decides the constraint")
                    }
                    Nesting::Property => unreachable!("property checks report their own results"),
                }
            };

            let component = match nested.kind {
                Nesting::Qualified { .. } => {
                    self.qualified += u64::from(ok);
                    None
                }
                Nesting::Not => Some(Component::Not),
                Nesting::Node => Some(Component::Node),
                Nesting::Logical(Logical::And) => Some(Component::And),
                Nesting::Logical(Logical::Or) => Some(Component::Or),
                Nesting::Logical(Logical::Xone) => Some(Component::Xone),
                Nesting::Property => unreachable!("property checks report their own results"),
            };
            if !ok && let Some(component) = component {
                emit(component, Some(value));
            }
            self.value += 1;
            self.member = 0;
            self.matches = 0;
        }
        if let Nesting::Qualified { min, max } = nested.kind {
            if min.is_some_and(|min| self.qualified < min) {
                emit(Component::QualifiedMinCount, None);
            }
            if max.is_some_and(|max| self.qualified > max) {
                emit(Component::QualifiedMaxCount, None);
            }
        }
        None
    }

    fn member_answer(&mut self, kind: Nesting, conforms: bool) -> Option<bool> {
        match kind {
            Nesting::Not => Some(!conforms),
            Nesting::Node => Some(conforms),
            Nesting::Logical(Logical::And) => (!conforms).then_some(false),
            Nesting::Logical(Logical::Or) => conforms.then_some(true),
            Nesting::Logical(Logical::Xone) => {
                self.matches += usize::from(conforms);
                None
            }
            // The primary shape must conform, and the siblings must not.
            Nesting::Qualified { .. } => (conforms != (self.member == 1)).then_some(false),
            Nesting::Property => unreachable!("property checks do not probe conformance"),
        }
    }
}
