//! Reads a shapes graph into [`Shapes`] (design §4).
//!
//! Shapes are found from their targets and their `sh:NodeShape` / `sh:PropertyShape`
//! types, and from there through every shape-valued parameter. An ill-formed shape is an
//! error naming the shape and the parameter: nothing is validated with half a shape.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::str::FromStr;
use std::sync::Arc;

use nrese_engine::{GraphSelector, TermId, TermKind};
use nrese_rdf::{Term, Variable};
use nrese_sparql::value::{PatternError, Patterns, Value};
use nrese_sparql::{CancellationToken, QueryEvaluationError, ReadView, Resources};
use nrese_sparql_syntax::algebra::Expression;
use nrese_sparql_syntax::visit::Node;
use nrese_sparql_syntax::{Query, SparqlParser};

use crate::graph::{GraphView, Selection};
use crate::model::{
    Bound, Component, Constraint, Logical, Message, NestedConstraint, Nesting, NodeKind, Path, SH,
    Severity, Shape, ShapeRef, Shapes, SparqlCheck, Target,
};
use crate::sparql;

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS_CLASS: &str = "http://www.w3.org/2000/01/rdf-schema#Class";
const OWL_CLASS: &str = "http://www.w3.org/2002/07/owl#Class";
const OWL_IMPORTS: &str = "http://www.w3.org/2002/07/owl#imports";

/// The deepest path nesting accepted; a deeper (or cyclic) path is ill-formed.
const MAX_PATH_DEPTH: usize = 64;

/// The longest name of a property or a shape that [`ShapeError::place`] gives.
const MAX_PLACE_NAME: usize = 200;

/// Builds a path from its one inner path (`sh:inversePath` and the like).
type UnaryPath = fn(Box<Path>) -> Path;
/// Builds a property pair constraint from the other property.
type PropertyPair = fn(TermId) -> Constraint;

#[derive(Clone, Copy)]
enum ShapeParameter {
    Single(Nesting),
    List(Logical),
    Qualified { disjoint: &'static str },
}

const PROPERTY: &str = "property";
// Every shape-valued parameter must go through this table so the deep-chain fixture
// coverage test sees it. Keep entries in constraint evaluation and compilation order.
const NESTING_PARAMETERS: &[(&str, ShapeParameter)] = &[
    ("not", ShapeParameter::Single(Nesting::Not)),
    ("and", ShapeParameter::List(Logical::And)),
    ("or", ShapeParameter::List(Logical::Or)),
    ("xone", ShapeParameter::List(Logical::Xone)),
    ("node", ShapeParameter::Single(Nesting::Node)),
    (PROPERTY, ShapeParameter::Single(Nesting::Property)),
    (
        "qualifiedValueShape",
        ShapeParameter::Qualified {
            disjoint: "qualifiedValueShapesDisjoint",
        },
    ),
];

/// Shape nesting parameters, including the option that adds qualified sibling references.
#[doc(hidden)]
pub fn nesting_parameters() -> impl Iterator<Item = &'static str> {
    NESTING_PARAMETERS.iter().flat_map(|(local, parameter)| {
        std::iter::once(*local).chain(match parameter {
            ShapeParameter::Qualified { disjoint } => Some(*disjoint),
            _ => None,
        })
    })
}

/// Why a shapes graph can't be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeError {
    /// The shape, as it is written in the shapes graph.
    pub shape: String,
    pub message: String,
    /// Where a shape without an IRI stands: its `sh:path` and the nearest shape above it that has
    /// an IRI, as far as there are any of ordinary length.
    pub place: Option<String>,
}

