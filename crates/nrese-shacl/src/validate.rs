//! The validator (design §5): focus nodes from targets, value nodes from paths, results
//! from constraint components.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::ControlFlow;
use std::sync::{Arc, OnceLock};

use nrese_engine::{TermId, TermKind};
use nrese_exec::{Budget, Reservation};
use nrese_rdf::{BlankNode, NamedNode, NamedOrBlankNode, Term, Triple};
use nrese_sparql::value::{Value, compare, lang_matches};
use nrese_sparql::{QueryEvaluationError, ReadView, Resources};

use crate::datatype::well_formed;
use crate::graph::{GraphView, Selection};
use crate::model::{
    Bound, Component, Constraint, Logical, Nesting, NodeKind, Path, Shape, ShapeRef, Shapes,
    SparqlCheck, Target,
};
use crate::sparql;

mod nesting;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";
const RDFS_SUB_CLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";

/// A term a result names: one of the dictionary, or one a SHACL-SPARQL query computed
/// (`CONCAT(…) AS ?value`, `BNODE()`), owned here and never interned, so a validation leaves
/// the dictionary as it found it.
///
/// Which one is decided against a *frontier* view ([`Validator::with_frontier`]): the view
/// validated, or for a comparison of two states the later one, for both. The dictionary only
/// grows, so what the earlier view knows the later knows by the same id, and every id a
/// result holds otherwise (a focus or value node, a shape's path) is the later dictionary's
/// too: one RDF term has one form in both states, whatever made it. Blank nodes and triple
/// terms holding them are the exception ([`Validator::result_term`]). Equality and order are
/// the comparison's: a computed term by its [`Computed::key`], so fresh blank nodes compare
/// up to their names; a stored and a computed term are never equal.
#[derive(Debug, Clone)]
pub(crate) enum ResultTerm {
    Stored(TermId),
    Computed(Box<Computed>),
}

/// A term a query computed: as the report shows it, and as it is compared.
#[derive(Debug, Clone)]
pub(crate) struct Computed {
    /// The term as the query made it: its blank nodes keep the query's names, so one node
    /// of a query is one node of the report, however many results name it.
    pub(crate) term: Term,
    /// The term as it is compared, where that differs from `term`: its fresh blank nodes
    /// named by their place in it and its stored ones by id ([`Validator::triple_key`]).
    key: Option<Term>,
}

impl Computed {
    fn key(&self) -> &Term {
        self.key.as_ref().unwrap_or(&self.term)
    }

    /// The heap it holds.
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + crate::report::term_bytes(&self.term)
            + self.key.as_ref().map_or(0, crate::report::term_bytes)
    }
}

impl ResultTerm {
    fn order(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Stored(a), Self::Stored(b)) => a.cmp(b),
            (Self::Stored(_), Self::Computed(_)) => Ordering::Less,
            (Self::Computed(_), Self::Stored(_)) => Ordering::Greater,
            (Self::Computed(a), Self::Computed(b)) => a.key().cmp(b.key()),
        }
    }
}

impl PartialEq for ResultTerm {
    fn eq(&self, other: &Self) -> bool {
        self.order(other) == Ordering::Equal
    }
}

impl Eq for ResultTerm {}

impl PartialOrd for ResultTerm {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ResultTerm {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order(other)
    }
}

impl std::hash::Hash for ResultTerm {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            Self::Stored(id) => (0_u8, id).hash(state),
            Self::Computed(computed) => (1_u8, computed.key()).hash(state),
        }
    }
}

/// A result's path: the shape's (or a closed shape's predicate, or a stored IRI a query
/// returned as `?path`), or an IRI a query computed, owned as [`Computed`] terms are.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ResultPath {
    Path(Path),
    Computed(Box<NamedNode>),
}

/// A validation result over term ids, with the terms SHACL-SPARQL computed owned.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct RawResult {
    pub(crate) focus: TermId,
    pub(crate) path: Option<ResultPath>,
    pub(crate) value: Option<ResultTerm>,
    pub(crate) shape: ShapeRef,
    pub(crate) component: Component,
    /// `sh:sourceConstraint` (SHACL-SPARQL).
    pub(crate) source: Option<TermId>,
    /// The result's messages, where they aren't the shape's (SHACL-SPARQL): an `sh:message`
    /// as it is, or one a query bound or a template filled in, stored or computed as a value
    /// is ([`Validator::result_term`]).
    pub(crate) messages: Option<Vec<ResultTerm>>,
}

impl RawResult {
    /// What keeping this result can hold, at most: its slot in the vector of its focus node
    /// and in the collected one (each up to twice its items while it grows), and its heap,
    /// the terms a query computed (owned here) included.
    pub(crate) fn retained_bytes(&self) -> usize {
        4 * std::mem::size_of::<Self>()
            + match &self.path {
                None => 0,
                Some(ResultPath::Path(path)) => path_bytes(path),
                Some(ResultPath::Computed(predicate)) => {
                    std::mem::size_of::<NamedNode>() + predicate.as_str().len()
                }
            }
            + match &self.value {
                Some(ResultTerm::Computed(computed)) => computed.bytes(),
                _ => 0,
            }
            + self.messages.as_ref().map_or(0, |messages| {
                messages.capacity() * std::mem::size_of::<ResultTerm>()
                    + messages
                        .iter()
                        .map(|message| match message {
                            ResultTerm::Computed(computed) => computed.bytes(),
                            ResultTerm::Stored(_) => 0,
                        })
                        .sum::<usize>()
            })
    }
}

/// The heap a path holds.
fn path_bytes(path: &Path) -> usize {
    match path {
        Path::Predicate(_) => 0,
        Path::Inverse(inner)
        | Path::ZeroOrMore(inner)
        | Path::OneOrMore(inner)
        | Path::ZeroOrOne(inner) => std::mem::size_of::<Path>() + path_bytes(inner),
        Path::Sequence(parts) | Path::Alternative(parts) => {
            parts.capacity() * std::mem::size_of::<Path>()
                + parts.iter().map(path_bytes).sum::<usize>()
        }
    }
}

/// A validation's failures with their charge, which goes where they go: the report takes
/// both, nothing is charged twice. The fields drop in this order: the strings are freed,
/// then their charge returned.
pub(crate) struct Failures {
    pub(crate) list: Vec<String>,
    /// The key of each focus-node failure, `list[graph_wide..]`'s, in its order, where the
    /// validator was keyed ([`Validator::keyed`]); else none.
    pub(crate) keys: Vec<FailureKey>,
    pub(crate) held: Reservation,
    /// How many of `list`'s first entries are graph-wide (an unsupported `sh:entailment`):
    /// they have no focus node. The rest are each at a focus node.
    pub(crate) graph_wide: usize,
}

/// A focus-node failure as it is compared across two compilations (design 9a §6.3): the
/// shape's node, the focus node and the constraint, its `sh:sourceConstraint` or, for a
/// component's validator, the component with its parameters' predicates and values
/// ([`crate::model::SparqlCheck::constraint`]). Its text is not part of it: two constraints
/// can fail with the same words. Terms by id, of the one dictionary both states share.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FailureKey {
    shape: TermId,
    focus: TermId,
    source: Option<TermId>,
    component: Component,
    parameters: Box<[(TermId, TermId)]>,
}

/// The size a failure's text is charged at where it is kept ([`charge_to`]), and released
/// at: its slot twice (for the vector's growth), and the text.
pub(crate) fn failure_bytes(failure: &str) -> usize {
    2 * std::mem::size_of::<String>() + failure.len()
}

