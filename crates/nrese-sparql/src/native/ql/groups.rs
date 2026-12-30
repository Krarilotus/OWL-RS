//! What the patterns of a group become before the rewriting reads them (docs/design/ql-rewriting.md,
//! section 2): the triples a shared blank node connects brought into one basic graph pattern, a
//! blank node that several nodes still share written as its variable, and which triples a text search
//! takes or could take, which stay where they are.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use nrese_rdf::{BlankNode, Variable, vocab::rdf};
use nrese_sparql_syntax::algebra::{AggregateExpression, Expression, GraphPattern};
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::{Node, NodeMut};

use super::{mentioned, used};
use crate::CancellationToken;
use crate::native::stopped;

/// `pattern` as the rewriting reads it where patterns of one group share a blank node (`None` if
/// none do): a label on both sides of a path, a `VALUES` or a `BIND` is one existential (SPARQL
/// 1.1 Query's erratum query-17: a label may be reused across property paths), so the triples
/// connected with it are brought into one basic graph pattern, one conjunctive query. The query
/// returns `returned`, or what `pattern` binds. `stop` is the request's, asked at each step. With it, where it
/// brought any together, how many patterns with a blank node `pattern` has, else 0.
pub(crate) fn gathered(
    pattern: &GraphPattern,
    returned: Option<&[Variable]>,
    stop: Option<&CancellationToken>,
) -> Option<(GraphPattern, usize)> {
    let (_, outside, blanks) = holds(pattern);
    (blanks > 1).then_some(())?;
    let open = outside.then(|| opened(pattern, stop));
    let open = &open.unwrap_or_default();
    let labels: HashSet<Variable> = (shared_blanks(pattern, open).0.iter())
        .map(internal::blank_variable)
        .collect();
    if labels.is_empty() {
        return None;
    }
    let read = read(pattern, returned);
    // A call in a `BIND` is made for the solutions before it: no triple crosses one then.
    let calls = pattern.find(&mut |n| {
        matches!(n, Node::Pattern(GraphPattern::Service { name, .. })
            if !crate::native::vectors::is_search(name))
    });
    // What is evaluated anew for each solution, a copy too.
    let mut anew = |n: Node<'_>| calls || super::pushdown::draw(n);
    let (mut copy, mut joined) = (pattern.clone(), false);
    // Each with whether it is asked for a set, in which nothing tells copies apart.
    let mut stack = vec![(NodeMut::Pattern(&mut copy), false)];
    while let Some((node, set)) = stack.pop() {
        if stopped(stop) {
            return None;
        }
        match node {
            NodeMut::Pattern(p) if !entered(p) => {}
            // An aggregate's `EXISTS` isn't read.
            NodeMut::Pattern(GraphPattern::Group { inner, .. }) => {
                stack.push((NodeMut::Pattern(inner), false));
            }
            NodeMut::Pattern(p) => {
                if let GraphPattern::Join { inputs } = p {
                    drop_paths(inputs, &labels, &read, open, set, stop);
                    if !calls {
                        across_bind(inputs, &labels, &read, open, stop);
                    }
                    joined |= gather(inputs, &labels, open, stop);
                    *p = GraphPattern::join_all(std::mem::take(inputs));
                }
                let set = set && !matches!(p, GraphPattern::Slice { .. });
                let minus =
                    matches!(p, GraphPattern::Minus { right, .. } if !right.find(&mut anew));
                let children = p.children_mut().into_iter().enumerate();
                stack.extend(children.map(|(i, node)| (node, set || minus && i == 1)));
            }
            NodeMut::Expression(e) => {
                let set = matches!(e, Expression::Exists(p) if !p.find(&mut anew));
                stack.extend(e.children_mut().into_iter().map(|node| (node, set)));
            }
        }
    }
    Some((copy, if joined { blanks } else { 0 }))
}

