//! The QL rewriting of a query's basic graph patterns (docs/design/ql-rewriting.md):
//! which of their variables are existential, each pattern as a conjunctive query for
//! `nrese_owl::ql`, and its rewriting back as algebra.
//!
//! Where it applies: patterns reached through joins, `OPTIONAL`, `UNION`, filters, `BIND`,
//! projections, `DISTINCT`, slices, ordering, grouping and `LATERAL`, inside `EXISTS` and
//! `NOT EXISTS`, on `MINUS`'s right side, and in `GRAPH` naming the default graph under
//! another store's name (`compat`). Not inside `GRAPH` over a named graph, which holds its
//! asserted statements only (the inferences are the default graph's), nor `SERVICE`.
//!
//! A pattern under a negation (`NOT EXISTS`, `MINUS`'s right side, `EXISTS` where its truth
//! value can be turned either way) is read as a set, its variables bound outside as answer
//! variables, the others existential. There an answer it misses can make an answer of the
//! query wrong: its incompleteness makes the query's answers `unsound`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use nrese_engine::{GraphSelector, QuadPattern, ReadModel, Snapshot, TermId};
use nrese_owl::ObjProp;
use nrese_owl::diagnostics::reserved_vocabulary;
use nrese_owl::ql::{
    Atom, Basic, Branch, Budget, Cq, Limits, Outcome, Part, Probe, QTerm, Tbox, rewrite_with,
};
use nrese_rdf::{BlankNode, Literal, NamedNode, Term, Variable, vocab::rdf};
use nrese_sparql_syntax::algebra::{Expression, Function, GraphPattern};
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::{Node, NodeMut};

use crate::GraphAccess;
use crate::ql::QlReport;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// The variables the context of a pattern reads: all of them, or these.
#[derive(Clone)]
enum Needed {
    All,
    Only(HashSet<Variable>),
}

impl Needed {
    fn contains(&self, v: &Variable) -> bool {
        match self {
            Self::All => true,
            Self::Only(set) => set.contains(v),
        }
    }

    fn with(&self, more: impl IntoIterator<Item = Variable>) -> Self {
        match self {
            Self::All => Self::All,
            Self::Only(set) => {
                let mut set = set.clone();
                set.extend(more);
                Self::Only(set)
            }
        }
    }
}

/// Where an `EXISTS` stands: under no negation, under one, or where its truth value can go
/// either way (a comparison, `IF`'s condition, a function's argument, a bound value).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Polarity {
    Positive,
    Negative,
    Both,
}

impl Polarity {
    fn not(self) -> Self {
        match self {
            Self::Positive => Self::Negative,
            Self::Negative => Self::Positive,
            Self::Both => Self::Both,
        }
    }
}

/// The solutions an expression is evaluated on: the variables they may bind, and those
/// some of them leave unbound.
struct Outer {
    bound: HashSet<Variable>,
    maybe: HashSet<Variable>,
}

impl Outer {
    /// The solutions of `patterns` joined.
    fn of(patterns: &[&GraphPattern], open: &HashSet<TriplePattern>) -> Self {
        let mut bound = HashSet::new();
        let mut certain = HashSet::new();
        for pattern in patterns {
            pattern.on_in_scope_variable(|v| {
                bound.insert(v.clone());
            });
            certain.extend(super::pushdown::certain(&as_bound(pattern, open)));
        }
        let maybe = bound.difference(&certain).cloned().collect();
        Self { bound, maybe }
    }
}

/// `pattern` with each search it holds as what it binds in every row: nothing for sure where it is
/// `open` ([`opened`]).
fn as_bound<'a>(pattern: &'a GraphPattern, open: &HashSet<TriplePattern>) -> Cow<'a, GraphPattern> {
    let searches = pattern.find_local(|n| match n {
        Node::Pattern(GraphPattern::Bgp { patterns }) => (patterns.iter())
            .any(|t| !plain(t) || open.contains(t))
            .then_some(()),
        _ => None,
    });
    if searches.is_none() {
        return Cow::Borrowed(pattern);
    }
    let mut copy = pattern.clone();
    let mut stack = vec![NodeMut::Pattern(&mut copy)];
    while let Some(node) = stack.pop() {
        if let NodeMut::Pattern(p) = node {
            if let GraphPattern::Bgp { patterns } = p {
                let (own, bound) = super::search::taken(patterns);
                let settled = !patterns.iter().any(|t| open.contains(t));
                let mut kept = (patterns.iter().zip(own))
                    .map(|(t, own)| !own && !open.contains(t))
                    .collect::<Vec<_>>()
                    .into_iter();
                patterns.retain(|_| kept.next() == Some(true));
                let nil = rdf::NIL.into_owned();
                let binds = |v: Variable| TriplePattern::new(v.clone(), nil.clone(), v);
                patterns.extend(bound.into_iter().filter(|_| settled).map(binds));
            }
            stack.extend(p.children_mut());
        }
    }
    Cow::Owned(copy)
}

/// Every variable `pattern` mentions.
fn mentioned(pattern: &GraphPattern) -> Vec<Variable> {
    let mut out = Vec::new();
    pattern.on_used_variable(&mut |v| out.push(v.clone()));
    out
}

fn used(expression: &Expression) -> Vec<Variable> {
    let mut out = Vec::new();
    expression.on_used_variable(&mut |v| out.push(v.clone()));
    out
}

/// What a rewriting may ask the data (design §3): the store's rewriting, for its cache,
/// and the options of the query, to read what it reads.
pub(crate) struct DataCheck<'a> {
    pub ql: &'a crate::ql::QlRewriting,
    pub options: crate::QueryOptions,
}

/// The query pattern rewritten. `all_needed`: the query returns every variable it binds
/// (SELECT's projection is in the pattern; CONSTRUCT and DESCRIBE read what they read);
/// `set`: its answer is a set (ASK, CONSTRUCT, DESCRIBE); `access`: the graphs `tbox` was
/// read from (`None`: every graph); `stop`: the request's, which long reads poll.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rewrite_query(
    pattern: &GraphPattern,
    tbox: &Tbox,
    snapshot: &Snapshot,
    limits: &Limits,
    needed: Option<Vec<Variable>>,
    set: bool,
    data: Option<&DataCheck<'_>>,
    access: Option<&GraphAccess>,
    stop: Option<&crate::Resources>,
) -> (GraphPattern, QlReport) {
    let mut rewriter = Rewriter {
        tbox,
        snapshot,
        limits,
        budget: Budget::new(limits.query_work),
        data,
        access,
        stop,
        unseen: std::cell::RefCell::new(Vec::new()),
        named: HashSet::new(),
        open: opened(pattern),
        report: QlReport::default(),
    };
    let needed = match needed {
        None => Needed::All,
        Some(vars) => Needed::Only(vars.into_iter().collect()),
    };
    // A blank node another node mentions is the variable it stands for, everywhere: only one
    // confined to its basic graph pattern, once [`gathered`], is existential (design §2).
    let (shared, lowered) = shared_blanks(pattern, &rewriter.open);
    let converted;
    let pattern = if shared.is_empty() && lowered.is_empty() {
        pattern
    } else {
        let mut copy = pattern.clone();
        rewriter.named = shared.iter().map(internal::blank_variable).collect();
        let both = shared.union(&lowered).cloned().collect();
        as_variables(&mut copy, &both, &rewriter.open);
        converted = copy;
        &converted
    };
    let out = rewriter.walk(pattern, &needed, set);
    (out, rewriter.report)
}

/// `pattern` as the rewriting reads it where patterns of one group share a blank node (`None` if
/// none do): a label on both sides of a path, a `VALUES` or a `BIND` is one existential (SPARQL
/// 1.1 Query's erratum query-17: a label may be reused across property paths), so the triples
/// connected with it are brought into one basic graph pattern, one conjunctive query.
pub(crate) fn gathered(pattern: &GraphPattern) -> Option<GraphPattern> {
    let open = &opened(pattern);
    let labels: HashSet<Variable> = (shared_blanks(pattern, open).0.iter())
        .map(internal::blank_variable)
        .collect();
    if labels.is_empty() {
        return None;
    }
    let mut copy = pattern.clone();
    let mut stack = vec![NodeMut::Pattern(&mut copy)];
    while let Some(node) = stack.pop() {
        match node {
            NodeMut::Pattern(p) if !entered(p) => {}
            // An aggregate's `EXISTS` isn't read.
            NodeMut::Pattern(GraphPattern::Group { inner, .. }) => {
                stack.push(NodeMut::Pattern(inner));
            }
            NodeMut::Pattern(p) => {
                if let GraphPattern::Join { inputs } = p {
                    drop_loops(inputs, open);
                    across_bind(inputs, &labels, open);
                    gather(inputs, &labels, open);
                    *p = GraphPattern::join_all(std::mem::take(inputs));
                }
                stack.extend(p.children_mut());
            }
            NodeMut::Expression(e) => stack.extend(e.children_mut()),
        }
    }
    Some(copy)
}

/// Whether the rewriting reads what `pattern` holds: not a `SERVICE`'s, nor a named graph's.
/// Another store's name for the default graph is read as the default graph is.
fn entered(pattern: &GraphPattern) -> bool {
    match pattern {
        GraphPattern::Service { .. } => false,
        GraphPattern::Graph { name, .. } => matches!(name, NamedNodePattern::NamedNode(name)
            if crate::compat::names_default_graph(name.as_str())),
        _ => true,
    }
}