/// The size a failure's key is charged at, where one is kept for a comparison
/// ([`KeptFailures::Keyed`]), and released at when it is freed ([`subtract`]): its slot
/// twice, and its parameters.
fn key_bytes(key: &FailureKey) -> usize {
    2 * std::mem::size_of::<FailureKey>() + std::mem::size_of_val(&*key.parameters)
}

/// How many entries the indexing and the subtraction of failures take between checks of
/// their resources.
const CHECK_EVERY: usize = 1024;

/// A later validation's focus-node failures by key, each taken by at most one earlier
/// failure with its key, so what the earlier side matches doesn't depend on the order its
/// evaluations run in. Indexed once every later failure is made ([`Matches::index`]); the
/// earlier side's evaluations match only while it is open ([`Matches::open`]).
pub(crate) struct Matches {
    index: OnceLock<Index>,
    open: std::sync::atomic::AtomicBool,
    held: std::sync::Mutex<Reservation>,
}

/// The later failures' keys, the positions of the keys in key order, and at the first
/// position of each run of equal keys how many of the run are taken (the run's first ones).
struct Index {
    keys: Vec<FailureKey>,
    order: Vec<usize>,
    taken: Vec<std::sync::atomic::AtomicUsize>,
}

impl Matches {
    pub(crate) fn new(resources: &Resources) -> Self {
        Self {
            index: OnceLock::new(),
            open: std::sync::atomic::AtomicBool::new(true),
            held: std::sync::Mutex::new(Reservation::new(Arc::new(resources.memory.part()))),
        }
    }

    /// Takes `keys`, the later side's, and sorts their positions by key, each position
    /// charged first; checks `resources` as it goes and around the sort.
    pub(crate) fn index(
        &self,
        keys: Vec<FailureKey>,
        resources: &Resources,
    ) -> Result<(), QueryEvaluationError> {
        let position = 2 * std::mem::size_of::<usize>();
        lock(&self.held).charge(keys.len() * position)?;
        let (mut order, mut taken) = (
            Vec::with_capacity(keys.len()),
            Vec::with_capacity(keys.len()),
        );
        for at in 0..keys.len() {
            if at % CHECK_EVERY == 0 {
                resources.check()?;
            }
            order.push(at);
            taken.push(std::sync::atomic::AtomicUsize::new(0));
        }
        resources.check()?;
        order.sort_unstable_by(|&a, &b| keys[a].cmp(&keys[b]));
        resources.check()?;
        let indexed = self.index.set(Index { keys, order, taken });
        assert!(indexed.is_ok(), "the later failures are indexed once");
        Ok(())
    }

    /// Whether the earlier side's evaluations match: only those whose failures count.
    pub(crate) fn open(&self, open: bool) {
        self.open.store(open, std::sync::atomic::Ordering::Release);
    }

    /// An earlier failure with `key`: it takes a later one with the same key not yet taken,
    /// the run of equal keys found by two binary searches and counted at its first position.
    fn matched(&self, key: &FailureKey) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        if !self.open.load(Acquire) {
            return;
        }
        let Some(index) = self.index.get() else {
            return;
        };
        let first = index.order.partition_point(|&at| index.keys[at] < *key);
        let run = index.order[first..].partition_point(|&at| index.keys[at] == *key);
        if run > 0 {
            let _ = index.taken[first]
                .fetch_update(AcqRel, Acquire, |taken| (taken < run).then_some(taken + 1));
        }
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Takes from `failures` each focus-node failure an earlier one took: what is left is the
/// change's, the graph-wide failures whole. Every key is freed, with the texts it removes,
/// then their charge returned; it polls `resources` as it goes, then frees `matches` and
/// returns its charge.
pub(crate) fn subtract(
    failures: &mut Failures,
    matches: Matches,
    resources: &Resources,
) -> Result<(), QueryEvaluationError> {
    let Matches { index, held, .. } = matches;
    let mut held = held
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Which failures were taken, in their own order.
    let (keys, taken) = match index.into_inner() {
        Some(Index { keys, order, taken }) => {
            held.charge(keys.len() * std::mem::size_of::<bool>())?;
            let mut removed = vec![false; keys.len()];
            // A run's taken count is at its first position: its first ones are removed.
            let mut left = 0;
            for (position, (&at, taken)) in order.iter().zip(&taken).enumerate() {
                if position % CHECK_EVERY == 0 {
                    resources.check()?;
                }
                left = left.max(taken.load(std::sync::atomic::Ordering::Acquire));
                if left > 0 {
                    removed[at] = true;
                    left -= 1;
                }
            }
            (keys, removed)
        }
        None => (std::mem::take(&mut failures.keys), Vec::new()),
    };
    let wide = failures.graph_wide;
    let (mut kept, mut released) = (wide, 0);
    for at in wide..failures.list.len() {
        if at % CHECK_EVERY == 0 {
            resources.check()?;
        }
        released += keys.get(at - wide).map_or(0, key_bytes);
        if taken.get(at - wide).copied().unwrap_or(false) {
            released += failure_bytes(&failures.list[at]);
            continue;
        }
        failures.list.swap(kept, at);
        kept += 1;
    }
    failures.list.truncate(kept);
    failures.list.shrink_to_fit();
    drop((keys, taken));
    failures.held.release(released);
    drop(held);
    resources.check()
}

/// Which failures a validator keeps.
#[derive(Clone, Copy)]
enum KeptFailures<'a> {
    /// Every failure's text, and no key: nothing compares them.
    All,
    /// Every failure's text, and each focus-node one's key, for a comparison with another
    /// state's ([`Validator::keyed`]).
    Keyed,
    /// None is made or charged ([`validate_raw_results`]).
    None,
    /// None is kept: each focus-node failure is matched against the later side's, by key,
    /// with no text made; no graph-wide one is made.
    Matching(&'a Matches),
}

/// What a validation keeps ([`Validator::into_failures`]): its results, its failures with
/// their charge, and the results' charge (free the results, then drop it).
pub(crate) type Kept = (Vec<RawResult>, Failures, Reservation);

/// The results one task keeps ([`Validator::validate_all`]), with their charge: the task's
/// own, so the tasks of a validation charge without sharing a lock. The fields drop in this
/// order: the results are freed, then their charge returned.
pub(crate) struct TaskResults {
    list: Vec<RawResult>,
    held: Reservation,
}

impl TaskResults {
    fn new(budget: &Arc<Budget>) -> Self {
        Self {
            list: Vec::new(),
            held: Reservation::new(Arc::clone(budget)),
        }
    }

    /// Membership in a comparison-only task sorted by [`Validator::results_at`].
    pub(crate) fn contains(&self, result: &RawResult) -> bool {
        self.list.binary_search(result).is_ok()
    }