/// The variables of `pattern` that somebody may read: `returned` ([`gathered`]) or mentioned twice.
/// `COUNT(DISTINCT *)` reads all that its group binds, and names none. What an expression with an
/// `EXISTS` binds counts as read: such a one may call, search or fail by the values it is given.
fn read(pattern: &GraphPattern, returned: Option<&[Variable]>) -> HashSet<Variable> {
    let (mut seen, mut read) = (HashSet::new(), HashSet::new());
    match returned {
        Some(returned) => read.extend(returned.iter().cloned()),
        None => pattern.on_in_scope_variable(|v| read.extend([v.clone()])),
    }
    pattern.on_used_variable(&mut |v| read.extend(seen.replace(v.clone())));
    let all = AggregateExpression::CountSolutions { distinct: true };
    pattern.find(&mut |n| {
        match n {
            Node::Pattern(GraphPattern::Extend { bindings, .. }) => {
                let asks = bindings
                    .iter()
                    .filter(|(_, e)| crate::native::contains_any_exists(e));
                read.extend(asks.map(|(v, _)| v.clone()));
            }
            Node::Pattern(GraphPattern::Group {
                inner, aggregates, ..
            }) if aggregates.iter().any(|(_, a)| *a == all) => {
                inner.on_in_scope_variable(|v| read.extend([v.clone()]));
            }
            _ => {}
        }
        false
    });
    read
}

/// Whether the rewriting reads what `pattern` holds: not a `SERVICE`'s, nor a named graph's.
/// Another store's name for the default graph is read as the default graph is.
pub(super) fn entered(pattern: &GraphPattern) -> bool {
    match pattern {
        GraphPattern::Service { .. } => false,
        GraphPattern::Graph { name, .. } => matches!(name, NamedNodePattern::NamedNode(name)
            if crate::compat::names_default_graph(name.as_str())),
        _ => true,
    }
}

/// Leaves out each path that says nothing of a blank node a triple of the group holds, for it may
/// take no step (SPARQL 1.1 §18.4: `*` and `?` pair every node of the graph with itself, once): one
/// from the node to itself; in a `set` also one to an end nobody reads, or with an alternative,
/// which may count twice. One before a draw that somebody reads stays, for each copy draws.
fn drop_paths(
    inputs: &mut Vec<GraphPattern>,
    labels: &HashSet<Variable>,
    read: &HashSet<Variable>,
    open: &HashSet<TriplePattern>,
    set: bool,
    stop: Option<&CancellationToken>,
) {
    use nrese_sparql_syntax::algebra::PropertyPathExpression as Path;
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
    let alone = |t: &TermPattern| match t {
        TermPattern::BlankNode(b) => !labels.contains(&internal::blank_variable(b)),
        TermPattern::Variable(v) => !read.contains(v),
        _ => false,
    };
    let idle = |path: &Path| matches!(path, Path::ZeroOrMore(_) | Path::ZeroOrOne(_));
    let silent = |s: &TermPattern, path: &Path, o: &TermPattern| {
        let one = matches!(path, Path::Alternative(paths) if paths.iter().any(idle));
        let says_nothing = |s: &TermPattern, o: &TermPattern| {
            matches!(s, TermPattern::BlankNode(_))
                && held.contains(s)
                && (s == o && (set || idle(path)) || set && alone(o))
        };
        (idle(path) || set && one) && (says_nothing(s, o) || says_nothing(o, s))
    };
    let draws = |e: &Expression| e.find(&mut super::pushdown::draw);
    let each = |(v, e): &(Variable, Expression)| read.contains(v) && draws(e);
    let mut stack: Vec<&mut GraphPattern> = inputs.iter_mut().collect();
    while let Some(p) = stack.pop().filter(|_| !stopped(stop)) {
        match p {
            GraphPattern::Extend { bindings, .. } if bindings.iter().any(each) => {}
            GraphPattern::Extend { inner, .. } => stack.push(inner),
            GraphPattern::Join { inputs } => stack.extend(inputs),
            GraphPattern::Path {
                subject,
                path,
                object,
            } if silent(subject, path, object) => *p = GraphPattern::default(),
            _ => {}
        }
    }
    inputs.retain(|p| *p != GraphPattern::default());
}