/// Leaves out each path from a blank node to itself that may take no step, where a triple of
/// the group holds the node: it pairs every node of the graph with itself, once (SPARQL 1.1
/// §18.4, `*` and `?`; an alternative may count twice).
fn drop_loops(inputs: &mut Vec<GraphPattern>, open: &HashSet<TriplePattern>) {
    use nrese_sparql_syntax::algebra::PropertyPathExpression::{ZeroOrMore, ZeroOrOne};
    let mut held: Vec<TermPattern> = Vec::new();
    let mut stack: Vec<&GraphPattern> = inputs.iter().collect();
    while let Some(p) = stack.pop() {
        match p {
            GraphPattern::Bgp { patterns } => held.extend(
                (parted(patterns.clone(), open).1.into_iter()).flat_map(|t| [t.subject, t.object]),
            ),
            GraphPattern::Extend { inner, .. } => stack.push(inner),
            GraphPattern::Join { inputs } => stack.extend(inputs),
            _ => {}
        }
    }
    inputs.retain(|p| {
        !matches!(p, GraphPattern::Path {
            subject: subject @ TermPattern::BlankNode(_),
            path: ZeroOrMore(_) | ZeroOrOne(_),
            object,
        } if subject == object && held.contains(subject))
    });
}

/// Brings the triples connected with a label on both sides of the group's `BIND`s to one side:
/// those after them before, unless they name a variable the `BIND`s bind or may read unbound;
/// else those before them after, unless the `BIND`s read a variable of theirs. Not across an
/// expression that draws, which has a value for each solution before it.
fn across_bind(
    inputs: &mut Vec<GraphPattern>,
    labels: &HashSet<Variable>,
    open: &HashSet<TriplePattern>,
) {
    let [GraphPattern::Extend { inner, bindings }, after @ ..] = &mut inputs[..] else {
        return;
    };
    let within = |p: &GraphPattern| {
        let mut found = HashSet::new();
        p.find_local(|n| {
            if let Node::Pattern(GraphPattern::Bgp { patterns }) = n {
                found.extend(patterns.iter().flat_map(touched));
            }
            None::<()>
        });
        found
    };
    let (before, later) = (within(inner), after.iter().flat_map(within).collect());
    let both: HashSet<Variable> = (before.intersection(&later))
        .filter(|v| labels.contains(v))
        .cloned()
        .collect();
    let draws = |e: &Expression| e.find(&mut super::pushdown::draw);
    if both.is_empty() || bindings.iter().any(|(_, e)| draws(e)) {
        return;
    }
    let certain = super::pushdown::certain(&as_bound(inner, open));
    let mut late: HashSet<Variable> = bindings.iter().map(|(v, _)| v.clone()).collect();
    late.extend(bindings.iter().flat_map(|(_, e)| used(e)));
    late.retain(|v| !certain.contains(v));
    let after = after.iter_mut().map(|p| (p, late.clone())).collect();
    if let Some(mut up) = taken(after, &both, open) {
        up.insert(0, std::mem::take(&mut **inner));
        **inner = GraphPattern::join_all(up);
        return;
    }
    // The patterns inside, each with what the `BIND`s around it read.
    let (mut inside, mut stack) = (Vec::new(), vec![(&mut inputs[0], HashSet::new())]);
    while let Some((p, mut read)) = stack.pop() {
        match p {
            GraphPattern::Join { inputs } => {
                stack.extend(inputs.iter_mut().map(|p| (p, read.clone())));
            }
            GraphPattern::Extend { inner, bindings } => {
                if !bindings.iter().any(|(_, e)| draws(e)) {
                    read.extend(bindings.iter().flat_map(|(_, e)| used(e)));
                    stack.push((&mut **inner, read));
                }
            }
            p => inside.push((p, read)),
        }
    }
    let down = taken(inside, &both, open);
    inputs.extend(down.into_iter().flatten());
}

/// The triples of each basic graph pattern of `inputs` that are connected with `labels`, taken
/// out as patterns of their own; `None`, and nothing taken, if one names a variable its pattern
/// comes with.
fn taken(
    mut inputs: Vec<(&mut GraphPattern, HashSet<Variable>)>,
    labels: &HashSet<Variable>,
    open: &HashSet<TriplePattern>,
) -> Option<Vec<GraphPattern>> {
    let mut parts = Vec::new();
    for (i, (input, not)) in inputs.iter().enumerate() {
        let GraphPattern::Bgp { patterns } = &**input else {
            continue;
        };
        let (mut stay, mut left) = parted(patterns.clone(), open);
        let (mut reached, mut out) = (labels.clone(), Vec::new());
        loop {
            let near = |t: &TriplePattern| touched(t).iter().any(|v| reached.contains(v));
            let (now, far): (Vec<_>, Vec<_>) = left.into_iter().partition(near);
            left = far;
            if now.is_empty() {
                break;
            }
            reached.extend(now.iter().flat_map(touched));
            out.extend(now);
        }
        if out.iter().flat_map(touched).any(|v| not.contains(&v)) {
            return None;
        }
        stay.extend(left);
        parts.push((i, stay, out));
    }
    let take = |(i, stay, out): (usize, _, _)| {
        *inputs[i].0 = GraphPattern::Bgp { patterns: stay };
        GraphPattern::Bgp { patterns: out }
    };
    Some(parts.into_iter().map(take).collect())
}

/// The triples of a group's `inputs` that are connected with one of `labels` made one basic
/// graph pattern, after the input the first of them stands in: none enters a pattern whose
/// search could take it. Triples no variable connects with it stay where they are: no cross
/// product is added. A variable that two inputs mention as written isn't existential in the
/// pattern it is moved to: [`written`] keeps it mentioned beside it.
fn gather(
    inputs: &mut Vec<GraphPattern>,
    labels: &HashSet<Variable>,
    open: &HashSet<TriplePattern>,
) {
    let (mut seen, mut twice) = (HashSet::new(), HashSet::new());
    for input in inputs.iter() {
        let mentions: HashSet<Variable> = mentioned(input).into_iter().collect();
        twice.extend(mentions.into_iter().filter(|v| !seen.insert(v.clone())));
    }
    let (mut triples, mut keys) = (Vec::new(), Vec::new());
    for (i, input) in inputs.iter_mut().enumerate() {
        if let GraphPattern::Bgp { patterns } = input {
            let (stay, may_move) = parted(std::mem::take(patterns), open);
            *patterns = stay;
            for t in may_move {
                // A variable connects within its own pattern, a label across them.
                let of = |v: &Variable| if labels.contains(v) { 0 } else { i + 1 };
                keys.push(touched(&t).into_iter().map(|v| (of(&v), v)).collect());
                triples.push((i, t));
            }
        }
    }
    let roots = crate::plan::components(keys.iter().map(|key: &Vec<_>| &key[..]));
    let homes: Vec<usize> = roots.iter().map(|&r| triples[r].0).collect();
    let moves: HashSet<usize> = (roots.iter().zip(&homes).zip(&triples))
        .filter(|((_, home), (i, _))| *home != i)
        .map(|((root, _), _)| *root)
        .collect();
    let mut one: std::collections::BTreeMap<usize, Vec<TriplePattern>> = Default::default();
    for ((i, t), root) in triples.into_iter().zip(roots) {
        match &mut inputs[i] {
            GraphPattern::Bgp { patterns } if !moves.contains(&root) => patterns.push(t),
            _ => one.entry(root).or_default().push(t),
        }
    }
    if !one.is_empty() {
        inputs.push(written(twice));
    }
    for (root, patterns) in one.into_iter().rev() {
        inputs.insert(homes[root] + 1, GraphPattern::Bgp { patterns });
    }
}

/// One solution that binds nothing and mentions `variables`: a join's identity, which
/// [`Rewriter::walk`] leaves out.
fn written(variables: impl IntoIterator<Item = Variable>) -> GraphPattern {
    let mark = std::iter::once(internal::variable("written", 0));
    let variables: Vec<Variable> = mark.chain(variables).collect();
    GraphPattern::Values {
        bindings: vec![vec![None; variables.len()]],
        variables,
    }
}

fn is_written(pattern: &GraphPattern) -> bool {
    matches!(pattern, GraphPattern::Values { variables, .. }
        if variables.first() == Some(&internal::variable("written", 0)))
}

/// Whether `t` is no statement in a search's vocabulary.
fn plain(t: &TriplePattern) -> bool {
    !matches!(&t.predicate, NamedNodePattern::NamedNode(p)
        if super::search::names_search(p.as_str()))
}