    /// Drops the results from `start` on, then returns their charge.
    fn truncate(&mut self, start: usize) {
        let dropped: usize = self.list[start..]
            .iter()
            .map(RawResult::retained_bytes)
            .sum();
        self.list.truncate(start);
        self.held.release(dropped);
    }
}

/// What a full validation is for.
#[derive(Clone, Copy)]
pub(crate) enum Purpose {
    /// It is the answer to who asked ([`Validator::taken`]).
    Answer,
    /// A change is judged by it: its results are compared with each other and with those of the
    /// state before ([`Validator::comparing`]), its focus-node failures only where that state
    /// has shapes (`failures_too`, [`Validator::keyed`]).
    Change { failures_too: bool },
}

/// Validates the data in `data` against every targeted shape: the results, and the
/// failures (SPARQL-based constraints that couldn't be evaluated), with their charge to
/// `resources`' envelope. Focus nodes are validated in parallel; the results keep the
/// sequential order. A stop of `resources` is the outcome instead
/// ([`Validator::into_failures`]).
pub(crate) fn validate_raw<V: ReadView + Sync>(
    view: &V,
    shapes: &Shapes,
    data: Selection,
    resources: &Resources,
    purpose: Purpose,
) -> Result<Kept, QueryEvaluationError> {
    resources.check()?;
    let mut validator = Validator::new(view, shapes, data, resources);
    match purpose {
        Purpose::Answer => validator.reports = true,
        Purpose::Change { failures_too } => {
            validator = validator.comparing();
            if failures_too {
                validator = validator.keyed();
            }
        }
    }
    let results = validate_every_focus(&validator, shapes);
    let (failures, held) = validator.into_failures()?;
    Ok((results, failures, held))
}

/// [`validate_raw`]'s results, with their charge, for the state before a change, compared
/// with the state after: its failures are not kept, so they can't refuse it; each focus-node
/// one is matched in `matches` (the state after's), and none is made where there are none.
/// Its terms are told stored or computed against `frontier`, the state after's dictionary
/// ([`ResultTerm`]).
pub(crate) fn validate_raw_results<'a, V: ReadView + Sync>(
    view: &'a V,
    shapes: &'a Shapes,
    data: Selection,
    resources: &'a Resources,
    frontier: &'a Frontier<'a>,
    matches: Option<&'a Matches>,
) -> Result<(Vec<RawResult>, Reservation), QueryEvaluationError> {
    resources.check()?;
    let kept = matches.map_or(KeptFailures::None, KeptFailures::Matching);
    let validator = Validator::build(view, shapes, data, resources, kept)
        .with_frontier(frontier)
        .comparing();
    let results = validate_every_focus(&validator, shapes);
    let (_, held) = validator.into_failures()?;
    Ok((results, held))
}

/// Every targeted shape against each of its focus nodes; after a stop, nothing (freed
/// before the validator's charge goes).
fn validate_every_focus<V: ReadView + Sync>(
    validator: &Validator<'_, V>,
    shapes: &Shapes,
) -> Vec<RawResult> {
    let work: Vec<(ShapeRef, TermId)> = shapes
        .targeted()
        .flat_map(|shape| {
            validator
                .focus_nodes(&shapes.shapes[shape])
                .into_iter()
                .map(move |focus| (shape, focus))
        })
        .collect();
    let results = validator.validate_all(&work);
    if validator.has_stopped() {
        return Vec::new();
    }
    results
}

/// Charges `bytes` to `held`, or records the refusal as the validation's stop.
fn charge_to(
    held: &std::sync::Mutex<Reservation>,
    stop: &OnceLock<QueryEvaluationError>,
    bytes: usize,
) -> bool {
    let charged = held
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .charge(bytes);
    match charged {
        Ok(()) => true,
        Err(refused) => {
            let _ = stop.set(QueryEvaluationError::MemoryLimit(refused));
            false
        }
    }
}

/// Whether validating `data` against `shapes` checks anything: an active targeted shape
/// that can fail ([`can_fail`]) and has at least one focus node. A conforming report with
/// nothing applicable is a vacuous pass.
pub(crate) fn applicable<V: ReadView + Sync>(view: &V, shapes: &Shapes, data: Selection) -> bool {
    // Only targets are read: no constraint runs, so nothing that resources stop.
    let resources = Resources::default();
    let validator = Validator::discarding_failures(view, shapes, data, &resources);
    let fails = can_fail(shapes);
    shapes
        .targeted()
        .any(|shape| fails[shape] && !validator.focus_nodes(&shapes.shapes[shape]).is_empty())
}

/// Which shapes can produce a result for some node: an active shape with a constraint that
/// can fail. A shape that can't is satisfied by every node (an empty or deactivated shape
/// conforms), which decides the logical components: `sh:not` of any shape can fail (a node
/// that conforms fails it), `sh:or` only if every member can, `sh:xone` of one member as
/// that member.
///
/// The least fixpoint over the shapes: every shape starts as one that can't fail, and a
/// shape is checked again when one it names turns out to fail. The rules only ever turn a
/// shape to "can fail", so each turns at most once; a shape reached again through itself
/// counts as conforming meanwhile, as validation takes a node being validated against a
/// shape to conform. The answer doesn't depend on the order shapes are visited in.
fn can_fail(shapes: &Shapes) -> Vec<bool> {
    let count = shapes.shapes.len();
    // The shapes that name each shape in a constraint whose answer depends on it.
    let mut named_by: Vec<Vec<ShapeRef>> = vec![Vec::new(); count];
    for (shape, compiled) in shapes.shapes.iter().enumerate() {
        for constraint in &compiled.constraints {
            if let Constraint::Nested(nested) = constraint
                && nested.depends_on_members()
            {
                for member in nested.references() {
                    named_by[member].push(shape);
                }
            }
        }
    }
    let mut fails = vec![false; count];
    let mut work: Vec<ShapeRef> = (0..count).collect();
    while let Some(shape) = work.pop() {
        let compiled = &shapes.shapes[shape];
        if fails[shape] || compiled.deactivated {
            continue;
        }
        if compiled
            .constraints
            .iter()
            .any(|constraint| constraint_can_fail(constraint, &fails))
        {
            fails[shape] = true;
            work.extend_from_slice(&named_by[shape]);
        }
    }
    fails
}

/// Whether `constraint` can fail, given which shapes can (`fails`).
fn constraint_can_fail(constraint: &Constraint, fails: &[bool]) -> bool {
    match constraint {
        Constraint::Nested(nested) => {
            let mut members = nested.references().map(|member| fails[member]);
            match nested.kind {
                // A conforming node fails sh:not, even when the nested shape cannot fail.
                Nesting::Not => true,
                Nesting::Node | Nesting::Property => members.next().expect("a direct reference"),
                Nesting::Logical(Logical::And) => members.any(|fails| fails),
                // Never fails if one member always conforms.
                Nesting::Logical(Logical::Or) => members.all(|fails| fails),
                // Never fails only if there is one member that always conforms.
                Nesting::Logical(Logical::Xone) => {
                    members.next() != Some(false) || members.next().is_some()
                }
                // A count can be below a positive minimum or above a maximum.
                Nesting::Qualified { min, max } => min.is_some_and(|min| min > 0) || max.is_some(),
            }
        }
        _ => true,
    }
}

pub(crate) struct Validator<'a, V: ReadView> {
    graph: GraphView<'a, V>,
    shapes: &'a Shapes,
    /// What the validation runs on, its SHACL-SPARQL queries included.
    resources: &'a Resources,
    /// The first stop met: the cancellation fired, or the envelope refused a query's
    /// charge. From then on work returns without results, and the stop is the validation's
    /// outcome, whatever the work returned.
    stop: OnceLock<QueryEvaluationError>,
    /// The failures' texts, and the focus-node ones' keys ([`Failures`]).
    failures: std::sync::Mutex<(Vec<String>, Vec<FailureKey>)>,
    /// The charge, to the request's envelope, for the failures kept: made before each is
    /// kept; it goes with them ([`Failures`]). Declared after them: freed, then returned.
    held_failures: std::sync::Mutex<Reservation>,
    /// The charge for the results kept: made before each is kept, by its task
    /// ([`TaskResults`]), and taken over here when the task ends; held until they are dropped.
    held_results: std::sync::Mutex<Reservation>,
    /// The budget the results are charged to (`held_results`' and the tasks').
    results_budget: Arc<Budget>,
    /// Which failures are kept: none where they are thrown away ([`validate_raw_results`]),
    /// so they are neither made nor charged there.
    keep_failures: KeptFailures<'a>,
    /// How many of the failures are graph-wide: those made as the validator is built.
    graph_wide: usize,
    /// The view whose dictionary decides whether a term a query bound is stored or computed
    /// ([`ResultTerm`]); `None`: this validator's own.
    frontier: Option<&'a Frontier<'a>>,
    /// Whether its results are compared with another state's ([`Validator::comparing`]): only
    /// then do blank nodes a query bound need their comparison form.
    compares: bool,
    /// Whether its report is the answer to who asked, not a commit gate's
    /// ([`Validator::taken`]).
    reports: bool,
    rdf_type: Option<TermId>,
    /// Each class the shapes name, with its subclasses (itself included).
    classes: HashMap<TermId, BTreeSet<TermId>>,
    /// Whether each shape nests none: as a `sh:property` it is checked in place, without a
    /// frame of the walk ([`nesting`]).
    leaves: Vec<bool>,
}