/// Brings the triples connected with a label on both sides of the group's `BIND`s to one side:
/// those after them before, unless they name a variable the `BIND`s bind or may read unbound;
/// else those before them after, unless the `BIND`s read a variable of theirs. Not across an
/// expression that draws, which has a value for each solution before it. A `BIND` nobody reads
/// (`read`) stops nothing, but stays: an `EXISTS` that draws has values put into it.
fn across_bind(
    inputs: &mut Vec<GraphPattern>,
    labels: &HashSet<Variable>,
    read: &HashSet<Variable>,
    open: &HashSet<TriplePattern>,
    stop: Option<&CancellationToken>,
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
    let is_read = |(v, _): &&(Variable, Expression)| read.contains(v);
    let binds = || bindings.iter().filter(is_read);
    if both.is_empty() || binds().any(|(_, e)| draws(e)) {
        return;
    }
    let certain = super::pushdown::certain(&as_bound(inner, open));
    let mut late: HashSet<Variable> = binds().map(|(v, _)| v.clone()).collect();
    late.extend(binds().flat_map(|(_, e)| used(e)));
    for v in &certain {
        late.remove(v);
    }
    let late = Rc::new(Above {
        names: late,
        out: None,
    });
    let after = after.iter_mut().map(|p| (p, Rc::clone(&late))).collect();
    if let Some(mut up) = taken(after, &both, open, stop) {
        up.insert(0, std::mem::take(&mut **inner));
        **inner = GraphPattern::join_all(up);
        return;
    }
    // The patterns inside, each with what the `BIND`s around it read.
    let read = Rc::new(Above::default());
    let (mut inside, mut stack) = (Vec::new(), vec![(&mut inputs[0], read)]);
    while let Some((p, read)) = stack.pop() {
        match p {
            GraphPattern::Join { inputs } => {
                stack.extend(inputs.iter_mut().map(|p| (p, Rc::clone(&read))));
            }
            GraphPattern::Extend { inner, bindings } => {
                if !bindings.iter().filter(is_read).any(|(_, e)| draws(e)) {
                    let names = bindings.iter().filter(is_read);
                    let names = names.flat_map(|(_, e)| used(e)).collect();
                    let out = Some(read);
                    stack.push((&mut **inner, Rc::new(Above { names, out })));
                }
            }
            p => inside.push((p, read)),
        }
    }
    let down = taken(inside, &both, open, stop);
    inputs.extend(down.into_iter().flatten());
}

/// What the `BIND`s around a pattern read, the nearest first: each holds its own names, and those further
/// out stand once for all patterns inside.
#[derive(Default)]
struct Above {
    names: HashSet<Variable>,
    out: Option<Rc<Above>>,
}