/// The triples of `pattern` that may be a search's or not by what a `LATERAL` or an `EXISTS` puts in
/// for variables after the rewriting: those of a search's vocabulary and of lists, in a basic graph
/// pattern where one of them names such a variable. An `EXISTS` that evaluation joins gets none.
///
/// Known by its text, a triple is open wherever the query writes it, and an open option may be any
/// search's: the rewriting doesn't keep it from one that a merge gives the same subject.
fn opened(pattern: &GraphPattern) -> HashSet<TriplePattern> {
    let mut open = HashSet::new();
    let mut stack = vec![(Node::Pattern(pattern), HashSet::new(), Vec::new())];
    while let Some((node, mut given, around)) = stack.pop() {
        match node {
            Node::Pattern(GraphPattern::Bgp { patterns }) => {
                let search = |t: &TriplePattern| match &t.predicate {
                    NamedNodePattern::Variable(v) => given.contains(v),
                    NamedNodePattern::NamedNode(_) => !plain(t),
                };
                let cell = |t: &TriplePattern| {
                    matches!(&t.predicate, NamedNodePattern::NamedNode(p)
                        if [rdf::FIRST, rdf::REST].contains(&p.as_ref()))
                };
                let theirs: Vec<_> = patterns.iter().filter(|t| search(t) || cell(t)).collect();
                let named = |t: &&TriplePattern| touched(t).iter().any(|v| given.contains(v));
                if patterns.iter().any(search) && theirs.iter().any(named) {
                    open.extend(theirs.into_iter().cloned());
                }
            }
            Node::Pattern(GraphPattern::Lateral { left, right }) => {
                stack.push((Node::Pattern(left), given.clone(), Vec::new()));
                given.extend(mentioned(left));
                stack.push((Node::Pattern(right), given, Vec::new()));
            }
            Node::Pattern(p) => {
                let mut around = Vec::new();
                p.on_in_scope_variable(|v| around.push(v.clone()));
                p.each_child(|child| stack.push((child, given.clone(), around.clone())));
            }
            Node::Expression(Expression::Exists(p)) => {
                if !super::exists::correlation_safe(p, &around) {
                    given.extend(around);
                }
                stack.push((Node::Pattern(p), given, Vec::new()));
            }
            Node::Expression(e) => {
                e.each_child(|child| stack.push((child, given.clone(), around.clone())));
            }
        }
    }
    open
}

/// Which of `patterns`' triples are free: no search takes them ([`super::search::taken`]), nor
/// could one, as `open` says ([`opened`]). A call without its word or list isn't either, which it
/// could meet in another pattern, nor an option beside a search. Only a free triple may stand in
/// another pattern of its group, and may have its blank nodes written as variables.
fn free(patterns: &[TriplePattern], open: &HashSet<TriplePattern>) -> Vec<bool> {
    let own = super::search::taken(patterns).0;
    let none = !own.contains(&true);
    let call = |t: &TriplePattern| {
        matches!(&t.predicate, NamedNodePattern::NamedNode(p)
            if super::search::names_call(p.as_str()))
    };
    let free = (patterns.iter().zip(own))
        .map(|(t, own)| !own && (plain(t) || none && !call(t)) && !open.contains(t));
    free.collect()
}

/// The ends of `patterns`' triples that take part in its joins, each with whether its triple is
/// [`free`]: of what a search takes for certain only what it binds, no node of a list, nor a slot it
/// leaves unbound.
fn ends<'a>(
    patterns: &'a [TriplePattern],
    open: &HashSet<TriplePattern>,
) -> Vec<(bool, &'a TermPattern)> {
    let (own, bound) = super::search::taken(patterns);
    let binds = |end: &TermPattern| match end {
        TermPattern::BlankNode(b) => bound.contains(&internal::blank_variable(b)),
        _ => true,
    };
    (patterns.iter().zip(own).zip(free(patterns, open)))
        .map(|((t, own), free)| (t, own && !open.contains(t), free))
        .flat_map(|(t, own, free)| [&t.subject, &t.object].map(|end| (own, free, end)))
        .filter(|(own, _, end)| !own || binds(end))
        .map(|(_, free, end)| (free, end))
        .collect()
}

/// The triples of a pattern that stay in it, and the free ones, which may move.
fn parted(
    patterns: Vec<TriplePattern>,
    open: &HashSet<TriplePattern>,
) -> (Vec<TriplePattern>, Vec<TriplePattern>) {
    let mut free = free(&patterns, open).into_iter();
    patterns
        .into_iter()
        .partition(|_| free.next() != Some(true))
}

/// The variables of `t`, its blank nodes as the ones they stand for.
fn touched(t: &TriplePattern) -> Vec<Variable> {
    let mut blanks = Vec::new();
    blank_nodes(&t.subject, &mut blanks);
    blank_nodes(&t.object, &mut blanks);
    let mut out: Vec<Variable> = blanks.iter().map(internal::blank_variable).collect();
    let patterns = vec![t.clone()];
    out.extend(mentioned(&GraphPattern::Bgp { patterns }));
    out
}

/// The blank nodes of `pattern` that a node other than their own mentions: a second basic
/// graph pattern or path; and those any node mentions by the variable a blank node stands for
/// (as the triple-term lowering writes it). A `SERVICE` pattern is its endpoint's.
fn shared_blanks(
    pattern: &GraphPattern,
    open: &HashSet<TriplePattern>,
) -> (HashSet<BlankNode>, HashSet<BlankNode>) {
    let mut first: HashMap<BlankNode, usize> = HashMap::new();
    let mut shared = HashSet::new();
    let mut node = 0;
    pattern.find_local(|n| {
        let terms: Vec<&TermPattern> = match n {
            Node::Pattern(GraphPattern::Bgp { patterns }) => ends(patterns, open)
                .into_iter()
                .map(|(_, end)| end)
                .collect(),
            Node::Pattern(GraphPattern::Path {
                subject, object, ..
            }) => vec![subject, object],
            _ => return None::<()>,
        };
        node += 1;
        let mut blanks = Vec::new();
        terms.into_iter().for_each(|t| blank_nodes(t, &mut blanks));
        for b in blanks {
            if *first.entry(b.clone()).or_insert(node) != node {
                shared.insert(b);
            }
        }
        None
    });
    if first.is_empty() {
        return Default::default();
    }
    let mut variables = HashSet::new();
    pattern.on_used_variable(&mut |v| {
        variables.insert(v.clone());
    });
    let lowered = (first.into_keys())
        .filter(|b| variables.contains(&internal::blank_variable(b)))
        .collect();
    (shared, lowered)
}

fn blank_nodes(term: &TermPattern, out: &mut Vec<BlankNode>) {
    match term {
        TermPattern::BlankNode(b) => out.push(b.clone()),
        TermPattern::Triple(t) => {
            blank_nodes(&t.subject, out);
            blank_nodes(&t.object, out);
        }
        _ => {}
    }
}

/// Each of `shared` in `pattern`, outside `SERVICE`, written as its variable.
fn as_variables(
    pattern: &mut GraphPattern,
    shared: &HashSet<BlankNode>,
    open: &HashSet<TriplePattern>,
) {
    fn term(t: &mut TermPattern, shared: &HashSet<BlankNode>) {
        match t {
            TermPattern::BlankNode(b) if shared.contains(b) => {
                *t = internal::blank_variable(b).into();
            }
            TermPattern::Triple(inner) => {
                term(&mut inner.subject, shared);
                term(&mut inner.object, shared);
            }
            _ => {}
        }
    }
    let mut stack = vec![NodeMut::Pattern(pattern)];
    while let Some(node) = stack.pop() {
        match node {
            NodeMut::Pattern(GraphPattern::Service { .. }) => {}
            NodeMut::Pattern(p) => {
                match p {
                    GraphPattern::Bgp { patterns } => {
                        // A search tells a blank node from a variable: its triples stay.
                        let free = free(patterns, open);
                        for (t, _) in patterns.iter_mut().zip(free).filter(|(_, free)| *free) {
                            term(&mut t.subject, shared);
                            term(&mut t.object, shared);
                        }
                    }
                    GraphPattern::Path {
                        subject, object, ..
                    } => {
                        term(subject, shared);
                        term(object, shared);
                    }
                    _ => {}
                }
                stack.extend(p.children_mut());
            }
            NodeMut::Expression(e) => stack.extend(e.children_mut()),
        }
    }
}

struct Rewriter<'a> {
    tbox: &'a Tbox,
    snapshot: &'a Snapshot,
    limits: &'a Limits,
    /// The steps the query's patterns have left together.
    budget: Budget,
    data: Option<&'a DataCheck<'a>>,
    /// The graphs the reader's schema was read from (`None`: every graph): where a query
    /// predicate occurs for it ([`Self::occurs`]).
    access: Option<&'a GraphAccess>,
    stop: Option<&'a crate::Resources>,
    /// Constants the query names that the store has no id for (an IRI no statement has):
    /// still individuals and classes the axioms speak of (`⊤ ⊑ A` makes `:zzz` an `A`).
    /// The `k`-th has the id `UNSEEN - k`, which no [`TermId`] has (tag 15 is no kind:
    /// `an_unseen_constants_id_is_no_term_id`).
    unseen: std::cell::RefCell<Vec<Term>>,
    /// The blank nodes that a path, or a pattern [`gathered`] can't reach, still shares: they
    /// match stored terms only.
    named: HashSet<Variable>,
    /// What values from outside can make a search's, or no search's ([`opened`]).
    open: HashSet<TriplePattern>,
    report: QlReport,
}

/// The first id of a constant the store hasn't seen ([`Rewriter::unseen`]).
const UNSEEN: u64 = u64::MAX;