/// A frontier view's lookup ([`ResultTerm`]): the id of a term it knows.
pub(crate) type Frontier<'a> = dyn Fn(&Term) -> Option<TermId> + Sync + 'a;

/// The comparison form of a stored blank node inside a computed term: an IRI no data can
/// hold (its salt is drawn once per process), naming the node by id, so it is never taken
/// for a fresh blank node nor renamed with them.
fn stored_blank(id: TermId) -> NamedNode {
    static SALT: OnceLock<u64> = OnceLock::new();
    let salt = SALT.get_or_init(|| {
        std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), 0_u8)
    });
    NamedNode::new_unchecked(format!("urn:nrese-shacl:{salt:016x}:blank:{}", id.raw()))
}

/// The comparison form of a lone fresh blank node: every fresh node is the same up to its
/// name. (A computed term's other keys are triple terms or hold no blank node.)
fn fresh_blank() -> Term {
    BlankNode::new_unchecked("fresh").into()
}

/// Whether `term` is a blank node or a triple term holding one, at any depth.
fn holds_blank_node(term: &Term) -> bool {
    match term {
        Term::BlankNode(_) => true,
        Term::Triple(triple) => {
            matches!(triple.subject, NamedOrBlankNode::BlankNode(_))
                || holds_blank_node(&triple.object)
        }
        _ => false,
    }
}

impl<'a, V: ReadView> Validator<'a, V> {
    pub(crate) fn new(
        view: &'a V,
        shapes: &'a Shapes,
        data: Selection,
        resources: &'a Resources,
    ) -> Self {
        Self::build(view, shapes, data, resources, KeptFailures::All)
    }

    /// A validator whose failures are thrown away: none is made or charged.
    pub(crate) fn discarding_failures(
        view: &'a V,
        shapes: &'a Shapes,
        data: Selection,
        resources: &'a Resources,
    ) -> Self {
        Self::build(view, shapes, data, resources, KeptFailures::None)
    }

    /// A validator of the state before a change whose focus-node failures are matched in
    /// `matches`, the state after's, and not kept ([`validate_raw_results`]).
    pub(crate) fn matching(
        view: &'a V,
        shapes: &'a Shapes,
        data: Selection,
        resources: &'a Resources,
        matches: &'a Matches,
    ) -> Self {
        Self::build(
            view,
            shapes,
            data,
            resources,
            KeptFailures::Matching(matches),
        )
    }

    fn build(
        view: &'a V,
        shapes: &'a Shapes,
        data: Selection,
        resources: &'a Resources,
        keep_failures: KeptFailures<'a>,
    ) -> Self {
        let graph = GraphView::new(view, data);
        let results_budget = Arc::new(resources.memory.part());
        let mut validator = Self {
            rdf_type: graph.iri(RDF_TYPE),
            graph,
            shapes,
            resources,
            stop: OnceLock::new(),
            failures: std::sync::Mutex::default(),
            held_failures: std::sync::Mutex::new(Reservation::new(Arc::new(
                resources.memory.part(),
            ))),
            held_results: std::sync::Mutex::new(Reservation::new(Arc::clone(&results_budget))),
            results_budget,
            keep_failures,
            graph_wide: 0,
            frontier: None,
            compares: false,
            reports: false,
            classes: HashMap::new(),
            leaves: (shapes.shapes.iter())
                .map(|shape| {
                    !shape
                        .constraints
                        .iter()
                        .any(|c| matches!(c, Constraint::Nested(_)))
                })
                .collect(),
        };
        let sub_class_of = graph.iri(RDFS_SUB_CLASS_OF);
        for shape in &shapes.shapes {
            let named = shape
                .targets
                .iter()
                .filter_map(|target| match target {
                    Target::Class(class) => Some(*class),
                    _ => None,
                })
                .chain(shape.constraints.iter().filter_map(|c| match c {
                    Constraint::Class(class) => Some(*class),
                    _ => None,
                }));
            for class in named {
                validator
                    .classes
                    .entry(class)
                    .or_insert_with(|| subclasses(&graph, sub_class_of, class));
            }
        }
        // The shapes graph's `sh:entailment` values are failures of every validation (SHACL
        // §1.5: no entailment regime is supported), the first ones, charged as the others are.
        if matches!(
            validator.keep_failures,
            KeptFailures::All | KeptFailures::Keyed
        ) {
            for &regime in &shapes.entailments {
                let regime = graph
                    .decode(regime)
                    .map_or_else(String::new, |term| term.to_string());
                let failure = format!(
                    "the shapes graph asks for the entailment regime {regime} (sh:entailment), \
                     which this processor doesn't support"
                );
                if charge_to(
                    &validator.held_failures,
                    &validator.stop,
                    failure_bytes(&failure),
                ) {
                    let failures = validator.failures.get_mut();
                    let failures = failures.unwrap_or_else(std::sync::PoisonError::into_inner);
                    failures.0.push(failure);
                    validator.graph_wide = failures.0.len();
                }
            }
        }
        validator
    }

    /// The validator, deciding stored and computed terms against `frontier`'s dictionary: the
    /// later state's, where this one (the earlier) is compared with it ([`ResultTerm`]).
    pub(crate) fn with_frontier(mut self, frontier: &'a Frontier<'a>) -> Self {
        self.frontier = Some(frontier);
        self
    }

    /// The validator, its results to be compared with another state's ([`validate_changes`],
    /// [`validate_shapes_change`]): blank nodes a query bound get their comparison form
    /// ([`Validator::result_term`]). Without it (a report alone) they are kept as the query
    /// made them, which is what the report shows either way.
    ///
    /// [`validate_changes`]: crate::validate_changes
    /// [`validate_shapes_change`]: crate::validate_shapes_change
    pub(crate) fn comparing(mut self) -> Self {
        self.compares = true;
        self
    }

    /// The validator, keeping each focus-node failure's key beside its text, charged with it,
    /// for a comparison with another state's failures ([`Matches`]); without it none is made.
    pub(crate) fn keyed(mut self) -> Self {
        if matches!(self.keep_failures, KeptFailures::All) {
            self.keep_failures = KeptFailures::Keyed;
        }
        self
    }

    /// The id of `term` in the frontier's dictionary.
    fn known(&self, term: &Term) -> Option<TermId> {
        match self.frontier {
            Some(frontier) => frontier(term),
            None => self.graph.lookup(term),
        }
    }