impl std::fmt::Display for ShapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "shape {}: {}", self.shape, self.message)?;
        // Last, so that a text cut short keeps the message.
        match &self.place {
            Some(place) => write!(f, " ({place})"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for ShapeError {}

/// Compiles the shapes in `shapes_graph`. A view whose reads end early is an error.
pub fn compile<V: ReadView>(view: &V, shapes_graph: Selection) -> Result<Shapes, Vec<ShapeError>> {
    compile_within(view, shapes_graph, &Resources::default()).unwrap_or_else(|stop| {
        Err(vec![ShapeError {
            shape: "unknown".to_owned(),
            message: format!("the shapes graph couldn't be read to its end: {stop}"),
            place: None,
        }])
    })
}

/// Compiles the shapes on `resources`: their patterns are charged there while the shapes live. A
/// stop is the error; incomplete shapes are discarded.
pub fn compile_within<V: ReadView>(
    view: &V,
    shapes_graph: Selection,
    resources: &Resources,
) -> Result<Result<Shapes, Vec<ShapeError>>, QueryEvaluationError> {
    compile_with(view, shapes_graph, Arc::new(Patterns::of(resources)))
}

/// [`compile_within`], on the resources of `patterns`.
pub(crate) fn compile_with<V: ReadView>(
    view: &V,
    shapes_graph: Selection,
    patterns: Arc<Patterns>,
) -> Result<Result<Shapes, Vec<ShapeError>>, QueryEvaluationError> {
    let cancellation = patterns.cancellation().cloned();
    let cancellation = cancellation.as_ref();
    let graph = GraphView::new(view, shapes_graph).with_cancellation(cancellation);
    let mut compiler = Compiler {
        rdf_type: graph.iri(&format!("{RDF}type")),
        rdf_first: graph.iri(&format!("{RDF}first")),
        rdf_rest: graph.iri(&format!("{RDF}rest")),
        rdf_nil: graph.iri(&format!("{RDF}nil")),
        graph,
        shapes: Vec::new(),
        index: HashMap::new(),
        numbering: Vec::new(),
        may_have_cycles: false,
        any_targeted: false,
        errors: Vec::new(),
        components: Vec::new(),
        patterns,
        refused: None,
    };
    compiler.components = compiler.discover_components();
    let mut roots: BTreeSet<TermId> = BTreeSet::new();
    for target in [
        "targetNode",
        "targetClass",
        "targetSubjectsOf",
        "targetObjectsOf",
    ] {
        if let Some(predicate) = compiler.sh(target) {
            roots.extend(compiler.graph.subjects_of(predicate));
        }
    }
    for class in ["NodeShape", "PropertyShape"] {
        roots.extend(compiler.instances(&format!("{SH}{class}")));
    }
    let compiled = compiler.compile_shapes(roots);
    if let Some(refused) = compiler.refused {
        return Err(QueryEvaluationError::MemoryLimit(refused));
    }
    compiled.ok_or(QueryEvaluationError::Cancelled)?;
    // Any triple with `sh:entailment` in the shapes graph, whatever its subject (SHACL §1.5).
    let entailments = compiler
        .sh("entailment")
        .map(|predicate| compiler.graph.objects_of(predicate))
        .unwrap_or_default();
    if let Some(cut) = view.cut_short() {
        return Err(cut);
    }
    if compiler.graph.cancelled() {
        Err(QueryEvaluationError::Cancelled)
    } else if compiler.errors.is_empty() {
        let mut shapes = Shapes {
            shapes: compiler.shapes,
            index: compiler.index,
            graph: match shapes_graph.graphs {
                GraphSelector::Exact(graph) if !graph.is_default_graph() => Some(graph),
                _ => None,
            },
            active_obligations: compiler.any_targeted || !entailments.is_empty(),
            entailments,
            has_cycles: false,
            varies: false,
            patterns: compiler.patterns,
        };
        if compiler.may_have_cycles {
            shapes.has_cycles =
                active_cycles(&shapes, cancellation).ok_or(QueryEvaluationError::Cancelled)?;
        }
        if shapes.uses_sparql() {
            shapes.varies =
                a_query_varies(&shapes, cancellation).ok_or(QueryEvaluationError::Cancelled)?;
        }
        Ok(Ok(shapes))
    } else {
        let errors = compiler.placed_errors();
        errors.map(Err).ok_or(QueryEvaluationError::Cancelled)
    }
}

/// Whether the shapes aren't [`Shapes::repeatable`], by a walk from the targets; `None` once
/// cancelled.
fn a_query_varies(shapes: &Shapes, cancellation: Option<&CancellationToken>) -> Option<bool> {
    let mut varies = |node: Node<'_>| match node {
        Node::Expression(Expression::FunctionCall(function, _)) => function.varies(),
        _ => false,
    };
    let mut seen: Vec<bool> = shapes.shapes.iter().map(Shape::is_targeted).collect();
    let mut pending: Vec<ShapeRef> = shapes.targeted().collect();
    while let Some(shape) = pending.pop() {
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        for constraint in &shapes.shapes[shape].constraints {
            match constraint {
                Constraint::Sparql(check) if check.query.pattern().find(&mut varies) => {
                    return Some(true);
                }
                Constraint::Nested(nested) => {
                    pending.extend(nested.references().filter(|&child| {
                        !shapes.shapes[child].deactivated
                            && !std::mem::replace(&mut seen[child], true)
                    }))
                }
                _ => {}
            }
        }
    }
    Some(false)
}

/// Compilation visits all references for diagnostics and numbering. A data change needs
/// full validation only when a cycle can be followed from an active target.
fn active_cycles(shapes: &Shapes, cancellation: Option<&CancellationToken>) -> Option<bool> {
    fn children(shape: &Shape) -> impl Iterator<Item = ShapeRef> + '_ {
        shape
            .constraints
            .iter()
            .filter_map(|constraint| match constraint {
                Constraint::Nested(nested) => Some(nested),
                _ => None,
            })
            .flat_map(NestedConstraint::references)
    }

    let mut visiting = vec![None; shapes.len()];
    let mut stack = Vec::new();
    for root in shapes.targeted() {
        if visiting[root].is_some() {
            continue;
        }
        visiting[root] = Some(true);
        stack.push((root, children(&shapes.shapes[root])));
        while let Some((shape, references)) = stack.last_mut() {
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                return None;
            }
            let Some(child) = references.next() else {
                visiting[*shape] = Some(false);
                stack.pop();
                continue;
            };
            if shapes.shapes[child].deactivated {
                continue;
            }
            match visiting[child] {
                Some(true) => return Some(true),
                Some(false) => {}
                None => {
                    visiting[child] = Some(true);
                    stack.push((child, children(&shapes.shapes[child])));
                }
            }
        }
    }
    (!cancellation.is_some_and(CancellationToken::is_cancelled)).then_some(false)
}

struct Compiler<'a, V: ReadView> {
    graph: GraphView<'a, V>,
    rdf_type: Option<TermId>,
    rdf_first: Option<TermId>,
    rdf_rest: Option<TermId>,
    rdf_nil: Option<TermId>,
    shapes: Vec<Shape>,
    index: HashMap<TermId, ShapeRef>,
    // The depth-first number of each interned slot, or None while it is pending.
    numbering: Vec<Option<NumberedShape>>,
    may_have_cycles: bool,
    /// Whether a shape filled so far is one validation starts from.
    any_targeted: bool,
    /// Each problem with its shape.
    errors: Vec<(TermId, String)>,
    /// The shapes graph's SPARQL-based constraint components.
    components: Vec<ComponentDef>,
    patterns: Arc<Patterns>,
    /// The memory a pattern didn't get: nothing more is compiled.
    refused: Option<nrese_exec::BudgetExceeded>,
}