/// The term an id stands for: one of `unseen` ([`Rewriter::unseen`]), or the store's.
fn decode(unseen: &std::cell::RefCell<Vec<Term>>, snapshot: &Snapshot, id: u64) -> Option<Term> {
    let unseen = unseen.borrow();
    match usize::try_from(UNSEEN - id) {
        Ok(k) if k < unseen.len() => Some(unseen[k].clone()),
        _ => snapshot.decode(TermId::from_raw(id)),
    }
}

impl Rewriter<'_> {
    fn walk(&mut self, pattern: &GraphPattern, needed: &Needed, set: bool) -> GraphPattern {
        use GraphPattern as P;
        let boxed = |p: GraphPattern| Box::new(p);
        // What the rewriting doesn't enter here may miss answers (design §7).
        if !self.named.is_empty()
            && matches!(pattern, P::Bgp { .. } | P::Path { .. })
            && mentioned(pattern).iter().any(|v| self.named.contains(v))
        {
            self.report.completeness.incomplete(
                "ql",
                "a blank node that a property path or a second basic graph pattern shares must \
                 match a stored term: matches that need an anonymous individual may be missing"
                    .to_owned(),
            );
        }
        match pattern {
            P::Service { .. } => self.unread(Node::Pattern(pattern), "SERVICE"),
            P::Path { .. } => self.unread(Node::Pattern(pattern), "a property path"),
            P::Group { aggregates, .. } => {
                for (_, aggregate) in aggregates {
                    if let nrese_sparql_syntax::algebra::AggregateExpression::FunctionCall {
                        expr,
                        ..
                    } = aggregate
                    {
                        self.unread(Node::Expression(expr), "an aggregate's EXISTS");
                    }
                }
            }
            _ => {}
        }
        match pattern {
            // A shared label is needed: the mention may be a search's blank node.
            P::Bgp { patterns } => {
                let needed = &needed.with(self.named.iter().cloned());
                self.bgp(patterns, needed, set)
            }
            // Each input needs what the others mention.
            P::Join { inputs } => {
                let mentions: Vec<Vec<Variable>> = inputs.iter().map(mentioned).collect();
                let one = inputs.iter().filter(|input| !is_written(input)).count() == 1;
                let join = P::Join {
                    inputs: inputs
                        .iter()
                        .enumerate()
                        .filter(|(_, input)| !is_written(input))
                        .map(|(i, input)| {
                            let others = mentions
                                .iter()
                                .enumerate()
                                .filter(|&(j, _)| j != i)
                                .flat_map(|(_, m)| m.iter().cloned());
                            self.walk(input, &needed.with(others), set)
                        })
                        .collect(),
                };
                if one { P::join_all(vec![join]) } else { join }
            }
            P::LeftJoin {
                left,
                right,
                expression,
            } => {
                let condition: Vec<Variable> = expression.iter().flat_map(used).collect();
                let outer = Outer::of(&[left, right], &self.open);
                P::LeftJoin {
                    expression: expression
                        .as_ref()
                        .map(|e| self.expression(e, &outer, Polarity::Positive)),
                    left: boxed(self.walk(
                        left,
                        &needed.with(mentioned(right)).with(condition.clone()),
                        set,
                    )),
                    right: boxed(self.walk(
                        right,
                        &needed.with(mentioned(left)).with(condition),
                        set,
                    )),
                }
            }
            P::Lateral { left, right } => P::Lateral {
                left: boxed(self.walk(left, &needed.with(mentioned(right)), set)),
                right: boxed(self.walk(right, &needed.with(mentioned(left)), set)),
            },
            P::Filter { expr, inner } => P::Filter {
                expr: self.expression(expr, &Outer::of(&[inner], &self.open), Polarity::Positive),
                inner: boxed(self.walk(inner, &needed.with(used(expr)), set)),
            },
            P::Union { inputs } => P::Union {
                inputs: inputs
                    .iter()
                    .map(|input| self.walk(input, needed, set))
                    .collect(),
            },
            P::Extend { inner, bindings } => P::Extend {
                bindings: bindings
                    .iter()
                    .map(|(variable, expression)| {
                        let outer = Outer::of(&[inner], &self.open);
                        let expression = self.expression(expression, &outer, Polarity::Both);
                        (variable.clone(), expression)
                    })
                    .collect(),
                inner: boxed(self.walk(
                    inner,
                    &needed.with(bindings.iter().flat_map(|(_, e)| used(e))),
                    set,
                )),
            },
            P::Minus { left, right } => {
                // The right side removes what it is compatible with: read as a set, the
                // variables it shares with the left as answer variables.
                let on_left = mentioned(left);
                let shared: HashSet<Variable> = mentioned(right)
                    .into_iter()
                    .filter(|v| on_left.contains(v))
                    .collect();
                let rewritten = self.negated(Polarity::Negative, "MINUS", |this| {
                    this.walk(right, &Needed::Only(shared), true)
                });
                P::Minus {
                    left: boxed(self.walk(left, &needed.with(mentioned(right)), set)),
                    right: boxed(rewritten),
                }
            }
            P::Graph { name, inner } if entered(pattern) => P::Graph {
                name: name.clone(),
                inner: boxed(self.walk(inner, needed, set)),
            },
            P::OrderBy { inner, expression } => {
                let keys: Vec<Variable> = expression
                    .iter()
                    .flat_map(|e| used(e.expression()))
                    .collect();
                let outer = Outer::of(&[inner], &self.open);
                let expression = expression
                    .iter()
                    .map(|key| {
                        use nrese_sparql_syntax::algebra::OrderExpression as O;
                        match key {
                            O::Asc(e) => O::Asc(self.expression(e, &outer, Polarity::Both)),
                            O::Desc(e) => O::Desc(self.expression(e, &outer, Polarity::Both)),
                        }
                    })
                    .collect();
                P::OrderBy {
                    inner: boxed(self.walk(inner, &needed.with(keys), set)),
                    expression,
                }
            }
            P::Project { inner, variables } => {
                let kept = variables
                    .iter()
                    .filter(|v| needed.contains(v))
                    .cloned()
                    .collect();
                P::Project {
                    inner: boxed(self.walk(inner, &Needed::Only(kept), set)),
                    variables: variables.clone(),
                }
            }
            P::Distinct { inner } => P::Distinct {
                inner: boxed(self.walk(inner, needed, true)),
            },
            P::Reduced { inner } => P::Reduced {
                inner: boxed(self.walk(inner, needed, true)),
            },
            P::Slice {
                inner,
                start,
                length,
            } => P::Slice {
                inner: boxed(self.walk(inner, needed, set)),
                start: *start,
                length: *length,
            },
            P::Group {
                inner,
                variables,
                aggregates,
            } => {
                use nrese_sparql_syntax::algebra::AggregateExpression;
                let mut read: Vec<Variable> = variables.clone();
                for (_, aggregate) in aggregates {
                    match aggregate {
                        AggregateExpression::FunctionCall { expr, .. } => read.extend(used(expr)),
                        // `COUNT(*)` counts solutions: it reads every variable of them.
                        AggregateExpression::CountSolutions { .. } => {
                            inner.on_in_scope_variable(|v| read.push(v.clone()));
                        }
                    }
                }
                // Groups count rows: the bag form, unless no aggregate depends on how often
                // a row comes (`MIN`, `MAX`, `SAMPLE`, `DISTINCT` ones, none).
                let insensitive = aggregates.iter().all(|(_, aggregate)| {
                    use nrese_sparql_syntax::algebra::AggregateFunction as F;
                    match aggregate {
                        AggregateExpression::FunctionCall { name, distinct, .. } => {
                            *distinct || matches!(name, F::Min | F::Max | F::Sample)
                        }
                        AggregateExpression::CountSolutions { distinct } => *distinct,
                    }
                });
                P::Group {
                    inner: boxed(self.walk(
                        inner,
                        &Needed::Only(read.into_iter().collect()),
                        insensitive,
                    )),
                    variables: variables.clone(),
                    aggregates: aggregates.clone(),
                }
            }
            P::Path { .. } | P::Graph { .. } | P::Service { .. } | P::Values { .. } => {
                pattern.clone()
            }
        }
    }

    /// `EXISTS` patterns in `expression` rewritten; `outer`: the solutions it reads.
    fn expression(
        &mut self,
        expression: &Expression,
        outer: &Outer,
        polarity: Polarity,
    ) -> Expression {
        use Expression as E;
        let go =
            |this: &mut Self, e: &Expression, p: Polarity| Box::new(this.expression(e, outer, p));
        let both = Polarity::Both;
        match expression {
            E::Exists(pattern) => E::Exists(Box::new(self.exists(pattern, outer, polarity))),
            E::Not(a) => E::Not(go(self, a, polarity.not())),
            E::And(a, b) => E::And(go(self, a, polarity), go(self, b, polarity)),
            E::Or(a, b) => E::Or(go(self, a, polarity), go(self, b, polarity)),
            E::If(a, b, c) => E::If(
                go(self, a, both),
                go(self, b, polarity),
                go(self, c, polarity),
            ),
            E::Coalesce(list) => E::Coalesce(list.iter().map(|e| *go(self, e, polarity)).collect()),
            E::Equal(a, b) => E::Equal(go(self, a, both), go(self, b, both)),
            E::SameTerm(a, b) => E::SameTerm(go(self, a, both), go(self, b, both)),
            E::Greater(a, b) => E::Greater(go(self, a, both), go(self, b, both)),
            E::GreaterOrEqual(a, b) => E::GreaterOrEqual(go(self, a, both), go(self, b, both)),
            E::Less(a, b) => E::Less(go(self, a, both), go(self, b, both)),
            E::LessOrEqual(a, b) => E::LessOrEqual(go(self, a, both), go(self, b, both)),
            E::Add(a, b) => E::Add(go(self, a, both), go(self, b, both)),
            E::Subtract(a, b) => E::Subtract(go(self, a, both), go(self, b, both)),
            E::Multiply(a, b) => E::Multiply(go(self, a, both), go(self, b, both)),
            E::Divide(a, b) => E::Divide(go(self, a, both), go(self, b, both)),
            E::UnaryPlus(a) => E::UnaryPlus(go(self, a, both)),
            E::UnaryMinus(a) => E::UnaryMinus(go(self, a, both)),
            E::In(a, list) => E::In(
                go(self, a, both),
                list.iter().map(|e| *go(self, e, both)).collect(),
            ),
            E::FunctionCall(f, list) => {
                E::FunctionCall(f.clone(), list.iter().map(|e| *go(self, e, both)).collect())
            }
            other => other.clone(),
        }
    }

    /// The pattern of an `EXISTS`, read as a set: its variables the outer solutions bind are
    /// answer variables (each solution substitutes its values), the others existential.
    fn exists(
        &mut self,
        pattern: &GraphPattern,
        outer: &Outer,
        polarity: Polarity,
    ) -> GraphPattern {
        let correlated: HashSet<Variable> = mentioned(pattern)
            .into_iter()
            .filter(|v| outer.bound.contains(v))
            .collect();
        self.negated(polarity, "a negated EXISTS", |this| {
            let before = this.report.patterns;
            let out = this.walk(pattern, &Needed::Only(correlated.clone()), true);
            // Where an outer solution leaves such a variable unbound, it is free inside and
            // could be an anonymous individual, which an answer variable can't.
            let unsure = correlated.iter().find(|v| outer.maybe.contains(*v));
            if this.report.patterns == before && unsure.is_some() {
                this.unread(Node::Pattern(pattern), "an EXISTS over an unbound variable");
            } else if let Some(v) = unsure {
                this.report.completeness.incomplete(
                    "ql",
                    format!(
                        "{v} may be unbound where an EXISTS reads it: its matches through \
                         anonymous individuals may be missing"
                    ),
                );
            }
            out
        })
    }

    /// Runs `f` on a pattern under `polarity`: under a negation (or either way) an answer
    /// the pattern misses can make one of the query's wrong, so its incompleteness makes
    /// the answers `unsound`.
    fn negated<T>(&mut self, polarity: Polarity, place: &str, f: impl FnOnce(&mut Self) -> T) -> T {
        if polarity == Polarity::Positive {
            return f(self);
        }
        let saved = std::mem::take(&mut self.report.completeness);
        let out = f(self);
        let inner = std::mem::replace(&mut self.report.completeness, saved);
        for reason in inner.reasons {
            self.report.completeness.unsound(
                reason.source,
                format!(
                    "under {place}, answers may be wrong as well as missing: {}",
                    reason.text
                ),
            );
        }
        out
    }

    /// A basic graph pattern, rewritten if the QL part of the schema adds to it.
    fn bgp(&mut self, patterns: &[TriplePattern], needed: &Needed, set: bool) -> GraphPattern {
        let (mut cq, mut terms) = self.query(patterns, needed);
        // A term the query uses as a predicate and never as a class, which the axioms can
        // make hold of an individual no statement names.
        let predicate = |t: u64| {
            let role = |a: &Atom| matches!(a, Atom::Role(_, p, _) if *p == t);
            let class = |a: &Atom| matches!(a, Atom::Class(_, c) if *c == t);
            cq.atoms.iter().any(role) && !cq.atoms.iter().any(class)
        };
        for (term, hazard) in self.tbox.concerns(&cq) {
            // A hazard on every term reaches a predicate only where it occurs.
            if self.tbox.global_hazard().is_some() && predicate(term) && !self.occurs(term) {
                continue;
            }
            let name = |t: u64| self.name(t);
            self.report.completeness.incomplete(
                "ql",
                format!(
                    "answers on {} may be missing: {} (owl2-dl decides this{})",
                    name(term),
                    hazard.describe(&name),
                    if hazard.decided_by() == "owl2-dl" {
                        ""
                    } else {
                        " where the input is OWL 2 DL"
                    }
                ),
            );
        }
        if patterns.iter().any(open) {
            self.report.completeness.incomplete(
                "ql",
                "a variable predicate or class: the rewriting reads constant ones only".to_owned(),
            );
        }
        let reduced = self.reduce_universal_roles(&cq, patterns, set);
        let patterns = reduced.as_deref().unwrap_or(patterns);
        if reduced.is_some() {
            (cq, terms) = self.query(patterns, needed);
        }
        let original = GraphPattern::Bgp {
            patterns: patterns.to_vec(),
        };
        let (tbox, limits) = (self.tbox, self.limits);
        // Out of `self` while the data check borrows it.
        let budget = std::mem::replace(&mut self.budget, Budget::new(0));
        let outcome = rewrite_with(tbox, &cq, limits, &budget, &mut |probe| {
            self.realised(probe)
        });
        self.budget = budget;
        let rewriting = match outcome {
            Outcome::Unchanged => {
                self.report.patterns += usize::from(reduced.is_some());
                return original;
            }
            Outcome::Exceeded(what) => {
                self.report.limits.push(what);
                self.report.completeness.incomplete("ql", format!(
                    "a basic graph pattern reached the rewriting's bound on {what} and ran as written"
                ));
                self.report.patterns += usize::from(reduced.is_some());
                return original;
            }
            Outcome::Rewritten(r) => r,
        };
        // In the order of the text told, the same in every load order.
        let mut unlisted: Vec<String> = rewriting.unlisted.iter().map(|&t| self.name(t)).collect();
        unlisted.sort_unstable();
        for name in unlisted {
            self.report.completeness.incomplete(
                "ql",
                format!(
                    "answers on {name} are every individual (owl:Thing on the left of an \
                     axiom): those the data doesn't state may be missing"
                ),
            );
        }
        self.report.patterns += 1;
        self.report.witnesses += rewriting.witnesses;
        self.report.branches += rewriting.branches.len();
        self.report.atoms += rewriting.size();
        // Names the new variables of each rewritten pattern apart.
        let names = Names {
            terms: &terms,
            pattern: self.report.patterns,
        };
        let union = |this: &Self, branches: &mut dyn Iterator<Item = &Branch>| {
            let branches: Vec<GraphPattern> = branches
                .map(|b| this.branch(b, patterns, &names, &cq))
                .collect();
            (!branches.is_empty()).then(|| GraphPattern::union_all(branches))
        };
        if set {
            return union(self, &mut rewriting.branches.iter()).unwrap_or(original);
        }
        // What the bag form adds comes from the branches other than the pattern as written:
        // that one's rows are the materialised ones, all taken already.
        let Some(union) = union(
            self,
            &mut rewriting.branches.iter().filter(|b| !as_written(b, &cq)),
        ) else {
            return original;
        };
        // Bags: the materialised rows as they are, and once each answer only the
        // rewriting finds (design §3).
        let visible: Vec<Variable> = terms
            .iter()
            .enumerate()
            .filter(|&(v, _)| !cq.existential[v])
            .filter_map(|(_, t)| match t {
                TermPattern::Variable(v) if needed.contains(v) => Some(v.clone()),
                _ => None,
            })
            .collect();
        let added = GraphPattern::Filter {
            expr: Expression::Not(Box::new(Expression::Exists(Box::new(original.clone())))),
            inner: Box::new(GraphPattern::Distinct {
                inner: Box::new(GraphPattern::Project {
                    inner: Box::new(union),
                    variables: visible,
                }),
            }),
        };
        GraphPattern::union_all(vec![original, added])
    }

    /// In set patterns, a universal edge from a named individual to another
    /// named individual is unconditional. An existential target needs only its
    /// domain to be nonempty. A joined object target can also be supplied by
    /// a class atom, which already restricts the target to individuals.
    fn reduce_universal_roles(
        &mut self,
        cq: &Cq,
        patterns: &[TriplePattern],
        set: bool,
    ) -> Option<Vec<TriplePattern>> {
        if !self.tbox.has_universal_roles() {
            return None;
        }
        let roles: Vec<_> = cq
            .atoms
            .iter()
            .enumerate()
            .filter_map(|(i, atom)| match *atom {
                Atom::Role(_, p, target) => {
                    Some((i, p, target, self.tbox.universal_role_is_data(p)?))
                }
                _ => None,
            })
            .collect();
        if roles.is_empty() {
            return None;
        }
        let mut other_uses = vec![0; cq.vars as usize];
        let mut in_class = vec![false; cq.vars as usize];
        if set {
            for (atom, pattern) in cq.atoms.iter().zip(patterns) {
                match *atom {
                    Atom::Class(QTerm::Var(v), _)
                        if matches!(&pattern.object, TermPattern::NamedNode(c)
                            if !reserved_vocabulary(c.as_str())) =>
                    {
                        in_class[v as usize] = true;
                    }
                    _ => {
                        for v in atom.vars() {
                            other_uses[v as usize] += 1;
                        }
                    }
                }
            }
        }
        let mut removed = HashSet::new();
        let mut unlisted = HashSet::new();
        let individual = |term: &TermPattern| match term {
            TermPattern::NamedNode(n) => !reserved_vocabulary(n.as_str()),
            _ => false,
        };
        for (i, property, target, data) in roles {
            let covered = set
                && individual(&patterns[i].subject)
                && match target {
                    QTerm::Const(_) => !data && individual(&patterns[i].object),
                    QTerm::Var(v) => {
                        let v = v as usize;
                        cq.existential[v] && other_uses[v] == 1 && (!data || !in_class[v])
                    }
                };
            if covered {
                removed.insert(i);
            } else if unlisted.insert(property) {
                let name = self.name(property);
                self.report.completeness.incomplete(
                    "ql",
                    format!("pairs of the universal property {name} may be missing"),
                );
            }
        }
        (!removed.is_empty()).then(|| {
            patterns
                .iter()
                .enumerate()
                .filter(|(i, _)| !removed.contains(i))
                .map(|(_, pattern)| pattern.clone())
                .collect()
        })
    }

    /// Whether the data the query reads has the tree of `probe` at every individual of
    /// each concept it folds to (once per snapshot view and probe; `false` where the
    /// rewriting has no data to ask or can't write the question).
    fn realised(&mut self, probe: &Probe<'_>) -> bool {
        let Some(data) = self.data else {
            return false;
        };
        if data.options.resources.check().is_err() {
            return false;
        }
        // The fields, not `self`: the questions below count into `self.report`.
        let (unseen, snapshot) = (&self.unseen, self.snapshot);
        let term = |t: QTerm| -> Option<TermPattern> {
            Some(match t {
                QTerm::Var(v) => TermPattern::Variable(Variable::new_unchecked(format!("_qlr{v}"))),
                QTerm::Const(id) => match decode(unseen, snapshot, id)? {
                    Term::NamedNode(n) => TermPattern::NamedNode(n),
                    Term::Literal(l) => TermPattern::Literal(l),
                    Term::BlankNode(b) => TermPattern::BlankNode(b),
                    _ => return None,
                },
            })
        };
        let property = |p: u64| match decode(unseen, snapshot, p) {
            Some(Term::NamedNode(n)) => Some(n),
            _ => None,
        };
        let rdf_type = || NamedNodePattern::NamedNode(NamedNode::new_unchecked(RDF_TYPE));
        let triple = |atom: &Atom| -> Option<TriplePattern> {
            Some(match atom {
                Atom::Class(t, class) => TriplePattern {
                    subject: term(*t)?,
                    predicate: rdf_type(),
                    object: TermPattern::NamedNode(property(*class)?),
                },
                Atom::Role(s, p, o) => TriplePattern {
                    subject: term(*s)?,
                    predicate: NamedNodePattern::NamedNode(property(*p)?),
                    object: term(*o)?,
                },
                Atom::Other(..) => return None,
            })
        };
        let Some(tree) = probe.atoms.iter().map(triple).collect::<Option<Vec<_>>>() else {
            return false;
        };
        let other = TermPattern::Variable(Variable::new_unchecked("_qlr_other"));
        // What a question reads, counted before it runs: each triple pattern's statements
        // with its constant predicate (and class).
        let model = data.options.read_model;
        let reads = |t: &TriplePattern| -> u64 {
            let id = |n: &NamedNode| self.snapshot.lookup(n.as_ref().into());
            let predicate = match &t.predicate {
                NamedNodePattern::NamedNode(p) => id(p),
                NamedNodePattern::Variable(_) => None,
            };
            let object = match (&t.predicate, &t.object) {
                (NamedNodePattern::NamedNode(p), TermPattern::NamedNode(c))
                    if p.as_str() == RDF_TYPE =>
                {
                    id(c)
                }
                _ => None,
            };
            self.snapshot
                .count_in(
                    model,
                    &QuadPattern {
                        subject: None,
                        predicate,
                        object,
                        graph: GraphSelector::Any,
                    },
                )
                .at_least()
        };
        // A count's bound reads as `u64::MAX` past that (`Count::at_least`): the sum saturates.
        let tree_reads: u64 = tree.iter().map(reads).fold(0, u64::saturating_add);
        for &alternative in probe.alternatives {
            let Some(root) = term(probe.root) else {
                return false;
            };
            let stated = match alternative {
                Basic::Class(class) => property(class).map(|c| TriplePattern {
                    subject: root.clone(),
                    predicate: rdf_type(),
                    object: TermPattern::NamedNode(c),
                }),
                Basic::Exists(ObjProp::Named(p)) => property(p).map(|p| TriplePattern {
                    subject: root.clone(),
                    predicate: NamedNodePattern::NamedNode(p),
                    object: other.clone(),
                }),
                Basic::Exists(ObjProp::Inverse(p)) => property(p).map(|p| TriplePattern {
                    subject: other.clone(),
                    predicate: NamedNodePattern::NamedNode(p),
                    object: root.clone(),
                }),
                Basic::Thing | Basic::Fresh(_) => None,
            };
            let Some(stated) = stated else {
                return false;
            };
            if tree_reads.saturating_add(reads(&stated)) > self.limits.check_rows {
                return false;
            }
            // Is there an individual of the concept without the tree?
            let query = nrese_sparql_syntax::Query::Ask {
                dataset: None,
                pattern: GraphPattern::Filter {
                    expr: Expression::Not(Box::new(Expression::Exists(Box::new(
                        GraphPattern::Bgp {
                            patterns: tree.clone(),
                        },
                    )))),
                    inner: Box::new(GraphPattern::Bgp {
                        patterns: vec![stated],
                    }),
                },
                base_iri: None,
            };
            let key = query.to_string();
            let snapshot = self.snapshot;
            let asked = &mut self.report.checks;
            let budget = self.limits.checks;
            let mode = crate::ql::ProbeMode::of(&data.options);
            let has = data.ql.realised(snapshot, mode, &key, || {
                if *asked >= budget || data.options.resources.check().is_err() {
                    return None;
                }
                *asked += 1;
                match crate::query::evaluate_query(snapshot, &query, &data.options) {
                    Ok(crate::results::QueryResults::Boolean(missing)) => Some(!missing),
                    // A cancelled or otherwise failed probe says nothing about the data.
                    // Leave it uncached so a later request can ask again.
                    _ => None,
                }
            });
            if !has {
                return false;
            }
        }
        self.report.realised += 1;
        true
    }

    /// The id a constant of the query stands for: the store's, or one of
    /// [`Self::unseen`].
    fn constant(&self, term: Term) -> u64 {
        if let Some(id) = self.snapshot.lookup(term.as_ref()) {
            return id.raw();
        }
        let mut unseen = self.unseen.borrow_mut();
        let k = match unseen.iter().position(|t| *t == term) {
            Some(k) => k,
            None => {
                unseen.push(term);
                unseen.len() - 1
            }
        };
        UNSEEN - k as u64
    }

    /// The term an id stands for: one of [`Self::unseen`], or the store's.
    fn decode(&self, id: u64) -> Option<Term> {
        decode(&self.unseen, self.snapshot, id)
    }

    /// A term as a reason names it: the text the hazards order it by.
    fn name(&self, t: u64) -> String {
        if crate::ql::is_stand_in(t) {
            return nrese_owl::BLANK_NODE.to_owned();
        }
        self.decode(t).map_or_else(
            || nrese_owl::UNREADABLE.to_owned(),
            |term| crate::ql::reader_text(term.as_ref()),
        )
    }

    /// Whether a hazard that reaches every term reaches term `t` for the reader: where `t`
    /// is in an asserted statement of a graph it may read ([`Self::access`]), as its
    /// predicate, its subject or its object (its schema naming `t` included; equality, the
    /// one hazard that makes new statements of a term, equates only terms that are in
    /// one), or `t` is of the reserved vocabulary, whose reads the store lowers anyway. A
    /// constant the store has no id for is in none.
    fn occurs(&self, t: u64) -> bool {
        match self.decode(t) {
            Some(Term::NamedNode(n)) if reserved_vocabulary(n.as_str()) => return true,
            _ if usize::try_from(UNSEEN - t).is_ok_and(|k| k < self.unseen.borrow().len()) => {
                return false;
            }
            _ => {}
        }
        let id = Some(TermId::from_raw(t));
        let places = [(None, id, None), (id, None, None), (None, None, id)];
        let pattern = |(subject, predicate, object), graph: GraphSelector| QuadPattern {
            subject,
            predicate,
            object,
            graph,
        };
        let model = ReadModel::Asserted;
        let in_graph = |graph: GraphSelector| {
            places
                .iter()
                .any(|&p| self.snapshot.exists_in(model, &pattern(p, graph)))
        };
        // A seek per graph the reader lists, the default graph first. A listed graph is
        // checked against the exclusions alone: `allows` would scan the list again.
        let listed = |a: &GraphAccess| {
            (a.default_graph && in_graph(GraphSelector::Exact(TermId::DEFAULT_GRAPH)))
                || a.graphs.iter().any(|g| {
                    let out = a.excluded.contains(g)
                        || a.excluded_prefixes.iter().any(|p| g.starts_with(p));
                    !out && (self.snapshot)
                        .lookup(nrese_rdf::NamedNodeRef::new_unchecked(g).into())
                        .is_some_and(|g| in_graph(GraphSelector::Exact(g)))
                })
        };
        match self.access {
            None => in_graph(GraphSelector::Any),
            Some(a) if listed(a) => true,
            Some(a) if a.prefixes.is_empty() => false,
            // Graphs by prefix: each place scanned up to its first statement in one. A stopped
            // request stops the scan as "occurs", and the query then ends with its error.
            Some(a) => places.iter().any(|&p| {
                (self
                    .snapshot
                    .quads_for_pattern_in(model, &pattern(p, GraphSelector::Any)))
                .any(|q| {
                    self.stop.is_some_and(|s| s.check().is_err())
                        || a.allows_id(self.snapshot, q.graph)
                })
            }),
        }
    }

    /// Notes that patterns under `node` (`place` says where) run without the rewriting,
    /// if they read a term it would change or whose answers through anonymous individuals
    /// may be missing (a concern, as a read atom's), or a variable predicate or class.
    fn unread(&mut self, node: Node<'_>, place: &str) {
        let tbox = self.tbox;
        let snapshot = self.snapshot;
        // As a read atom's concern ([`Self::bgp`]): a hazard on every term only where the
        // term occurs.
        let rewritten = |n: &NamedNode| {
            let id = snapshot.lookup(n.as_ref().into()).map(TermId::raw);
            let global = tbox.global_hazard().is_some();
            (global && reserved_vocabulary(n.as_str()))
                || id.is_some_and(|t| {
                    tbox.rewrites_term(t)
                        || (global && self.occurs(t))
                        || (!global && tbox.concern(t).is_some())
                })
        };
        let mut hit: Option<String> = None;
        let mut look = |n: Node<'_>| {
            match n {
                Node::Pattern(GraphPattern::Bgp { patterns }) => {
                    for t in patterns {
                        if open(t) {
                            hit.get_or_insert_with(|| "a variable predicate or class".to_owned());
                        }
                        let mut check = |n: &NamedNode| {
                            if rewritten(n) {
                                hit.get_or_insert_with(|| n.to_string());
                            }
                        };
                        if let NamedNodePattern::NamedNode(p) = &t.predicate {
                            check(p);
                            if p.as_str() == RDF_TYPE
                                && let TermPattern::NamedNode(c) = &t.object
                            {
                                check(c);
                            }
                        }
                    }
                }
                Node::Pattern(GraphPattern::Path { path, .. }) => {
                    // A path that can take no step pairs every node of the graph read with
                    // itself, whatever its names hold: under a hazard on every term it gets the
                    // reason by the reader's schema alone, not by whether a statement holds its
                    // names, which a graph the reader can't read may decide.
                    let every = path.can_match_zero() && tbox.global_hazard().is_some();
                    let mut names = Vec::new();
                    match path_names(path, &mut names) {
                        None => {
                            hit.get_or_insert_with(|| "a negated property set".to_owned());
                        }
                        Some(()) => {
                            if let Some(n) = names.into_iter().find(|n| every || rewritten(n)) {
                                hit.get_or_insert_with(|| n.to_string());
                            }
                        }
                    }
                }
                _ => {}
            }
            false
        };
        match node {
            Node::Pattern(p) => p.find(&mut look),
            Node::Expression(e) => e.find(&mut look),
        };
        if let Some(what) = hit {
            self.report.completeness.incomplete(
                "ql",
                format!(
                    "a pattern inside {place} runs without the rewriting; answers on {what} \
                     may be missing"
                ),
            );
        }
    }

    /// The pattern as a conjunctive query, and the term each of its variables stands for.
    fn query(&self, patterns: &[TriplePattern], needed: &Needed) -> (Cq, Vec<TermPattern>) {
        // What a search takes, or could, stays as written, its blank nodes too: the rest of the
        // pattern names them as the variables they stand for.
        let free = free(patterns, &self.open);
        let stands = |t: &TermPattern| match t {
            TermPattern::BlankNode(b) => Some(internal::blank_variable(b)),
            _ => None,
        };
        let kept: HashSet<Variable> = (ends(patterns, &self.open).into_iter())
            .filter_map(|(free, end)| stands(end).filter(|_| !free))
            .collect();
        let mut terms: Vec<TermPattern> = Vec::new();
        let var = |t: &TermPattern, terms: &mut Vec<TermPattern>| -> u32 {
            let kept = stands(t).filter(|v| kept.contains(v));
            let t = &kept.map_or_else(|| t.clone(), Into::into);
            match terms.iter().position(|x| x == t) {
                Some(at) => at as u32,
                None => {
                    terms.push(t.clone());
                    (terms.len() - 1) as u32
                }
            }
        };
        let mut atoms = Vec::new();
        for (n, triple) in patterns.iter().enumerate() {
            let term = |t: &TermPattern, terms: &mut Vec<TermPattern>| -> Option<QTerm> {
                match t {
                    TermPattern::Variable(_) | TermPattern::BlankNode(_) => {
                        Some(QTerm::Var(var(t, terms)))
                    }
                    TermPattern::NamedNode(n) => {
                        Some(QTerm::Const(self.constant(Term::NamedNode(n.clone()))))
                    }
                    TermPattern::Literal(l) => {
                        Some(QTerm::Const(self.constant(Term::Literal(l.clone()))))
                    }
                    TermPattern::Triple(_) => None,
                }
            };
            let [s, o] = [&triple.subject, &triple.object]
                .map(|end| free[n].then(|| term(end, &mut terms)).flatten());
            // `rdf:type` by its IRI: a store with no type statement has no id for it, and its
            // class atoms still read the schema (`⊤ ⊑ A`, no data).
            let typed = matches!(&triple.predicate,
                NamedNodePattern::NamedNode(p) if p.as_str() == RDF_TYPE);
            let predicate = match &triple.predicate {
                _ if !free[n] => None,
                // A property with no dictionary id in this version: whether a hazard reaches
                // it is the concern's, as for any other ([`Self::bgp`]).
                NamedNodePattern::NamedNode(p) => Some(self.constant(Term::NamedNode(p.clone()))),
                NamedNodePattern::Variable(_) => None,
            };
            let atom = match (s, predicate, o) {
                (Some(s), _, Some(QTerm::Const(class))) if typed => Atom::Class(s, class),
                (Some(s), Some(p), Some(o)) if !typed => Atom::Role(s, p, o),
                _ => {
                    let mut vars = Vec::new();
                    for t in [&triple.subject, &triple.object] {
                        // Not a blank node a search doesn't join on.
                        let joins = |v| free[n] || kept.contains(&v);
                        if matches!(t, TermPattern::Variable(_)) || stands(t).is_some_and(joins) {
                            vars.push(var(t, &mut terms));
                        }
                    }
                    if let NamedNodePattern::Variable(v) = &triple.predicate {
                        vars.push(var(&TermPattern::Variable(v.clone()), &mut terms));
                    }
                    for t in [&triple.subject, &triple.object] {
                        if let TermPattern::Triple(inner) = t {
                            let mut inside = Vec::new();
                            GraphPattern::Bgp {
                                patterns: vec![(**inner).clone()],
                            }
                            .on_in_scope_variable(|v| inside.push(v.clone()));
                            for v in inside {
                                vars.push(var(&TermPattern::Variable(v), &mut terms));
                            }
                        }
                    }
                    Atom::Other(n, vars)
                }
            };
            atoms.push(atom);
        }
        let existential = terms
            .iter()
            .map(|t| match t {
                // Confined to this pattern: a shared one is a variable by now (`shared_blanks`).
                TermPattern::BlankNode(_) => true,
                TermPattern::Variable(v) => !needed.contains(v) && !kept.contains(v),
                _ => false,
            })
            .collect();
        let vars = terms.len() as u32;
        (
            Cq {
                atoms,
                vars,
                existential,
            },
            terms,
        )
    }

    /// One branch of the rewriting as algebra.
    fn branch(
        &self,
        branch: &Branch,
        patterns: &[TriplePattern],
        names: &Names<'_>,
        cq: &Cq,
    ) -> GraphPattern {
        let merged = |v: u32| branch.merged.iter().find(|(m, _)| *m == v).map(|(_, t)| *t);
        let free = free(patterns, &self.open);
        let own = super::search::taken(patterns).0;
        let mut triples = Vec::new();
        let mut unions = Vec::new();
        // Terms that must be individuals: no literal (`Part::Top`); and the predicates kept
        // as variables bound to a search vocabulary's IRI ([`stored`]).
        let mut individuals: Vec<Expression> = Vec::new();
        let mut kept = Vec::new();
        let count = std::cell::Cell::new(0);
        let made = || {
            count.set(count.get() + 1);
            nrese_sparql_syntax::internal::variable(
                "ql-predicate",
                format_args!("{}.{}", names.pattern, count.get()),
            )
        };
        for part in &branch.parts {
            match part {
                Part::Top(t) => match self.term(*t, names) {
                    TermPattern::Variable(v) => {
                        individuals.push(Expression::Not(Box::new(Expression::FunctionCall(
                            Function::IsLiteral,
                            vec![Expression::Variable(v)],
                        ))))
                    }
                    TermPattern::Literal(_) => {
                        individuals.push(Expression::Literal(Literal::from(false)))
                    }
                    _ => {}
                },
                Part::Atom(Atom::Other(n, _)) => {
                    // Kept as written, with the variables this branch made one replaced.
                    let replace = |t: &TermPattern| -> TermPattern {
                        let stands = |x: &TermPattern| {
                            matches!((t, x),
                            (TermPattern::BlankNode(b), TermPattern::Variable(v))
                                if *v == internal::blank_variable(b))
                        };
                        let at = names.terms.iter().position(|x| x == t || stands(x));
                        match at.map(|v| (v as u32, merged(v as u32))) {
                            Some((_, Some(to))) => self.term(to, names),
                            Some((v, None)) if free[*n] => names.term(v),
                            _ => t.clone(),
                        }
                    };
                    let triple = &patterns[*n];
                    let written = triple.predicate.clone();
                    let triple = TriplePattern {
                        subject: replace(&triple.subject),
                        predicate: match &triple.predicate {
                            NamedNodePattern::Variable(v) => {
                                match replace(&TermPattern::Variable(v.clone())) {
                                    TermPattern::Variable(v) => NamedNodePattern::Variable(v),
                                    TermPattern::NamedNode(n) => NamedNodePattern::NamedNode(n),
                                    _ => triple.predicate.clone(),
                                }
                            }
                            p => p.clone(),
                        },
                        object: replace(&triple.object),
                    };
                    // Only a predicate the rewriting put in: one the query writes stays.
                    match written {
                        NamedNodePattern::Variable(v) => match stored(triple, || v.clone()) {
                            (triple, Some(bound)) => {
                                // The query's own variable, kept: bound here, not after.
                                individuals.push(bound);
                                kept.push(v);
                                triples.push(triple);
                            }
                            (triple, None) => triples.push(triple),
                        },
                        // An option no search takes stays a statement's, beside whatever search.
                        _ if !free[*n] && !own[*n] && !self.open.contains(&patterns[*n]) => {
                            let (triple, bound) = stored(triple, made);
                            individuals.extend(bound);
                            triples.push(triple);
                        }
                        _ => triples.push(triple),
                    }
                }
                Part::Atom(atom) => {
                    let (triple, bound) = stored(self.triple(atom, names), made);
                    individuals.extend(bound);
                    triples.push(triple);
                }
                Part::Any(alternatives) => {
                    let union = GraphPattern::union_all(
                        alternatives
                            .iter()
                            .map(|a| {
                                let (triple, bound) = stored(self.triple(a, names), made);
                                let bgp = GraphPattern::Bgp {
                                    patterns: vec![triple],
                                };
                                match bound {
                                    Some(expr) => GraphPattern::Filter {
                                        expr,
                                        inner: Box::new(bgp),
                                    },
                                    None => bgp,
                                }
                            })
                            .collect(),
                    );
                    unions.push(union);
                }
            }
        }
        let mut pattern = GraphPattern::join_all(
            std::iter::once(GraphPattern::Bgp { patterns: triples })
                .chain(unions)
                .collect(),
        );
        for expr in individuals {
            pattern = GraphPattern::Filter {
                expr,
                inner: Box::new(pattern),
            };
        }
        // The variables the context reads that this branch made one with another term.
        for &(v, to) in &branch.merged {
            if cq.existential[v as usize] {
                continue;
            }
            let TermPattern::Variable(variable) = &names.terms[v as usize] else {
                continue;
            };
            if kept.contains(variable) {
                continue;
            }
            let expression = match self.term(to, names) {
                TermPattern::Variable(w) => Expression::Variable(w),
                TermPattern::NamedNode(n) => Expression::NamedNode(n),
                TermPattern::Literal(l) => Expression::Literal(l),
                _ => continue,
            };
            pattern = pattern.extend(variable.clone(), expression);
        }
        pattern
    }

    fn triple(&self, atom: &Atom, names: &Names<'_>) -> TriplePattern {
        match atom {
            Atom::Class(t, class) => TriplePattern {
                subject: self.term(*t, names),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(RDF_TYPE)),
                object: self.term(QTerm::Const(*class), names),
            },
            Atom::Role(s, p, o) => TriplePattern {
                subject: self.term(*s, names),
                predicate: match self.decode(*p) {
                    Some(Term::NamedNode(n)) => NamedNodePattern::NamedNode(n),
                    _ => unreachable!("properties are IRIs the store knows"),
                },
                object: self.term(*o, names),
            },
            Atom::Other(..) => unreachable!("kept as written"),
        }
    }

    fn term(&self, t: QTerm, names: &Names<'_>) -> TermPattern {
        match t {
            QTerm::Var(v) => names.term(v),
            QTerm::Const(id) => match self.decode(id) {
                Some(Term::NamedNode(n)) => TermPattern::NamedNode(n),
                Some(Term::Literal(l)) => TermPattern::Literal(l),
                Some(Term::BlankNode(b)) => TermPattern::BlankNode(b),
                _ => unreachable!("constants are the query's terms"),
            },
        }
    }
}