    /// A term a query bound, as a result holds it: its id where the frontier knows it; else
    /// owned, with its comparison form. A blank node is stored where this view knows it (a node
    /// of this state's data, compared by id), else fresh (one the query made): the frontier
    /// isn't asked, since a later state may store a node under a fresh node's name. A triple
    /// term holding a fresh blank node can't be stored (the dictionary knows a triple term only
    /// with its parts): computed, compared by [`Validator::triple_key`]. One holding only this
    /// state's blank nodes goes through the frontier as any other term. Where nothing compares
    /// the results ([`Validator::comparing`]), a blank node or a triple term holding one is the
    /// query's term as it is: no lookup, no comparison form (the report shows the same term).
    fn result_term(&self, term: Term) -> ResultTerm {
        if !self.compares && holds_blank_node(&term) {
            return ResultTerm::Computed(Box::new(Computed { term, key: None }));
        }
        if let Term::BlankNode(_) = term {
            return match self.graph.lookup(&term) {
                Some(id) => ResultTerm::Stored(id),
                None => ResultTerm::Computed(Box::new(Computed {
                    term,
                    key: Some(fresh_blank()),
                })),
            };
        }
        let key = match &term {
            Term::Triple(_) if holds_blank_node(&term) => {
                let mut fresh = Vec::new();
                let key = self.triple_key(&term, &mut fresh);
                if !fresh.is_empty() {
                    return ResultTerm::Computed(Box::new(Computed {
                        term,
                        key: Some(key),
                    }));
                }
                Some(key)
            }
            _ => None,
        };
        match self.known(&term) {
            Some(id) => ResultTerm::Stored(id),
            None => ResultTerm::Computed(Box::new(Computed { term, key })),
        }
    }

    /// The comparison form of a triple term holding blank nodes: each this view knows named by
    /// its [`stored_blank`] IRI, each fresh one (gathered in `fresh`) by its place among them in
    /// order of first appearance, subject before object, depth first. A triple term is an
    /// ordered tree, so a renaming of fresh blank nodes that maps one term onto another maps
    /// each place to the same place: two terms are the same up to their fresh nodes' names
    /// exactly when their forms are equal. One walk over the term.
    fn triple_key(&self, term: &Term, fresh: &mut Vec<BlankNode>) -> Term {
        let mut blank = |node: &BlankNode| -> Term {
            match self.graph.lookup(&Term::BlankNode(node.clone())) {
                Some(id) => stored_blank(id).into(),
                None => {
                    let place = match fresh.iter().position(|seen| seen == node) {
                        Some(place) => place,
                        None => {
                            fresh.push(node.clone());
                            fresh.len() - 1
                        }
                    };
                    BlankNode::new_unchecked(format!("f{place}")).into()
                }
            }
        };
        match term {
            Term::BlankNode(node) => blank(node),
            Term::Triple(triple) => {
                let subject = match &triple.subject {
                    NamedOrBlankNode::BlankNode(node) => match blank(node) {
                        Term::NamedNode(stored) => NamedOrBlankNode::NamedNode(stored),
                        Term::BlankNode(renamed) => NamedOrBlankNode::BlankNode(renamed),
                        _ => unreachable!("a blank node's form is an IRI or a blank node"),
                    },
                    NamedOrBlankNode::NamedNode(_) => triple.subject.clone(),
                };
                let object = self.triple_key(&triple.object, fresh);
                Term::Triple(Box::new(Triple::new(
                    subject,
                    triple.predicate.clone(),
                    object,
                )))
            }
            _ => term.clone(),
        }
    }

    /// An IRI a query bound as `?path`, as a result holds it (as [`Validator::result_term`]).
    fn result_path(&self, path: NamedNode) -> ResultPath {
        let path = Term::NamedNode(path);
        match self.known(&path) {
            Some(id) => ResultPath::Path(Path::Predicate(id)),
            None => match path {
                Term::NamedNode(path) => ResultPath::Computed(Box::new(path)),
                _ => unreachable!("made a named node above"),
            },
        }
    }

    /// The failures recorded while validating, with their charge, and the charge for the
    /// results kept; or the stop that ended it: then no result it produced may be used (drop
    /// them first: [`Validator::has_stopped`]).
    pub(crate) fn into_failures(self) -> Result<(Failures, Reservation), QueryEvaluationError> {
        if let Some(stop) = self.stop.into_inner() {
            return Err(stop);
        }
        let (list, keys) = self
            .failures
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = self
            .held_failures
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let results = self
            .held_results
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let graph_wide = self.graph_wide;
        Ok((
            Failures {
                list,
                keys,
                held,
                graph_wide,
            },
            results,
        ))
    }

    /// How many focus-node failures it has made.
    pub(crate) fn focus_failures(&self) -> usize {
        lock(&self.failures).1.len()
    }

    /// Indexes its focus-node failures' keys in `matches` ([`Matches::index`]), which holds
    /// them from then on; they keep their charge, which [`subtract`] returns.
    pub(crate) fn index_failures(&self, matches: &Matches) -> Result<(), QueryEvaluationError> {
        let keys = std::mem::take(&mut lock(&self.failures).1);
        matches.index(keys, self.resources)
    }

    /// Whether a stop was met: the results made are then dropped before the validator (and
    /// with it their charge) goes.
    pub(crate) fn has_stopped(&self) -> bool {
        self.stop.get().is_some()
    }

    /// Returns `bytes` charged for results that have been dropped.
    pub(crate) fn release(&self, bytes: usize) {
        self.held_results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release(bytes);
    }

    /// Keeps `result` in `results`, charged first to the task's own reservation (no lock); a
    /// refusal is the validation's stop.
    fn keep(&self, results: &mut TaskResults, result: RawResult) {
        self.keep_prepaid(results, result, 0);
    }

    /// [`Validator::keep`] of a result `prepaid` of whose bytes the task's reservation holds
    /// already (texts charged as they were made): the rest is charged, so the result is
    /// charged once as a whole, with no moment uncharged. A refusal drops the result, then
    /// returns `prepaid`.
    fn keep_prepaid(&self, results: &mut TaskResults, result: RawResult, prepaid: usize) {
        let bytes = result.retained_bytes();
        match results.held.charge(bytes.saturating_sub(prepaid)) {
            Ok(()) => {
                results.list.push(result);
                results.held.release(prepaid.saturating_sub(bytes));
            }
            Err(refused) => {
                drop(result);
                results.held.release(prepaid);
                let _ = self.stop.set(QueryEvaluationError::MemoryLimit(refused));
            }
        }
    }

    /// A task's results, its charge taken over by the validation's (one lock a task): the
    /// charge is never returned in between, so the results stay charged throughout.
    fn adopt(&self, task: TaskResults) -> Vec<RawResult> {
        let TaskResults { list, held } = task;
        let bytes = held.transfer();
        let mut shared = self
            .held_results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let empty = Reservation::new(Arc::clone(&self.results_budget));
        let total = std::mem::replace(&mut *shared, empty).transfer() + bytes;
        *shared = Reservation::adopt(Arc::clone(&self.results_budget), total);
        list
    }

    /// Whether the validation has stopped: a stop was met, or the cancellation fires now
    /// (recorded as the stop).
    pub(crate) fn stopped(&self) -> bool {
        if self.stop.get().is_some() {
            return true;
        }
        match self.resources.check() {
            Ok(()) => false,
            Err(stop) => {
                let _ = self.stop.set(stop);
                true
            }
        }
    }