#[derive(Clone, Copy)]
struct NumberedShape {
    position: ShapeRef,
    visiting: bool,
}

/// Where the depth-first walk stopped in a compiled shape's constraints.
struct ShapeFrame {
    shape: ShapeRef,
    constraint: usize,
    member: usize,
}

impl ShapeFrame {
    fn next_reference<'a>(&mut self, shape: &'a mut Shape) -> Option<&'a mut ShapeRef> {
        for constraint in &mut shape.constraints[self.constraint..] {
            let reference = match constraint {
                Constraint::Nested(nested) => nested.creation_reference(self.member),
                _ => None,
            };
            if let Some(reference) = reference {
                self.member += 1;
                return Some(reference);
            }
            self.constraint += 1;
            self.member = 0;
        }
        None
    }
}

impl<V: ReadView> Compiler<'_, V> {
    fn sh(&self, local: &str) -> Option<TermId> {
        self.graph.iri(&format!("{SH}{local}"))
    }

    /// The values of the SHACL parameter `local` at `node`.
    fn values(&self, node: TermId, local: &str) -> Vec<TermId> {
        self.sh(local)
            .map(|predicate| self.graph.objects(node, predicate))
            .unwrap_or_default()
    }

    /// The nodes typed `class` in the shapes graph.
    fn instances(&self, class: &str) -> Vec<TermId> {
        match (self.rdf_type, self.graph.iri(class)) {
            (Some(rdf_type), Some(class)) => self.graph.subjects(rdf_type, class),
            _ => Vec::new(),
        }
    }

    fn is_a(&self, node: TermId, class: &str) -> bool {
        match (self.rdf_type, self.graph.iri(class)) {
            (Some(rdf_type), Some(class)) => self.graph.contains(node, rdf_type, class),
            _ => false,
        }
    }

    fn text(&self, id: TermId) -> String {
        self.graph
            .decode(id)
            .map_or_else(|| format!("#{}", id.raw()), |term| term.to_string())
    }

    fn error(&mut self, shape: TermId, message: impl Into<String>) {
        self.errors.push((shape, message.into()));
    }

    /// The problems, once every shape is visited; `None` if cancelled.
    fn placed_errors(&self) -> Option<Vec<ShapeError>> {
        let named = self.nearest_named()?;
        let place = |node: TermId| {
            let &shape = self.index.get(&node)?;
            if node.kind() == TermKind::Iri {
                return None;
            }
            let name = |id| Some(self.text(id)).filter(|name| name.len() <= MAX_PLACE_NAME);
            let path = match self.shapes[shape].path {
                Some(Path::Predicate(path)) => name(path).map(|path| format!("sh:path {path}")),
                _ => None,
            };
            let above = named[shape].and_then(|above| name(self.shapes[above].node));
            let above = above.map(|above| format!("in shape {above}"));
            let place: Vec<String> = path.into_iter().chain(above).collect();
            (!place.is_empty()).then(|| place.join(", "))
        };
        // Each may copy a long name.
        let errors = self.errors.iter().map(|(node, message)| {
            (!self.graph.cancelled()).then(|| ShapeError {
                shape: self.text(*node),
                message: message.clone(),
                place: place(*node),
            })
        });
        errors.collect()
    }

    /// For each interned shape the nearest one with an IRI, from itself upwards: of several as near, the one
    /// visited first. `None` if cancelled.
    fn nearest_named(&self) -> Option<Vec<Option<ShapeRef>>> {
        // A visited reference is a number, not a slot.
        let mut slots = vec![0; self.shapes.len()];
        for (slot, number) in self.numbering.iter().enumerate() {
            if let Some(number) = number {
                slots[number.position] = slot;
            }
        }
        let mut next: VecDeque<ShapeRef> = (slots.iter().copied())
            .filter(|&slot| self.shapes[slot].node.kind() == TermKind::Iri)
            .collect();
        let mut named = vec![None; self.shapes.len()];
        next.iter().for_each(|&slot| named[slot] = Some(slot));
        while let Some(shape) = next.pop_front() {
            if self.graph.cancelled() {
                return None;
            }
            for constraint in &self.shapes[shape].constraints {
                let Constraint::Nested(nested) = constraint else {
                    continue;
                };
                for &number in nested.below() {
                    let below = slots[number];
                    if named[below].is_none() {
                        named[below] = named[shape];
                        next.push_back(below);
                    }
                }
            }
        }
        Some(named)
    }

    /// The single value of `local`, if any; more than one is an error.
    fn one(&mut self, node: TermId, local: &str) -> Option<TermId> {
        let values = self.values(node, local);
        if values.len() > 1 {
            self.error(node, format!("more than one sh:{local}"));
        }
        values.first().copied()
    }

    fn literal(&self, id: TermId) -> Option<nrese_rdf::Literal> {
        match self.graph.decode(id)? {
            Term::Literal(literal) => Some(literal),
            _ => None,
        }
    }

    /// A parameter whose values are literals of the datatype `xsd:string`: one with a language tag
    /// or of another type is none.
    fn xsd_string(&mut self, node: TermId, id: TermId, local: &str) -> Option<nrese_rdf::Literal> {
        let string = self
            .literal(id)
            .filter(|literal| literal.datatype() == nrese_rdf::vocab::xsd::STRING);
        if string.is_none() {
            self.error(node, format!("sh:{local} isn't an xsd:string literal"));
        }
        string
    }

    /// A non-negative integer parameter.
    fn count(&mut self, node: TermId, id: TermId, local: &str) -> Option<u64> {
        let count = self
            .literal(id)
            .and_then(|literal| u64::from_str(literal.value()).ok());
        if count.is_none() {
            self.error(node, format!("sh:{local} isn't a non-negative integer"));
        }
        count
    }

    /// Whether a boolean parameter is switched on. Only the literal `true` does it: the
    /// specification names that value, and `"1"^^xsd:boolean` is a different term.
    fn is_true(&self, id: TermId) -> bool {
        self.literal(id).is_some_and(|literal| {
            literal.value() == "true" && literal.datatype() == nrese_rdf::vocab::xsd::BOOLEAN
        })
    }

    /// The members of the RDF list at `head`.
    fn list(&self, head: TermId) -> Result<Vec<TermId>, String> {
        let (Some(first), Some(rest)) = (self.rdf_first, self.rdf_rest) else {
            return if Some(head) == self.rdf_nil {
                Ok(Vec::new())
            } else {
                Err("isn't a list".to_owned())
            };
        };
        let mut members = Vec::new();
        let mut seen = BTreeSet::new();
        let mut node = head;
        while Some(node) != self.rdf_nil {
            if self.graph.cancelled() {
                return Err("compilation cancelled".to_owned());
            }
            if !seen.insert(node) {
                return Err("is a cyclic list".to_owned());
            }
            let (firsts, rests) = (
                self.graph.objects(node, first),
                self.graph.objects(node, rest),
            );
            let (&[member], &[next]) = (firsts.as_slice(), rests.as_slice()) else {
                return Err("isn't a well-formed list".to_owned());
            };
            members.push(member);
            node = next;
        }
        Ok(members)
    }

    fn path(&self, node: TermId, depth: usize) -> Result<Path, String> {
        if depth > MAX_PATH_DEPTH {
            return Err("sh:path is nested too deeply or cyclic".to_owned());
        }
        match node.kind() {
            TermKind::Iri => return Ok(Path::Predicate(node)),
            TermKind::BlankNode => {}
            _ => return Err("sh:path isn't an IRI or a path".to_owned()),
        }
        let members = |head: TermId| -> Result<Vec<Path>, String> {
            let members = self
                .list(head)
                .map_err(|problem| format!("sh:path {problem}"))?;
            if members.len() < 2 {
                return Err("a sequence or alternative path needs two members".to_owned());
            }
            members
                .into_iter()
                .map(|member| self.path(member, depth + 1))
                .collect()
        };
        // A node that is a list is a sequence path, whatever else it also says (the W3C
        // suite's `path-strange` tests pin this reading).
        if self
            .rdf_first
            .is_some_and(|first| !self.graph.objects(node, first).is_empty())
        {
            return Ok(Path::Sequence(members(node)?));
        }
        let unary: [(&str, UnaryPath); 4] = [
            ("inversePath", Path::Inverse),
            ("zeroOrMorePath", Path::ZeroOrMore),
            ("oneOrMorePath", Path::OneOrMore),
            ("zeroOrOnePath", Path::ZeroOrOne),
        ];
        for (local, make) in unary {
            if let [inner] = self.values(node, local).as_slice() {
                return Ok(make(Box::new(self.path(*inner, depth + 1)?)));
            }
        }
        if let [alternatives] = self.values(node, "alternativePath").as_slice() {
            return Ok(Path::Alternative(members(*alternatives)?));
        }
        Err("sh:path isn't an IRI or a path".to_owned())
    }

    /// The shapes in the list that is the value of a logical parameter.
    fn shape_list(&mut self, node: TermId, head: TermId, local: &str) -> Vec<ShapeRef> {
        match self.list(head) {
            Ok(members) => members
                .into_iter()
                .map(|member| self.shape(member))
                .collect(),
            Err(problem) => {
                self.error(node, format!("sh:{local} {problem}"));
                Vec::new()
            }
        }
    }

    /// Interns `node` and leaves its new slot pending for the walk.
    fn shape(&mut self, node: TermId) -> ShapeRef {
        if let Some(&shape) = self.index.get(&node) {
            return shape;
        }
        let shape = self.shapes.len();
        self.index.insert(node, shape);
        self.numbering.push(None);
        // The slot exists before the shape's references are followed: shapes may refer
        // to each other, and to themselves.
        self.shapes.push(Shape {
            node,
            path: None,
            targets: Vec::new(),
            constraints: Vec::new(),
            severity: Severity::Violation,
            messages: Vec::new(),
            deactivated: false,
        });
        shape
    }

    /// Fills every shape reachable from `roots`, or `None` if cancelled or refused memory.
    /// Errors come in the order the shapes are first visited.
    fn compile_shapes(&mut self, roots: BTreeSet<TermId>) -> Option<()> {
        // References start as interned slots. Visit them one at a time so a child can
        // reach a pending sibling before the parent does, then replace each with its number.
        let mut stack = Vec::new();
        let mut next = 0;
        for root in roots {
            let root = self.shape(root);
            if self.numbering[root].is_some() {
                continue;
            }
            if self.stopped() {
                return None;
            }
            stack.push(self.fill_shape(root, &mut next));
            while let Some(frame) = stack.last_mut() {
                let shape = &mut self.shapes[frame.shape];
                let Some(reference) = frame.next_reference(shape) else {
                    self.numbering[frame.shape]
                        .as_mut()
                        .expect("the frame's shape is numbered")
                        .visiting = false;
                    stack.pop();
                    continue;
                };
                let child = *reference;
                if let Some(number) = self.numbering[child] {
                    // Only a reference into the active branch closes a cycle.
                    self.may_have_cycles |= number.visiting;
                    *reference = number.position;
                } else {
                    *reference = next;
                    // A walk cut short leaves slots unvisited: nothing of it is kept.
                    if self.stopped() {
                        return None;
                    }
                    stack.push(self.fill_shape(child, &mut next));
                }
            }
        }
        if self.errors.is_empty() {
            self.reorder_shapes();
        }
        Some(())
    }

    fn stopped(&self) -> bool {
        self.refused.is_some() || self.graph.cancelled()
    }

    /// Puts the interned slots into the depth-first order used by their references.
    fn reorder_shapes(&mut self) {
        for shape in self.index.values_mut() {
            *shape = self.numbering[*shape]
                .expect("every interned shape was visited")
                .position;
        }
        for shape in 0..self.shapes.len() {
            while let Some(NumberedShape { position, .. }) =
                self.numbering[shape].filter(|number| number.position != shape)
            {
                self.shapes.swap(shape, position);
                self.numbering.swap(shape, position);
            }
        }
    }

    fn fill_shape(&mut self, shape: ShapeRef, next: &mut ShapeRef) -> ShapeFrame {
        // Number the shape before its descendants, including when an edge closes a cycle.
        self.numbering[shape] = Some(NumberedShape {
            position: *next,
            visiting: true,
        });
        *next += 1;
        let node = self.shapes[shape].node;

        let path = self.one(node, "path").and_then(|path| {
            self.path(path, 0)
                .map_err(|problem| self.error(node, problem))
                .ok()
        });
        let targets = self.targets(node);
        let severity = match self.one(node, "severity") {
            None => Severity::Violation,
            Some(severity) if Some(severity) == self.sh("Violation") => Severity::Violation,
            Some(severity) if Some(severity) == self.sh("Warning") => Severity::Warning,
            Some(severity) if Some(severity) == self.sh("Info") => Severity::Info,
            Some(severity) => Severity::Other(severity),
        };
        let deactivated = self
            .one(node, "deactivated")
            .is_some_and(|value| self.is_true(value));
        let messages = self.values(node, "message");
        let constraints = self.constraints(node, path.as_ref());
        self.shapes[shape] = Shape {
            node,
            path,
            targets,
            constraints,
            severity,
            messages,
            deactivated,
        };
        self.any_targeted |= self.shapes[shape].is_targeted();
        ShapeFrame {
            shape,
            constraint: 0,
            member: 0,
        }
    }

    fn targets(&mut self, node: TermId) -> Vec<Target> {
        let mut targets = Vec::new();
        targets.extend(
            self.values(node, "targetNode")
                .into_iter()
                .map(Target::Node),
        );
        for class in self.values(node, "targetClass") {
            if class.kind() == TermKind::Iri {
                targets.push(Target::Class(class));
            } else {
                self.error(node, "sh:targetClass isn't an IRI");
            }
        }
        targets.extend(
            self.values(node, "targetSubjectsOf")
                .into_iter()
                .map(Target::SubjectsOf),
        );
        targets.extend(
            self.values(node, "targetObjectsOf")
                .into_iter()
                .map(Target::ObjectsOf),
        );
        // Implicit class target: a shape that is also a class targets its instances.
        let is_shape = self.is_a(node, &format!("{SH}NodeShape"))
            || self.is_a(node, &format!("{SH}PropertyShape"));
        if is_shape && (self.is_a(node, RDFS_CLASS) || self.is_a(node, OWL_CLASS)) {
            targets.push(Target::Class(node));
        }
        targets
    }

    fn constraints(&mut self, node: TermId, path: Option<&Path>) -> Vec<Constraint> {
        let mut out = Vec::new();

        // Value type.
        for class in self.values(node, "class") {
            if class.kind() == TermKind::Iri {
                out.push(Constraint::Class(class));
            } else {
                self.error(node, "sh:class isn't an IRI");
            }
        }
        for datatype in self.values(node, "datatype") {
            match self.graph.decode(datatype) {
                Some(Term::NamedNode(datatype)) => {
                    let of_the_map = nrese_xsd::owl::Datatype::from_iri(datatype.as_str());
                    out.push(Constraint::Datatype(datatype.into_string(), of_the_map));
                }
                _ => self.error(node, "sh:datatype isn't an IRI"),
            }
        }
        for kind in self.values(node, "nodeKind") {
            let kinds = [
                ("IRI", NodeKind::Iri),
                ("BlankNode", NodeKind::BlankNode),
                ("Literal", NodeKind::Literal),
                ("BlankNodeOrIRI", NodeKind::BlankNodeOrIri),
                ("BlankNodeOrLiteral", NodeKind::BlankNodeOrLiteral),
                ("IRIOrLiteral", NodeKind::IriOrLiteral),
            ];
            match kinds.iter().find(|(local, _)| self.sh(local) == Some(kind)) {
                Some(&(_, kind)) => out.push(Constraint::NodeKind(kind)),
                None => self.error(node, "sh:nodeKind isn't one of the six node kinds"),
            }
        }

        // Cardinality.
        for value in self.values(node, "minCount") {
            out.extend(
                self.count(node, value, "minCount")
                    .map(Constraint::MinCount),
            );
        }
        for value in self.values(node, "maxCount") {
            out.extend(
                self.count(node, value, "maxCount")
                    .map(Constraint::MaxCount),
            );
        }

        // Value range.
        for (local, bound) in [
            ("minExclusive", Bound::MinExclusive),
            ("minInclusive", Bound::MinInclusive),
            ("maxExclusive", Bound::MaxExclusive),
            ("maxInclusive", Bound::MaxInclusive),
        ] {
            for value in self.values(node, local) {
                match self.graph.decode(value) {
                    Some(term @ Term::Literal(_)) => {
                        out.push(Constraint::Range(bound, Value::of(&term)));
                    }
                    _ => self.error(node, format!("sh:{local} isn't a literal")),
                }
            }
        }

        // Strings.
        for value in self.values(node, "minLength") {
            out.extend(
                self.count(node, value, "minLength")
                    .map(Constraint::MinLength),
            );
        }
        for value in self.values(node, "maxLength") {
            out.extend(
                self.count(node, value, "maxLength")
                    .map(Constraint::MaxLength),
            );
        }
        // None where they are no string: what a pattern means is not known then.
        let flags = match self.one(node, "flags") {
            Some(flags) => self.xsd_string(node, flags, "flags"),
            None => Some(nrese_rdf::Literal::new_simple_literal("")),
        };
        for pattern in self.values(node, "pattern") {
            let pattern = self.xsd_string(node, pattern, "pattern");
            let (Some(pattern), Some(flags)) = (pattern, &flags) else {
                continue;
            };
            match self.patterns.matcher(pattern.value(), flags.value()) {
                Ok(regex) => out.push(Constraint::Pattern(regex)),
                Err(PatternError::Memory(refused)) => {
                    self.refused = Some(refused);
                    break;
                }
                Err(error) => self.error(node, format!("sh:pattern {error}")),
            }
        }
        for languages in self.values(node, "languageIn") {
            let ranges: Option<Vec<String>> = self.list(languages).ok().and_then(|members| {
                members
                    .into_iter()
                    .map(|member| self.literal(member).map(|l| l.value().to_owned()))
                    .collect()
            });
            match ranges {
                Some(ranges) => out.push(Constraint::LanguageIn(ranges)),
                None => self.error(node, "sh:languageIn isn't a list of strings"),
            }
        }
        if self
            .one(node, "uniqueLang")
            .is_some_and(|value| self.is_true(value))
        {
            out.push(Constraint::UniqueLang);
        }

        // Property pairs.
        let pairs: [(&str, PropertyPair); 4] = [
            ("equals", Constraint::Equals),
            ("disjoint", Constraint::Disjoint),
            ("lessThan", Constraint::LessThan),
            ("lessThanOrEquals", Constraint::LessThanOrEquals),
        ];
        for (local, make) in pairs {
            for property in self.values(node, local) {
                if property.kind() == TermKind::Iri {
                    out.push(make(property));
                } else {
                    self.error(node, format!("sh:{local} isn't an IRI"));
                }
            }
        }

        for &(local, parameter) in NESTING_PARAMETERS {
            match parameter {
                ShapeParameter::Single(kind) => {
                    for shape in self.values(node, local) {
                        out.push(Constraint::Nested(NestedConstraint::single(
                            kind,
                            self.shape(shape),
                        )));
                    }
                }
                ShapeParameter::List(kind) => {
                    for head in self.values(node, local) {
                        let members = self.shape_list(node, head, local);
                        out.push(Constraint::Nested(NestedConstraint::logical(kind, members)));
                    }
                }
                ShapeParameter::Qualified { disjoint } => {
                    self.qualified(node, local, disjoint, &mut out);
                }
            }
        }

        // Others.
        if self
            .one(node, "closed")
            .is_some_and(|value| self.is_true(value))
        {
            out.push(Constraint::Closed(self.allowed_properties(node)));
        }
        out.extend(
            self.values(node, "hasValue")
                .into_iter()
                .map(Constraint::HasValue),
        );
        for head in self.values(node, "in") {
            match self.list(head) {
                Ok(members) => {
                    let mut allowed = BTreeSet::new();
                    for member in members.into_iter().take_while(|_| !self.graph.cancelled()) {
                        allowed.insert(member);
                    }
                    if self.graph.cancelled() {
                        break;
                    }
                    out.push(Constraint::In(allowed));
                }
                Err(problem) => self.error(node, format!("sh:in {problem}")),
            }
        }

        // SHACL-SPARQL.
        self.sparql_constraints(node, path, &mut out);
        let components = std::mem::take(&mut self.components);
        self.component_constraints(node, path, &components, &mut out);
        self.components = components;
        out
    }

    fn qualified(&mut self, node: TermId, local: &str, disjoint: &str, out: &mut Vec<Constraint>) {
        let qualified = self.values(node, local);
        if qualified.is_empty() {
            return;
        }
        let min = self
            .one(node, "qualifiedMinCount")
            .and_then(|value| self.count(node, value, "qualifiedMinCount"));
        let max = self
            .one(node, "qualifiedMaxCount")
            .and_then(|value| self.count(node, value, "qualifiedMaxCount"));
        let disjoint = self
            .one(node, disjoint)
            .is_some_and(|value| self.is_true(value));
        // Sibling shapes: the qualified value shapes of the other property shapes of this
        // shape's parents.
        let mut siblings: BTreeSet<TermId> = BTreeSet::new();
        if disjoint && let Some(property) = self.sh(PROPERTY) {
            for parent in self.graph.subjects(property, node) {
                for child in self.graph.objects(parent, property) {
                    siblings.extend(self.values(child, local));
                }
            }
        }
        for shape in qualified {
            let siblings = siblings
                .iter()
                .filter(|&&sibling| sibling != shape)
                .map(|&sibling| self.shape(sibling))
                .collect();
            out.push(Constraint::Nested(NestedConstraint::qualified(
                self.shape(shape),
                min,
                max,
                siblings,
            )));
        }
    }

    /// The predicates a closed shape allows: its property shapes' predicate paths and
    /// `sh:ignoredProperties`.
    fn allowed_properties(&mut self, node: TermId) -> BTreeSet<TermId> {
        let mut allowed = BTreeSet::new();
        for property in self.values(node, PROPERTY) {
            allowed.extend(
                self.values(property, "path")
                    .into_iter()
                    .filter(|path| path.kind() == TermKind::Iri),
            );
        }
        for ignored in self.values(node, "ignoredProperties") {
            match self.list(ignored) {
                Ok(members) => allowed.extend(members),
                Err(problem) => self.error(node, format!("sh:ignoredProperties {problem}")),
            }
        }
        allowed
    }
}