/// `triple` as a read of stored statements where the rewriting put a search vocabulary's
/// IRI in its predicate: the predicate becomes a variable (`made`) bound to that IRI, as a
/// variable predicate is joined, so the rewriting never makes a search the query doesn't
/// write (`search::names_search`). The binding to filter the triple's group by, if any.
fn stored(
    mut triple: TriplePattern,
    made: impl FnOnce() -> Variable,
) -> (TriplePattern, Option<Expression>) {
    match &triple.predicate {
        NamedNodePattern::NamedNode(n) if super::search::names_search(n.as_str()) => {
            let variable = made();
            let bound = Expression::SameTerm(
                Box::new(Expression::Variable(variable.clone())),
                Box::new(Expression::NamedNode(n.clone())),
            );
            triple.predicate = NamedNodePattern::Variable(variable);
            (triple, Some(bound))
        }
        _ => (triple, None),
    }
}

/// Whether `branch` is `cq` as written: its atoms, nothing folded, merged or added.
fn as_written(branch: &Branch, cq: &Cq) -> bool {
    branch.merged.is_empty()
        && branch.parts.len() == cq.atoms.len()
        && branch
            .parts
            .iter()
            .all(|p| matches!(p, Part::Atom(a) if cq.atoms.contains(a)))
}

/// Whether a triple pattern has a variable predicate, or a variable class under
/// `rdf:type`: atoms the rewriting doesn't read.
fn open(t: &TriplePattern) -> bool {
    match &t.predicate {
        NamedNodePattern::Variable(_) => true,
        NamedNodePattern::NamedNode(p) => {
            p.as_str() == RDF_TYPE
                && matches!(
                    t.object,
                    TermPattern::Variable(_) | TermPattern::BlankNode(_)
                )
        }
    }
}