    /// The results of validating each `(shape, focus node)` of `work`, in that order: in
    /// parallel, a few dozen nodes per task. Each task reuses its walk and charges results
    /// to its own reservation, taken over by the validation's when it ends
    /// ([`Validator::adopt`]). The fold hands its value on at every node: boxed, that is a
    /// pointer, not the walk's few hundred bytes.
    pub(crate) fn validate_all(&self, work: &[(ShapeRef, TermId)]) -> Vec<RawResult>
    where
        V: Sync,
    {
        use rayon::prelude::*;
        work.par_iter()
            .with_min_len(32)
            .fold(
                || {
                    Box::new((
                        TaskResults::new(&self.results_budget),
                        nesting::Walk::new(&self.results_budget),
                    ))
                },
                |mut task, &(shape, focus)| {
                    let (results, walk) = &mut *task;
                    self.validate_node(shape, focus, results, walk);
                    task
                },
            )
            .map(|task| self.adopt(task.0))
            .flat_map_iter(|list| list)
            .collect()
    }

    pub(crate) fn focus_nodes(&self, shape: &Shape) -> Vec<TermId> {
        let mut nodes: Vec<TermId> = Vec::new();
        for target in &shape.targets {
            match *target {
                Target::Node(node) => nodes.push(node),
                Target::Class(class) => {
                    if let Some(rdf_type) = self.rdf_type {
                        for &subclass in &self.classes[&class] {
                            nodes.extend(self.graph.subjects(rdf_type, subclass));
                        }
                    }
                }
                Target::SubjectsOf(predicate) => nodes.extend(self.graph.subjects_of(predicate)),
                Target::ObjectsOf(predicate) => nodes.extend(self.graph.objects_of(predicate)),
            }
        }
        nodes.sort_unstable();
        nodes.dedup();
        nodes
    }

    /// A point lookup for the same targets `focus_nodes` enumerates.
    pub(crate) fn is_focus(&self, shape: &Shape, node: TermId) -> bool {
        shape.targets.iter().any(|target| match *target {
            Target::Node(focus) => node == focus,
            Target::Class(class) => self.is_instance(node, class),
            Target::SubjectsOf(predicate) => self
                .graph
                .scan(Some(node), Some(predicate), None)
                .next()
                .is_some(),
            Target::ObjectsOf(predicate) => self
                .graph
                .scan(None, Some(predicate), Some(node))
                .next()
                .is_some(),
        })
    }

    /// Results at a source shape and focus, sorted for membership checks. In acyclic
    /// shapes the validation at this pair is independent of its callers.
    pub(crate) fn results_at(&self, shape: ShapeRef, focus: TermId) -> TaskResults {
        let mut task = TaskResults::new(&self.results_budget);
        let mut walk = nesting::Walk::new(&self.results_budget);
        self.validate_node(shape, focus, &mut task, &mut walk);
        task.list.sort_unstable();
        task
    }

    /// Whether `node` is a SHACL instance of `class`: typed by it or by a subclass.
    fn is_instance(&self, node: TermId, class: TermId) -> bool {
        let Some(rdf_type) = self.rdf_type else {
            return false;
        };
        let subclasses = &self.classes[&class];
        !node.kind().is_literal()
            && self
                .graph
                .objects(node, rdf_type)
                .iter()
                .any(|class| subclasses.contains(class))
    }

    /// The string `sh:minLength`, `sh:maxLength` and `sh:pattern` look at: an IRI or a
    /// literal's lexical form; blank nodes have none.
    fn string(&self, node: TermId) -> Option<String> {
        match self.graph.decode(node)? {
            Term::NamedNode(node) => Some(node.into_string()),
            Term::Literal(literal) => Some(literal.value().to_owned()),
            Term::BlankNode(_) | Term::Triple(_) => None,
        }
    }

    fn value(&self, node: TermId) -> Option<Value> {
        self.graph.decode(node).map(|term| Value::of(&term))
    }

    /// The language tag of `node`, lower-cased, if it is a language-tagged literal.
    fn language(&self, node: TermId) -> Option<String> {
        if node.kind() != TermKind::LangString {
            return None;
        }
        match self.graph.decode(node)? {
            Term::Literal(literal) => literal.language().map(str::to_ascii_lowercase),
            _ => None,
        }
    }

    fn has_datatype(&self, node: TermId, datatype: &str) -> bool {
        if !node.kind().is_literal() {
            return false;
        }
        match self.graph.decode(node) {
            Some(Term::Literal(literal)) => {
                let actual = if literal.language().is_some() {
                    RDF_LANG_STRING
                } else {
                    literal.datatype().as_str()
                };
                actual == datatype && well_formed(datatype, literal.value(), literal.language())
            }
            _ => false,
        }
    }

    #[expect(clippy::too_many_lines)]
    fn check_local(
        &self,
        shape_ref: ShapeRef,
        focus: TermId,
        values: &[TermId],
        constraint: &Constraint,
        results: &mut TaskResults,
    ) {
        let result = |component, value| self.core_result(shape_ref, focus, component, value);
        // One result per value node that fails `ok`.
        let mut each = |component: Component, ok: &mut dyn FnMut(TermId) -> bool| {
            for &value in values {
                if !ok(value) {
                    self.keep(results, result(component, Some(value)));
                }
            }
        };
        match constraint {
            Constraint::Class(class) => {
                each(Component::Class, &mut |v| self.is_instance(v, *class));
            }
            Constraint::Datatype(datatype) => {
                each(Component::Datatype, &mut |v| self.has_datatype(v, datatype));
            }
            Constraint::NodeKind(kind) => each(Component::NodeKind, &mut |v| {
                let (iri, blank) = (v.kind() == TermKind::Iri, v.kind() == TermKind::BlankNode);
                let literal = v.kind().is_literal();
                match kind {
                    NodeKind::Iri => iri,
                    NodeKind::BlankNode => blank,
                    NodeKind::Literal => literal,
                    NodeKind::BlankNodeOrIri => blank || iri,
                    NodeKind::BlankNodeOrLiteral => blank || literal,
                    NodeKind::IriOrLiteral => iri || literal,
                }
            }),
            Constraint::MinCount(min) => {
                if (values.len() as u64) < *min {
                    self.keep(results, result(Component::MinCount, None));
                }
            }
            Constraint::MaxCount(max) => {
                if values.len() as u64 > *max {
                    self.keep(results, result(Component::MaxCount, None));
                }
            }
            Constraint::Range(bound, limit) => {
                let (component, accepted): (Component, &[Ordering]) = match bound {
                    Bound::MinExclusive => (Component::MinExclusive, &[Ordering::Greater]),
                    Bound::MinInclusive => (
                        Component::MinInclusive,
                        &[Ordering::Greater, Ordering::Equal],
                    ),
                    Bound::MaxExclusive => (Component::MaxExclusive, &[Ordering::Less]),
                    Bound::MaxInclusive => {
                        (Component::MaxInclusive, &[Ordering::Less, Ordering::Equal])
                    }
                };
                // A value that can't be compared with the bound violates it.
                each(component, &mut |v| {
                    self.value(v)
                        .and_then(|value| compare(&value, limit))
                        .is_some_and(|order| accepted.contains(&order))
                });
            }
            Constraint::MinLength(min) => each(Component::MinLength, &mut |v| {
                self.string(v)
                    .is_some_and(|s| s.chars().count() as u64 >= *min)
            }),
            Constraint::MaxLength(max) => each(Component::MaxLength, &mut |v| {
                self.string(v)
                    .is_some_and(|s| s.chars().count() as u64 <= *max)
            }),
            Constraint::Pattern(regex) => each(Component::Pattern, &mut |v| {
                self.stopped() || self.string(v).is_some_and(|s| regex.is_match(&s))
            }),
            Constraint::LanguageIn(ranges) => each(Component::LanguageIn, &mut |v| {
                self.language(v)
                    .is_some_and(|tag| ranges.iter().any(|range| lang_matches(&tag, range)))
            }),
            Constraint::UniqueLang => {
                let mut tags: BTreeMap<String, usize> = BTreeMap::new();
                for &value in values {
                    if let Some(tag) = self.language(value) {
                        *tags.entry(tag).or_default() += 1;
                    }
                }
                for _ in tags.values().filter(|&&count| count > 1) {
                    self.keep(results, result(Component::UniqueLang, None));
                }
            }
            Constraint::Equals(property) => {
                let other = self.graph.objects(focus, *property);
                each(Component::Equals, &mut |v| other.binary_search(&v).is_ok());
                for &value in &other {
                    if !values.contains(&value) {
                        self.keep(results, result(Component::Equals, Some(value)));
                    }
                }
            }
            Constraint::Disjoint(property) => {
                let other = self.graph.objects(focus, *property);
                each(Component::Disjoint, &mut |v| {
                    other.binary_search(&v).is_err()
                });
            }
            Constraint::LessThan(property) | Constraint::LessThanOrEquals(property) => {
                let strict = matches!(constraint, Constraint::LessThan(_));
                let component = if strict {
                    Component::LessThan
                } else {
                    Component::LessThanOrEquals
                };
                let others: Vec<Option<Value>> = self
                    .graph
                    .objects(focus, *property)
                    .into_iter()
                    .map(|other| self.value(other))
                    .collect();
                for &value in values {
                    let left = self.value(value);
                    for right in &others {
                        let order = left
                            .as_ref()
                            .zip(right.as_ref())
                            .and_then(|(l, r)| compare(l, r));
                        let ok = matches!(order, Some(Ordering::Less))
                            || (!strict && matches!(order, Some(Ordering::Equal)));
                        if !ok {
                            self.keep(results, result(component, Some(value)));
                        }
                    }
                }
            }
            Constraint::Nested(_) => unreachable!("nested checks are handled by the shape walk"),
            Constraint::Closed(allowed) => {
                for &value in values {
                    for (predicate, object) in self.graph.edges(value) {
                        if !allowed.contains(&predicate) {
                            self.keep(
                                results,
                                RawResult {
                                    focus,
                                    path: Some(ResultPath::Path(Path::Predicate(predicate))),
                                    value: Some(ResultTerm::Stored(object)),
                                    shape: shape_ref,
                                    component: Component::Closed,
                                    source: None,
                                    messages: None,
                                },
                            );
                        }
                    }
                }
            }
            Constraint::HasValue(expected) => {
                if !values.contains(expected) {
                    self.keep(results, result(Component::HasValue, None));
                }
            }
            Constraint::In(allowed) => each(Component::In, &mut |v| allowed.contains(&v)),
            Constraint::Sparql(check) => self.sparql(shape_ref, focus, values, check, results),
        }
    }