/// A SPARQL-based constraint component of the shapes graph (SHACL §6).
#[derive(Debug, Clone)]
struct ComponentDef {
    node: TermId,
    /// Each parameter: its predicate, the variable it is pre-bound as, whether optional.
    parameters: Vec<(TermId, Variable, bool)>,
    validator: Option<TermId>,
    node_validator: Option<TermId>,
    property_validator: Option<TermId>,
    messages: Vec<TermId>,
}

impl<V: ReadView> Compiler<'_, V> {
    /// The text of a string-valued parameter.
    fn string(&self, node: TermId, local: &str) -> Option<String> {
        self.values(node, local)
            .first()
            .and_then(|&value| self.literal(value))
            .map(|literal| literal.value().to_owned())
    }

    /// A SPARQL check's `sh:message`s, each with its template if it has blocks to fill in.
    /// Once the compile is cancelled the rest are left out: nothing of it is kept.
    fn messages(&self, ids: Vec<TermId>) -> Vec<Message> {
        ids.into_iter()
            .take_while(|_| !self.graph.cancelled())
            .map(|id| Message {
                id,
                template: self
                    .literal(id)
                    .and_then(|literal| sparql::Template::parse(&literal)),
            })
            .collect()
    }

    /// The `PREFIX` lines `node`'s `sh:prefixes` declare: the `sh:declare`s of each value
    /// and of what it imports (`owl:imports`), transitively.
    fn prefixes(&self, node: TermId) -> String {
        let imports = self.graph.iri(OWL_IMPORTS);
        let mut pending = self.values(node, "prefixes");
        let mut seen = BTreeSet::new();
        let mut out = String::new();
        while let Some(ontology) = pending.pop() {
            if !seen.insert(ontology) {
                continue;
            }
            for declaration in self.values(ontology, "declare") {
                if let (Some(prefix), Some(namespace)) = (
                    self.string(declaration, "prefix"),
                    self.string(declaration, "namespace"),
                ) {
                    out.push_str(&format!("PREFIX {prefix}: <{namespace}>\n"));
                }
            }
            if let Some(imports) = imports {
                pending.extend(self.graph.objects(ontology, imports));
            }
        }
        out
    }

    /// The query of `source` (a SPARQL constraint or validator) from `text`: its prefixes,
    /// `$PATH` as a predicate read as `path`, parsed, of the expected form, and pre-bindable
    /// with `pre_bound`. `None` (and an error on `shape`) if not.
    fn sparql_query(
        &mut self,
        shape: TermId,
        source: TermId,
        text: &str,
        path: Option<&Path>,
        pre_bound: &[String],
        ask: bool,
    ) -> Option<Query> {
        let mut parser = SparqlParser::new();
        let graph = &self.graph;
        let iri = |id: TermId| match graph.decode(id) {
            Some(Term::NamedNode(iri)) => Some(iri),
            _ => None,
        };
        if let Some(path) = path.and_then(|path| sparql::path_expression(path, &iri)) {
            parser = parser.with_path_variable(Variable::new_unchecked(sparql::PATH), path);
        }
        let text = format!("{}{text}", self.prefixes(source));
        let query = match parser.parse_query(&text) {
            Ok(query) => query,
            Err(error) => {
                self.error(shape, format!("a SPARQL query doesn't parse: {error}"));
                return None;
            }
        };
        // What is left of `$PATH` after parsing stands elsewhere than as a predicate, or in a
        // node shape's query, which has no path (SHACL §5.2: ill-formed).
        let mut uses_path = false;
        query.pattern().on_used_variable(&mut |variable| {
            uses_path |= variable.as_str() == sparql::PATH;
        });
        if uses_path {
            let problem = match path {
                Some(_) => "a SPARQL query uses $PATH other than as a predicate",
                None => "a SPARQL query uses $PATH outside a property shape",
            };
            self.error(shape, problem);
            return None;
        }
        let pattern = match (&query, ask) {
            (Query::Ask { pattern, .. }, true) | (Query::Select { pattern, .. }, false) => pattern,
            _ => {
                let expected = if ask { "ASK" } else { "SELECT" };
                self.error(shape, format!("a SPARQL query isn't an {expected} query"));
                return None;
            }
        };
        if let Some(problem) = sparql::prebinding_problem(pattern, pre_bound) {
            self.error(
                shape,
                format!("a SPARQL query {problem} (SHACL Appendix A)"),
            );
            return None;
        }
        Some(query)
    }

    /// `sh:sparql` constraints (SHACL §5).
    fn sparql_constraints(&mut self, node: TermId, path: Option<&Path>, out: &mut Vec<Constraint>) {
        for constraint in self.values(node, "sparql") {
            if self
                .one(constraint, "deactivated")
                .is_some_and(|value| self.is_true(value))
            {
                continue;
            }
            let Some(select) = self.string(constraint, "select") else {
                self.error(node, "an sh:sparql constraint has no sh:select");
                continue;
            };
            let pre_bound =
                [sparql::THIS, sparql::SHAPES_GRAPH, sparql::CURRENT_SHAPE].map(str::to_owned);
            let Some(query) = self.sparql_query(node, constraint, &select, path, &pre_bound, false)
            else {
                continue;
            };
            out.push(Constraint::Sparql(Box::new(SparqlCheck {
                source: Some(constraint),
                component: Component::Sparql,
                query,
                ask: false,
                parameters: Vec::new(),
                messages: self.messages(self.values(constraint, "message")),
            })));
        }
    }

    /// The SPARQL-based constraint components of the shapes graph: nodes with parameters
    /// and a validator.
    fn discover_components(&mut self) -> Vec<ComponentDef> {
        let Some(parameter) = self.sh("parameter") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for node in self.graph.subjects_of(parameter) {
            if self.graph.cancelled() {
                break;
            }
            let (validator, node_validator, property_validator) = (
                self.one(node, "validator"),
                self.one(node, "nodeValidator"),
                self.one(node, "propertyValidator"),
            );
            if validator.is_none() && node_validator.is_none() && property_validator.is_none() {
                continue;
            }
            let mut parameters = Vec::new();
            for declared in self.graph.objects(node, parameter) {
                let Some(predicate) = self.one(declared, "path") else {
                    self.error(node, "a parameter has no sh:path");
                    continue;
                };
                let Some(Term::NamedNode(iri)) = self.graph.decode(predicate) else {
                    self.error(node, "a parameter's sh:path isn't an IRI");
                    continue;
                };
                let name = iri
                    .as_str()
                    .rsplit(['#', '/'])
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let optional = self
                    .one(declared, "optional")
                    .is_some_and(|value| self.is_true(value));
                parameters.push((predicate, Variable::new_unchecked(name), optional));
            }
            out.push(ComponentDef {
                node,
                parameters,
                validator,
                node_validator,
                property_validator,
                messages: self.values(node, "message"),
            });
        }
        out
    }

    /// The constraints of the SPARQL-based components that constrain `node`: one per
    /// combination of its values for the components' parameters (SHACL §6.2).
    fn component_constraints(
        &mut self,
        node: TermId,
        path: Option<&Path>,
        components: &[ComponentDef],
        out: &mut Vec<Constraint>,
    ) {
        for component in components {
            if self.graph.cancelled() {
                break;
            }
            let mut values: Vec<crate::model::Parameter> = Vec::new();
            let mut applies = true;
            for (predicate, variable, optional) in &component.parameters {
                let found = self.graph.objects(node, *predicate);
                if found.is_empty() && !optional {
                    applies = false;
                    break;
                }
                if !found.is_empty() {
                    values.push(crate::model::Parameter {
                        predicate: *predicate,
                        variable: variable.clone(),
                        values: found,
                    });
                }
            }
            if !applies || values.is_empty() {
                continue;
            }
            let validator = match path {
                Some(_) => component.property_validator.or(component.validator),
                None => component.node_validator.or(component.validator),
            };
            let Some(validator) = validator else {
                continue;
            };
            let (ask, text) = match (
                self.string(validator, "ask"),
                self.string(validator, "select"),
            ) {
                (Some(ask), _) => (true, ask),
                (None, Some(select)) if Some(validator) != component.validator => (false, select),
                _ => {
                    self.error(
                        node,
                        "a constraint component's validator has no usable query",
                    );
                    continue;
                }
            };
            let mut pre_bound: Vec<String> =
                [sparql::THIS, sparql::SHAPES_GRAPH, sparql::CURRENT_SHAPE]
                    .map(str::to_owned)
                    .into();
            pre_bound.extend(
                component
                    .parameters
                    .iter()
                    .map(|(_, variable, _)| variable.as_str().to_owned()),
            );
            if ask {
                pre_bound.push(sparql::VALUE.to_owned());
            }
            let Some(query) = self.sparql_query(node, validator, &text, path, &pre_bound, ask)
            else {
                continue;
            };
            let messages = match self.values(validator, "message") {
                messages if messages.is_empty() => component.messages.clone(),
                messages => messages,
            };
            // One check for every combination of the parameters' values, which validation
            // runs in turn: the values are kept, not multiplied out.
            out.push(Constraint::Sparql(Box::new(SparqlCheck {
                source: None,
                component: Component::Custom(component.node),
                query,
                ask,
                parameters: values,
                messages: self.messages(messages),
            })));
        }
    }
}