/// The properties of a path; `None` for a negated property set (any other property).
fn path_names(
    path: &nrese_sparql_syntax::algebra::PropertyPathExpression,
    out: &mut Vec<NamedNode>,
) -> Option<()> {
    use nrese_sparql_syntax::algebra::PropertyPathExpression as E;
    match path {
        E::NamedNode(n) => out.push(n.clone()),
        E::Reverse(p) | E::ZeroOrMore(p) | E::OneOrMore(p) | E::ZeroOrOne(p) => {
            path_names(p, out)?;
        }
        E::Sequence(paths) | E::Alternative(paths) => {
            for p in paths {
                path_names(p, out)?;
            }
        }
        E::NegatedPropertySet(_) => return None,
    }
    Some(())
}

/// How the variables of a rewritten pattern are written: the query's own, and made ones
/// (`ql <pattern>.<n>`, also for the pattern's blank nodes, which the branches share).
struct Names<'a> {
    terms: &'a [TermPattern],
    pattern: usize,
}

impl Names<'_> {
    fn term(&self, v: u32) -> TermPattern {
        match self.terms.get(v as usize) {
            Some(TermPattern::Variable(variable)) => TermPattern::Variable(variable.clone()),
            _ => TermPattern::Variable(nrese_sparql_syntax::internal::variable(
                "ql",
                format_args!("{}.{v}", self.pattern),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::UNSEEN;
    use nrese_engine::{TermId, TermKind};

    /// An unseen constant's id ([`super::Rewriter::unseen`]) is no term's: its tag (15) is
    /// no [`TermKind`], which reads as the default graph's tag, and it isn't the default
    /// graph's id. A kind given tag 15 fails this, before ids could be confused.
    #[test]
    fn an_unseen_constants_id_is_no_term_id() {
        for k in [0, 1, 1 << 20] {
            let id = TermId::from_raw(UNSEEN - k);
            assert_eq!(id.kind(), TermKind::DefaultGraph, "{k}");
            assert!(!id.is_default_graph(), "{k}");
        }
    }
}