    fn core_result(
        &self,
        shape: ShapeRef,
        focus: TermId,
        component: Component,
        value: Option<TermId>,
    ) -> RawResult {
        RawResult {
            focus,
            path: self.shapes.shapes[shape].path.clone().map(ResultPath::Path),
            value: value.map(ResultTerm::Stored),
            shape,
            component,
            source: None,
            messages: None,
        }
    }

    /// `problem` as this validation takes it. A pattern past the size limit stops one that
    /// answers with a report: it has no verdict to give. A commit gate decides on failures
    /// too: there it is a failure of its constraint.
    fn taken(&self, problem: sparql::Problem) -> sparql::Problem {
        match problem {
            sparql::Problem::Stopped(refused @ QueryEvaluationError::Pattern(_))
                if !self.reports =>
            {
                sparql::Problem::Failed(refused.to_string())
            }
            problem => problem,
        }
    }

    /// A SHACL-SPARQL check for `focus` ([`sparql`]): its results, or a failure, or the
    /// validation's stop.
    fn sparql(
        &self,
        shape_ref: ShapeRef,
        focus: TermId,
        values: &[TermId],
        check: &SparqlCheck,
        results: &mut TaskResults,
    ) {
        let shape = &self.shapes.shapes[shape_ref];
        let (view, data) = self.graph.parts();
        let raw = |value: Option<ResultTerm>,
                   path: Option<ResultPath>,
                   messages: Option<Vec<ResultTerm>>| RawResult {
            focus,
            path,
            value,
            shape: shape_ref,
            component: check.component,
            source: check.source,
            messages,
        };
        let failure = |problem: &str, parameters: &[(nrese_rdf::Variable, TermId)]| {
            // A stop while its parameters are sorted is the validation's.
            let key = || match check.constraint(parameters, self.resources) {
                Ok(parameters) => Some(FailureKey {
                    shape: shape.node,
                    focus,
                    source: check.source,
                    component: check.component,
                    parameters,
                }),
                Err(stop) => {
                    let _ = self.stop.set(stop);
                    None
                }
            };
            let key = match self.keep_failures {
                // Where failures are thrown away, none is made.
                KeptFailures::None => return,
                // The state before's is matched by its key, its text never made.
                KeptFailures::Matching(matches) => {
                    if let Some(key) = key() {
                        matches.matched(&key);
                    }
                    return;
                }
                KeptFailures::All => None,
                KeptFailures::Keyed => match key() {
                    Some(key) => Some(key),
                    None => return,
                },
            };
            let at = self
                .graph
                .decode(focus)
                .map_or_else(String::new, |term| term.to_string());
            let failure = format!("a SPARQL constraint at focus node {at}: {problem}");
            // Charged first, to the failures' own charge, which the report takes over with
            // them.
            let bytes = failure_bytes(&failure) + key.as_ref().map_or(0, key_bytes);
            if charge_to(&self.held_failures, &self.stop, bytes) {
                let mut failures = lock(&self.failures);
                failures.0.push(failure);
                failures.1.extend(key);
            }
        };
        // Each combination of the parameters' values is a constraint of its own (SHACL §6.2),
        // run in turn: a stop between them ends the walk.
        check.each_combination(|parameters| {
            if self.stopped() {
                return ControlFlow::Break(());
            }
            let outcome = sparql::run(
                view,
                data,
                check,
                parameters,
                focus,
                values,
                shape.node,
                self.shapes.graph,
                self.resources,
            );
            match outcome.map_err(|problem| self.taken(problem)) {
                Err(sparql::Problem::Stopped(stop)) => {
                    let _ = self.stop.set(stop);
                    return ControlFlow::Break(());
                }
                Err(sparql::Problem::Failed(error)) => failure(&error, parameters),
                Ok(sparql::Outcome::Failed(failed)) => {
                    // An ASK validator's solution is `$this` and `$value` (SHACL §6.3).
                    for value in failed {
                        let Ok((messages, prepaid)) = self.sparql_messages(
                            check,
                            None,
                            Vec::new(),
                            parameters,
                            focus,
                            Some(value),
                            shape,
                            &mut results.held,
                        ) else {
                            return ControlFlow::Break(());
                        };
                        self.keep_prepaid(
                            results,
                            raw(
                                Some(ResultTerm::Stored(value)),
                                shape.path.clone().map(ResultPath::Path),
                                messages,
                            ),
                            prepaid,
                        );
                    }
                }
                Ok(sparql::Outcome::Solutions(solutions)) => {
                    // Each solution is decoded, made a result (by id) and dropped before the
                    // next: only the kept results, charged, stay. An evaluation error part way
                    // makes the combination a failure with no results, as when it was read whole.
                    let start = results.list.len();
                    for solution in solutions {
                        if self.stopped() {
                            return ControlFlow::Break(());
                        }
                        let solution = match solution.map_err(|error| self.taken(error.into())) {
                            Ok(solution) => solution,
                            Err(sparql::Problem::Stopped(stop)) => {
                                let _ = self.stop.set(stop);
                                return ControlFlow::Break(());
                            }
                            Err(sparql::Problem::Failed(error)) => {
                                results.truncate(start);
                                failure(&error, parameters);
                                break;
                            }
                        };
                        // The solution's terms are moved into the result, not copied; a
                        // `?failure` row's are dropped unread.
                        let found = sparql::found(solution, check);
                        if found.failure {
                            failure("the query reported ?failure", parameters);
                            continue;
                        }
                        // The bound value and path are the result's (SHACL §5.3.2), stored or
                        // computed ([`ResultTerm`]).
                        let value = match found.value {
                            Some(term) => Some(self.result_term(term)),
                            // A node shape's value is its focus node.
                            None => shape.path.is_none().then_some(ResultTerm::Stored(focus)),
                        };
                        let path = found
                            .path
                            .map(|path| self.result_path(path))
                            .or_else(|| shape.path.clone().map(ResultPath::Path));
                        let Ok((messages, prepaid)) = self.sparql_messages(
                            check,
                            found.message,
                            found.bindings,
                            parameters,
                            focus,
                            None,
                            shape,
                            &mut results.held,
                        ) else {
                            return ControlFlow::Break(());
                        };
                        self.keep_prepaid(results, raw(value, path, messages), prepaid);
                    }
                }
            }
            ControlFlow::Continue(())
        });
    }