/// The triples of each basic graph pattern of `inputs` that are connected with `labels`, taken
/// out as patterns of their own; `None`, and nothing taken, if one names a variable its pattern
/// comes with.
fn taken(
    mut inputs: Vec<(&mut GraphPattern, Rc<Above>)>,
    labels: &HashSet<Variable>,
    open: &HashSet<TriplePattern>,
    stop: Option<&CancellationToken>,
) -> Option<Vec<GraphPattern>> {
    let mut parts = Vec::new();
    for (i, (input, not)) in inputs.iter().enumerate() {
        if stopped(stop) {
            return None;
        }
        let GraphPattern::Bgp { patterns } = &**input else {
            continue;
        };
        let (mut stay, free) = parted(patterns.clone(), open);
        // What hangs together, in one pass, however long a chain of it is.
        let names: Vec<Vec<Variable>> = free.iter().map(touched).collect();
        if stopped(stop) {
            return None;
        }
        let roots = crate::plan::components(names.iter().map(|names| &names[..]));
        if stopped(stop) {
            return None;
        }
        let held = |(names, _): &(&Vec<Variable>, &usize)| names.iter().any(|v| labels.contains(v));
        let near = names.iter().zip(&roots).filter(held);
        let near: HashSet<usize> = near.map(|(_, root)| *root).collect();
        let mut root = roots.iter();
        let (out, far): (Vec<_>, Vec<_>) = free
            .into_iter()
            .partition(|_| root.next().is_some_and(|r| near.contains(r)));
        let names: HashSet<Variable> = out.iter().flat_map(touched).collect();
        let mut levels = std::iter::successors(Some(&**not), |above| above.out.as_deref());
        if levels.any(|above| !above.names.is_disjoint(&names)) {
            return None;
        }
        stay.extend(far);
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
/// product is added. Whether any moved. A variable that two inputs mention as written isn't existential in the
/// pattern it is moved to: [`written`] keeps it mentioned beside it.
fn gather(
    inputs: &mut Vec<GraphPattern>,
    labels: &HashSet<Variable>,
    open: &HashSet<TriplePattern>,
    stop: Option<&CancellationToken>,
) -> bool {
    let (mut seen, mut twice) = (HashSet::new(), HashSet::new());
    for input in inputs.iter() {
        if stopped(stop) {
            return false;
        }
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
    let joined = !one.is_empty();
    let more = joined.then(|| written(twice));
    let mut after: HashMap<usize, Vec<GraphPattern>> = HashMap::new();
    for (root, patterns) in one {
        let patterns = GraphPattern::Bgp { patterns };
        after.entry(homes[root]).or_default().push(patterns);
    }
    for (i, input) in std::mem::take(inputs).into_iter().enumerate() {
        inputs.push(input);
        inputs.extend(after.remove(&i).into_iter().flatten());
    }
    inputs.extend(more);
    joined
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

pub(super) fn is_written(pattern: &GraphPattern) -> bool {
    matches!(pattern, GraphPattern::Values { variables, .. }
        if variables.first() == Some(&internal::variable("written", 0)))
}

/// Whether `t` is no statement in a search's vocabulary.
pub(super) fn plain(t: &TriplePattern) -> bool {
    !matches!(&t.predicate, NamedNodePattern::NamedNode(p)
        if super::search::names_search(p.as_str()))
}

/// Whether `pattern` holds a search, whether a value from outside could make or unmake one
/// ([`opened`]), and how many of its nodes hold a blank node: all this module is for. Most queries
/// hold none, and are spared its work.
pub(super) fn holds(pattern: &GraphPattern) -> (bool, bool, usize) {
    let (mut search, mut variable, mut outside, mut blanks) = (false, false, false, 0);
    let named = |t: &TermPattern| !matches!(t, TermPattern::BlankNode(_) | TermPattern::Triple(_));
    pattern.find(&mut |n| {
        match n {
            Node::Pattern(GraphPattern::Bgp { patterns }) => {
                patterns.iter().for_each(|t| {
                    search |= !plain(t);
                    variable |= matches!(t.predicate, NamedNodePattern::Variable(_));
                });
                let blank = |t: &TriplePattern| !named(&t.subject) || !named(&t.object);
                blanks += usize::from(patterns.iter().any(blank));
            }
            Node::Pattern(GraphPattern::Path {
                subject, object, ..
            }) => blanks += usize::from(!named(subject) || !named(object)),
            Node::Pattern(GraphPattern::Lateral { .. })
            | Node::Expression(Expression::Exists(_)) => {
                outside = true;
            }
            _ => {}
        }
        false
    });
    (search, outside && (search || variable), blanks)
}

/// The triples of `pattern` that may be a search's or not by what a `LATERAL` or an `EXISTS` puts in
/// for variables after the rewriting: those of a search's vocabulary and of lists, in a basic graph
/// pattern where one of them names such a variable. An `EXISTS` that evaluation joins gets none.
///
/// Known by its text, a triple is open wherever the query writes it.
///
/// The parts of a group share its names: a copy for each would be the square of a long query.
pub(super) fn opened(
    pattern: &GraphPattern,
    stop: Option<&CancellationToken>,
) -> HashSet<TriplePattern> {
    let mut open = HashSet::new();
    let given: Rc<HashSet<Variable>> = Rc::default();
    let mut stack = vec![(Node::Pattern(pattern), given, Rc::default())];
    while let Some((node, mut given, around)) = stack.pop().filter(|_| !stopped(stop)) {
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
                stack.push((Node::Pattern(left), Rc::clone(&given), Rc::default()));
                Rc::make_mut(&mut given).extend(mentioned(left));
                stack.push((Node::Pattern(right), given, Rc::default()));
            }
            Node::Pattern(p) => {
                let mut around = Vec::new();
                p.on_in_scope_variable(|v| around.push(v.clone()));
                let around: Rc<Vec<Variable>> = Rc::new(around);
                p.each_child(|child| stack.push((child, Rc::clone(&given), Rc::clone(&around))));
            }
            Node::Expression(Expression::Exists(p)) => {
                // With its filters: an `EXISTS` in one can get what the filter reads from outside.
                if super::exists::puts_in(p, p.find(&mut super::pushdown::draw), &around) {
                    Rc::make_mut(&mut given).extend(around.iter().cloned());
                }
                stack.push((Node::Pattern(p), given, Rc::default()));
            }
            Node::Expression(e) => {
                e.each_child(|child| stack.push((child, Rc::clone(&given), Rc::clone(&around))));
            }
        }
    }
    open
}

/// What the searches of a pattern take of it ([`super::search::taken`]).
type Taken = (Vec<bool>, Vec<Variable>);

/// Which of `patterns`' triples are free: no search takes them (`taken`, by place), nor
/// could one, as `open` says ([`opened`]). A call without its word or list isn't either, which it
/// could meet in another pattern, nor an option beside a search. Only a free triple may stand in
/// another pattern of its group, and may have its blank nodes written as variables.
pub(super) fn free(
    patterns: &[TriplePattern],
    (own, _): &Taken,
    open: &HashSet<TriplePattern>,
) -> Vec<bool> {
    let none = !own.contains(&true);
    let call = |t: &TriplePattern| {
        matches!(&t.predicate, NamedNodePattern::NamedNode(p)
            if super::search::names_call(p.as_str()))
    };
    let free = (patterns.iter().zip(own))
        .map(|(t, &own)| !own && (plain(t) || none && !call(t)) && !open.contains(t));
    free.collect()
}

/// The ends of `patterns`' triples that take part in its joins, each with whether its triple is
/// [`free`]: of what a search takes for certain only what it binds, no node of a list, nor a slot it
/// leaves unbound.
pub(super) fn ends<'a>(
    patterns: &'a [TriplePattern],
    taken: &Taken,
    open: &HashSet<TriplePattern>,
) -> Vec<(bool, &'a TermPattern)> {
    let (own, bound) = taken;
    let binds = |end: &TermPattern| match end {
        TermPattern::BlankNode(b) => bound.contains(&internal::blank_variable(b)),
        _ => true,
    };
    (patterns.iter().zip(own).zip(free(patterns, taken, open)))
        .map(|((t, &own), free)| (t, own && !open.contains(t), free))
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
    let taken = super::search::taken(&patterns);
    let mut free = free(&patterns, &taken, open).into_iter();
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
pub(super) fn shared_blanks(
    pattern: &GraphPattern,
    open: &HashSet<TriplePattern>,
) -> (HashSet<BlankNode>, HashSet<BlankNode>) {
    // With every end first, those a search keeps to itself too: where none is shared so, none is.
    let all = shared_among(pattern, None);
    match all.0.is_empty() && all.1.is_empty() {
        true => all,
        false => shared_among(pattern, Some(open)),
    }
}

/// [`shared_blanks`] by the [`ends`] of the triples, or by all of theirs (`open`: `None`).
fn shared_among(
    pattern: &GraphPattern,
    open: Option<&HashSet<TriplePattern>>,
) -> (HashSet<BlankNode>, HashSet<BlankNode>) {
    let mut first: HashMap<BlankNode, usize> = HashMap::new();
    let mut shared = HashSet::new();
    let mut node = 0;
    pattern.find_local(|n| {
        let terms: Vec<&TermPattern> = match n {
            Node::Pattern(GraphPattern::Bgp { patterns }) => match open {
                Some(open) => (ends(patterns, &super::search::taken(patterns), open).into_iter())
                    .map(|(_, end)| end)
                    .collect(),
                None => (patterns.iter().flat_map(|t| [&t.subject, &t.object])).collect(),
            },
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
        variables.extend(internal::is_variable(v).then(|| v.clone()));
    });
    let lowered = (first.into_keys())
        .filter(|b| variables.contains(&internal::blank_variable(b)))
        .collect();
    (shared, lowered)
}

pub(super) fn blank_nodes(term: &TermPattern, out: &mut Vec<BlankNode>) {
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
pub(super) fn as_variables(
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
                        let free = free(patterns, &super::search::taken(patterns), open);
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

/// `pattern` with each search it holds as what it binds in every row: nothing for sure where it is
/// `open` ([`opened`]).
pub(super) fn as_bound<'a>(
    pattern: &'a GraphPattern,
    open: &HashSet<TriplePattern>,
) -> Cow<'a, GraphPattern> {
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