    /// A SHACL-SPARQL result's messages (SHACL §5.3.2, "executed from top to bottom, so that
    /// the first bound value will be used"): `bound`, the solution's `?message`; else
    /// `check`'s `sh:message`s, each template filled in from the solution's `bindings`, then
    /// the `parameters`, `$this` (the `focus`) and, for an ASK validator, `$value`; else the
    /// shape's (§2.1.5).
    ///
    /// In one form for one set of messages, so that results compare by the messages in
    /// effect ([`RawResult`]'s order, the changes' comparisons): sorted, each once, and None
    /// where they are the `shape`'s (whose ids are sorted and distinct, as every node's values
    /// are). A filled-in text is charged to `held` before it is made, and its dictionary
    /// lookup before that runs ([`Validator::result_message`]); the charge of the texts the
    /// messages keep is returned with them, for [`Validator::keep_prepaid`] to carry into the
    /// result's. A refusal is the validation's stop: `Err`, with what was made dropped and its
    /// charge returned.
    #[expect(
        clippy::too_many_arguments,
        reason = "one result's message sources: the check, the solution's message and bindings, the pre-bound terms, the shape's messages and the task's charge"
    )]
    fn sparql_messages(
        &self,
        check: &SparqlCheck,
        bound: Option<nrese_rdf::Literal>,
        mut bindings: Vec<(String, Term)>,
        parameters: &[(nrese_rdf::Variable, TermId)],
        focus: TermId,
        value: Option<TermId>,
        shape: &Shape,
        held: &mut Reservation,
    ) -> Result<(Option<Vec<ResultTerm>>, usize), ()> {
        let canonical = |mut messages: Vec<ResultTerm>| {
            messages.sort();
            messages.dedup();
            let the_shape_s = messages
                .iter()
                .map(|message| match message {
                    ResultTerm::Stored(id) => Some(*id),
                    ResultTerm::Computed(_) => None,
                })
                .eq(shape.messages.iter().copied().map(Some));
            (!the_shape_s).then_some(messages)
        };
        if let Some(message) = bound {
            return match self.result_message(message, held) {
                Ok(message) => Ok((canonical(vec![message]), 0)),
                Err(refused) => {
                    let _ = self.stop.set(QueryEvaluationError::MemoryLimit(refused));
                    Err(())
                }
            };
        }
        if check.messages.is_empty() {
            return Ok((None, 0));
        }
        if check
            .messages
            .iter()
            .any(|message| message.template.is_some())
        {
            let pre_bound = parameters
                .iter()
                .map(|(variable, id)| (variable.as_str(), *id))
                .chain([(sparql::THIS, focus)])
                .chain(value.map(|value| (sparql::VALUE, value)));
            for (name, id) in pre_bound {
                if let Some(term) = self.graph.decode(id) {
                    bindings.push((name.to_owned(), term));
                }
            }
        }
        let value_of = |name: &str| {
            bindings
                .iter()
                .find(|(bound, _)| bound == name)
                .map(|(_, term)| term)
        };
        let mut messages = Vec::with_capacity(check.messages.len());
        // What the computed texts kept in `messages` hold, charged: the result's charge.
        let mut prepaid = 0;
        for message in &check.messages {
            let Some(template) = &message.template else {
                messages.push(ResultTerm::Stored(message.id));
                continue;
            };
            // The text and the tag or datatype the filled literal copies.
            let len = template.filled_len(&value_of) + template.tag_len();
            let made = match held.charge(len) {
                Ok(()) => {
                    let made = self.result_message(template.fill(&value_of), held);
                    // A stored message, or a refusal, has dropped the text.
                    if !matches!(made, Ok(ResultTerm::Computed(_))) {
                        held.release(len);
                    }
                    made
                }
                Err(refused) => Err(refused),
            };
            match made {
                Ok(made) => {
                    if matches!(made, ResultTerm::Computed(_)) {
                        prepaid += len;
                    }
                    messages.push(made);
                }
                Err(refused) => {
                    // What was made is dropped before its charge is returned.
                    drop(messages);
                    held.release(prepaid);
                    let _ = self.stop.set(QueryEvaluationError::MemoryLimit(refused));
                    return Err(());
                }
            }
        }
        Ok((canonical(messages), prepaid))
    }

    /// A filled-in message as a result holds it ([`Validator::result_term`] of a literal,
    /// which holds no blank node): its id where the frontier (else this view) knows it, else
    /// owned. What the lookup allocates is charged to `held` first and returned after it.
    fn result_message(
        &self,
        message: nrese_rdf::Literal,
        held: &mut Reservation,
    ) -> Result<ResultTerm, nrese_exec::BudgetExceeded> {
        let term = Term::Literal(message);
        let mut scratch = 0;
        let id = match self.frontier {
            Some(frontier) => {
                let bound = crate::graph::literal_lookup_bound(&term);
                held.charge(bound)?;
                scratch = bound;
                frontier(&term)
            }
            None => self.graph.lookup_literal_charged(&term, |bytes| {
                held.charge(bytes)?;
                scratch = bytes;
                Ok::<(), nrese_exec::BudgetExceeded>(())
            })?,
        };
        held.release(scratch);
        Ok(match id {
            Some(id) => ResultTerm::Stored(id),
            None => ResultTerm::Computed(Box::new(Computed { term, key: None })),
        })
    }
}

/// `class` and everything below it through `rdfs:subClassOf`.
fn subclasses<V: ReadView>(
    graph: &GraphView<'_, V>,
    sub_class_of: Option<TermId>,
    class: TermId,
) -> BTreeSet<TermId> {
    let mut all = BTreeSet::from([class]);
    let Some(sub_class_of) = sub_class_of else {
        return all;
    };
    let mut frontier = vec![class];
    while let Some(class) = frontier.pop() {
        for subclass in graph.subjects(sub_class_of, class) {
            if all.insert(subclass) {
                frontier.push(subclass);
            }
        }
    }
    all
}
#[cfg(test)]
mod tests;
