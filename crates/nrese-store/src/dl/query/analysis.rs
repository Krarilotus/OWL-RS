use std::ops::Range;

use super::*;

/// What a query reads and whether it is monotone.
#[derive(Debug, Default)]
pub(crate) struct Analysis {
    /// `(predicate, class)` per triple pattern and path step: `None` for a variable (or a
    /// negated property set, which reads any predicate); the class for `rdf:type` with a
    /// constant object.
    reads: Vec<(Option<String>, Option<String>)>,
    /// The first operator that isn't monotone (or isn't under entailment).
    pub(super) not_monotone: Option<&'static str>,
    /// The single basic graph pattern with filters the exact services take.
    pub(super) shape: Option<Shape>,
    /// Each triple pattern and path step with its ends.
    atoms: Vec<Atom>,
    /// The answer variables: a `SELECT`'s projection, none for `ASK`; `None` for the
    /// other forms.
    answers: Option<HashSet<String>>,
    /// Variables an expression computes from (`BIND`, `SELECT (… AS ?v)`): a value
    /// derived from one may be no term of its own.
    computed: HashSet<String>,
    /// The variables at which a name may reach the answer or decide a row though no
    /// answer variable stands there ([`reaching`]).
    reaching: HashSet<String>,
    /// An `owl:sameAs` read whose two ends can be one term: a triple pattern with a
    /// variable or blank node at an end or one constant at both, or any path step. A
    /// variable predicate and a negated property set count as possible `owl:sameAs` reads.
    /// eq-ref (OWL 2 Profiles table 4: every term is `owl:sameAs` itself) is in neither
    /// bound: the RL rules leave it out by design, and so does U1. So the bounds can't
    /// decide such a read on any route: it is answered over L, and its status, like every
    /// `owl:sameAs` read's, is [`denied`]'s.
    pub(super) reflexive_same_as: bool,
}

/// Whether the `owl:sameAs` pattern `t` can match a reflexive pair: only two distinct
/// constants can't.
fn can_be_reflexive(t: &TriplePattern) -> bool {
    let constant =
        |term: &TermPattern| matches!(term, TermPattern::NamedNode(_) | TermPattern::Literal(_));
    !(constant(&t.subject) && constant(&t.object) && t.subject != t.object)
}

/// A triple pattern or path step: what it reads and what stands at its ends.
#[derive(Debug, Clone)]
struct Atom {
    predicate: Option<String>,
    class: Option<String>,
    ends: [End; 2],
}

/// One end of an [`Atom`], as the gap's Skolem constants see it.
#[derive(Debug, Clone)]
enum End {
    /// A term the query names, with its IRI (`None`: a literal): never a Skolem constant.
    Term(Option<String>),
    Var(String),
    /// A blank node, a quoted triple, or one of U1's own terms.
    Hidden,
    /// A path step's: an inner node, or the path's own end, which a step of a sequence, a
    /// reverse or a repetition may meet either way round. [`every_name`] takes it as a
    /// name's: a path never stands for the exact services' basic graph pattern.
    Step,
}

fn end_of(term: &TermPattern) -> End {
    match term {
        TermPattern::NamedNode(n) if nrese_dl::internal::is_made(n.as_str()) => End::Hidden,
        TermPattern::NamedNode(n) => End::Term(Some(n.as_str().to_owned())),
        TermPattern::Literal(_) => End::Term(None),
        TermPattern::Variable(v) => End::Var(v.as_str().to_owned()),
        _ => End::Hidden,
    }
}

fn atom_of(t: &TriplePattern) -> Atom {
    let (predicate, class) = owned(pattern_reads(t));
    Atom {
        predicate,
        class,
        ends: [end_of(&t.subject), end_of(&t.object)],
    }
}

/// The answer variables of a `SELECT` (none for `ASK`).
fn answer_variables(query: &Query) -> Option<HashSet<String>> {
    let pattern = match query {
        Query::Select { pattern, .. } => pattern,
        Query::Ask { .. } => return Some(HashSet::new()),
        _ => return None,
    };
    let mut p = pattern;
    loop {
        match p {
            GraphPattern::Distinct { inner } | GraphPattern::Reduced { inner } => p = inner,
            GraphPattern::Project { variables, .. } => {
                return Some(variables.iter().map(|v| v.as_str().to_owned()).collect());
            }
            _ => return None,
        }
    }
}

/// A query that is one basic graph pattern under filters, or groups of that kind side by side
/// ([`bgp_under_filters`]), with the answer variables.
#[derive(Debug, Clone)]
pub(super) struct Shape {
    pub(super) patterns: Vec<TriplePattern>,
    /// Variables the filters read.
    pub(super) filtered: HashSet<String>,
    /// The answer variables (all of the pattern's for `SELECT *`; none for `ASK`).
    pub(super) projected: Vec<Variable>,
    /// Whether a filter stands over the pattern, which the exact services don't evaluate.
    pub(super) filter: bool,
}

/// What a triple pattern or a path step reads, as [`Analysis::reads`] keeps it, in the query's
/// own strings.
type Read<'a> = (Option<&'a str>, Option<&'a str>);

fn owned((predicate, class): Read<'_>) -> (Option<String>, Option<String>) {
    (predicate.map(str::to_owned), class.map(str::to_owned))
}

fn path_reads<'a>(path: &'a PropertyPathExpression, out: &mut Vec<Read<'a>>) {
    match path {
        PropertyPathExpression::NamedNode(n) => out.push((Some(n.as_str()), None)),
        PropertyPathExpression::Reverse(p)
        | PropertyPathExpression::ZeroOrMore(p)
        | PropertyPathExpression::OneOrMore(p)
        | PropertyPathExpression::ZeroOrOne(p) => path_reads(p, out),
        PropertyPathExpression::Sequence(paths) | PropertyPathExpression::Alternative(paths) => {
            for p in paths {
                path_reads(p, out);
            }
        }
        PropertyPathExpression::NegatedPropertySet(_) => out.push((None, None)),
    }
}

fn pattern_reads(t: &TriplePattern) -> Read<'_> {
    let predicate = match &t.predicate {
        NamedNodePattern::NamedNode(n) => Some(n.as_str()),
        NamedNodePattern::Variable(_) => None,
    };
    let class = match (predicate, &t.object) {
        (Some(RDF_TYPE), TermPattern::NamedNode(c)) => Some(c.as_str()),
        _ => None,
    };
    (predicate, class)
}

/// Gives `out` each variable `e` reads.
fn variables_of<'a>(e: &'a nrese_sparql_syntax::algebra::Expression, mut out: impl FnMut(&'a str)) {
    e.find(&mut |node| {
        if let Node::Expression(nrese_sparql_syntax::algebra::Expression::Variable(v)) = node {
            out(v.as_str());
        }
        // Variables of EXISTS patterns count too: a filter with one isn't over the row.
        if let Node::Pattern(GraphPattern::Bgp { patterns }) = node {
            for t in patterns {
                for term in [&t.subject, &t.object] {
                    if let TermPattern::Variable(v) = term {
                        out(v.as_str());
                    }
                }
            }
        }
        false
    });
}

/// The basic graph pattern under filters of `pattern`, if that is all it is, or if it is
/// groups of that kind side by side: a variable names one individual in all of them, so what
/// entails each group entails their union. Not where a group's filter reads a variable the
/// group doesn't bind, which the union may.
fn bgp_under_filters(pattern: &GraphPattern) -> Option<(Vec<TriplePattern>, HashSet<String>)> {
    match pattern {
        GraphPattern::Bgp { patterns } => Some((patterns.clone(), HashSet::new())),
        GraphPattern::Filter { expr, inner } => {
            let (patterns, mut filtered) = bgp_under_filters(inner)?;
            variables_of(expr, |v| {
                filtered.insert(v.to_owned());
            });
            Some((patterns, filtered))
        }
        GraphPattern::Join { inputs } => {
            let (mut patterns, mut filtered) = (Vec::new(), HashSet::new());
            for input in inputs {
                if !filters_its_own(input) {
                    return None;
                }
                let (own, read) = bgp_under_filters(input)?;
                patterns.extend(own);
                filtered.extend(read);
            }
            Some((patterns, filtered))
        }
        _ => None,
    }
}

/// Whether `group` is a basic graph pattern under filters that read its own variables only.
fn filters_its_own(mut group: &GraphPattern) -> bool {
    let mut read = HashSet::new();
    while let GraphPattern::Filter { expr, inner } = group {
        expr.on_used_variable(&mut |v| {
            read.insert(v);
        });
        group = inner;
    }
    group.on_in_scope_variable(|v| {
        read.remove(v);
    });
    matches!(group, GraphPattern::Bgp { .. }) && read.is_empty()
}

fn shape_of(query: &Query) -> Option<Shape> {
    let (pattern, ask) = match query {
        Query::Select { pattern, .. } => (pattern, false),
        Query::Ask { pattern, .. } => (pattern, true),
        _ => return None,
    };
    let mut p = pattern;
    let mut projected = None;
    loop {
        match p {
            GraphPattern::Distinct { inner } | GraphPattern::Reduced { inner } => p = inner,
            GraphPattern::Project { inner, variables } if projected.is_none() => {
                projected = Some(variables.clone());
                p = inner;
            }
            _ => break,
        }
    }
    let (patterns, filtered) = bgp_under_filters(p)?;
    let projected = match (ask, projected) {
        // An ASK's variables are all existential.
        (true, _) => Vec::new(),
        (false, Some(v)) => v,
        (false, None) => return None,
    };
    Some(Shape {
        patterns,
        filtered,
        projected,
        filter: p.find(&mut |n| matches!(n, Node::Pattern(GraphPattern::Filter { .. }))),
    })
}

fn pattern_of(query: &Query) -> &GraphPattern {
    match query {
        Query::Select { pattern, .. }
        | Query::Construct { pattern, .. }
        | Query::Describe { pattern, .. }
        | Query::Ask { pattern, .. } => pattern,
    }
}

/// What `query` reads, whether it is monotone, and its shape for the exact services.
pub(crate) fn analyse(query: &Query) -> Analysis {
    let pattern = pattern_of(query);
    let mut analysis = Analysis {
        shape: shape_of(query),
        answers: answer_variables(query),
        ..Analysis::default()
    };
    if matches!(query, Query::Describe { .. }) {
        analysis.not_monotone = Some("DESCRIBE");
    }
    // An ASK's projection, the parser's `SELECT *` under a `LIMIT` or `OFFSET` if any (an ASK
    // has no `DISTINCT`), returns no variable ([`answer_variables`]): the walk passes it to
    // `reaching` by no other name than its address, as one starting under it would skip the
    // slice above it.
    let mut ask = matches!(query, Query::Ask { .. }).then_some(pattern);
    while let Some(GraphPattern::Slice { inner, .. }) = ask {
        ask = Some(inner);
    }
    pattern.find(&mut |node| {
        match node {
            Node::Pattern(p) => {
                let op = match p {
                    GraphPattern::Bgp { patterns } => {
                        // A variable predicate can be owl:sameAs.
                        analysis.reflexive_same_as |= patterns.iter().any(|t| {
                            let same_as = match &t.predicate {
                                NamedNodePattern::NamedNode(p) => p.as_str() == OWL_SAME_AS,
                                NamedNodePattern::Variable(_) => true,
                            };
                            same_as && can_be_reflexive(t)
                        });
                        let reads = patterns.iter().map(|t| owned(pattern_reads(t)));
                        analysis.reads.extend(reads);
                        analysis.atoms.extend(patterns.iter().map(atom_of));
                        None
                    }
                    GraphPattern::Path { path, .. } => {
                        let mut steps = Vec::new();
                        path_reads(path, &mut steps);
                        // A step's ends are nodes the query doesn't fix: any can be one.
                        // A negated property set (no predicate) can read owl:sameAs.
                        analysis.reflexive_same_as |= steps
                            .iter()
                            .any(|(p, _)| p.is_none_or(|p| p == OWL_SAME_AS));
                        // A path's steps meet at nodes the query doesn't see.
                        analysis.atoms.extend(steps.iter().map(|step| {
                            let (predicate, class) = owned(*step);
                            Atom {
                                predicate,
                                class,
                                ends: [End::Step, End::Step],
                            }
                        }));
                        analysis.reads.extend(steps.into_iter().map(owned));
                        None
                    }
                    GraphPattern::Extend { bindings, .. } => {
                        for (_, expression) in bindings {
                            variables_of(expression, |v| {
                                analysis.computed.insert(v.to_owned());
                            });
                        }
                        None
                    }
                    _ => not_monotone(p),
                };
                if !ask.is_some_and(|a| std::ptr::eq(a, p)) {
                    reaching(p, &mut analysis.reaching);
                }
                if analysis.not_monotone.is_none() {
                    analysis.not_monotone = op;
                }
            }
            Node::Expression(nrese_sparql_syntax::algebra::Expression::Exists(_)) => {
                if analysis.not_monotone.is_none() {
                    analysis.not_monotone = Some("EXISTS");
                }
            }
            Node::Expression(_) => {}
        }
        false
    });
    analysis
}

/// The variables at which the node `p` may take a name to the answer or let one decide a
/// row, beside the answer variables ([`every_name`]): every one in its scope, or its
/// group's, wherever a solution's bindings count and not only that one exists, which is
/// under any node but a join, a union, a slice, `DISTINCT` and `REDUCED`. That is more than
/// the variables an expression reads, which keeps it a bound. (A subquery's and `VALUES`'
/// scope is the variables they give.) So a variable is existential, as in a conjunctive
/// query, only where it stands at the ends of triple patterns and path steps under those
/// nodes alone. Every node kind is decided here, with no default: a new one doesn't
/// compile until it is.
fn reaching(p: &GraphPattern, out: &mut HashSet<String>) {
    use GraphPattern as G;
    let scope: &GraphPattern = match p {
        G::Bgp { .. } | G::Path { .. } | G::Join { .. } | G::Union { .. } => return,
        G::Distinct { .. } | G::Reduced { .. } | G::Slice { .. } => return,
        G::Project { .. } | G::Values { .. } | G::Filter { .. } | G::Extend { .. } => p,
        G::OrderBy { .. } | G::LeftJoin { .. } | G::Minus { .. } | G::Lateral { .. } => p,
        G::Graph { .. } | G::Service { .. } => p,
        G::Group { inner, .. } => inner,
    };
    scope.on_in_scope_variable(|v| {
        out.insert(v.as_str().to_owned());
    });
}

/// The operator `p` is, where it isn't monotone (or isn't under entailment).
fn not_monotone(p: &GraphPattern) -> Option<&'static str> {
    match p {
        GraphPattern::LeftJoin { .. } => Some("OPTIONAL"),
        GraphPattern::Minus { .. } => Some("MINUS"),
        GraphPattern::Lateral { .. } => Some("LATERAL"),
        GraphPattern::Group { .. } => Some("an aggregate"),
        GraphPattern::Slice { .. } => Some("LIMIT or OFFSET"),
        GraphPattern::Graph { .. } => Some("GRAPH"),
        GraphPattern::Service { .. } => Some("SERVICE"),
        _ => None,
    }
}

/// The first operator of `query` under which a missing row can make a returned one
/// wrong: `EXISTS` and those [`not_monotone`] names but `GRAPH`, `SERVICE` and a slice
/// of an unordered answer, which only drop rows or read no inference (nor does
/// `DESCRIBE`). One walk that allocates nothing: every answer over a closure asks it.
pub(super) fn negation(query: &Query) -> Option<&'static str> {
    let mut found = None;
    pattern_of(query).find(&mut |node| {
        found = match node {
            Node::Pattern(GraphPattern::Slice { inner, .. }) if !ordered(inner) => None,
            Node::Pattern(GraphPattern::Graph { .. } | GraphPattern::Service { .. }) => None,
            Node::Pattern(p) => not_monotone(p),
            Node::Expression(nrese_sparql_syntax::algebra::Expression::Exists(_)) => Some("EXISTS"),
            Node::Expression(_) => None,
        };
        found.is_some()
    });
    found
}

/// Whether a read reads data while the store's default graph, where the inferred statements
/// are, is its active graph: surely, or maybe (surely is also maybe).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Reach {
    pub(crate) surely: bool,
    pub(crate) maybe: bool,
}

/// Which graph is active where a pattern stands, as far as the store's default graph goes.
#[derive(Clone, Copy)]
enum Active {
    /// Another graph.
    Other,
    /// A graph the evaluator may make the store's default graph.
    Maybe,
    /// The store's default graph.
    Default,
}

/// What [`reach`] reads of a request beside its query.
pub(crate) struct Dataset<'a> {
    /// Whether the dataset's default graph holds the store's.
    pub(crate) from_store: bool,
    /// The named graphs `GRAPH` may read, where the dataset lists them; `None`: every one.
    pub(crate) named: Option<&'a [nrese_rdf::NamedOrBlankNode]>,
    /// Whether the store answers over canonical equality, which reads a graph by its class's
    /// representative (`native::canonical`): another store's name for its default graph may
    /// be one.
    pub(crate) canonical: bool,
}

/// Where `query` reads data while the store's default graph is its active graph ([`Reach`]):
/// a triple pattern or a path there, or `DESCRIBE`'s own read of the resources it describes
/// in the dataset's default graph. It is active at the top where the dataset's default graph
/// holds the store's, and under a `GRAPH` naming it by another store's name for it
/// ([`nrese_sparql::compat`]), but under canonical equality, where every named `GRAPH` maybe
/// names it, by its class's representative, and the alias maybe names another graph.
/// Otherwise a named graph the dataset doesn't list reads nothing, and any other `GRAPH`
/// makes another graph active. A variable ranges over the dataset's named graphs only (none
/// where it lists none), which never hold the store's default graph
/// (`GraphSelector::AnyNamed`), except where the evaluator puts an outer solution's value in
/// its place (`native::substitute`): on
/// `LATERAL`'s right and in `EXISTS` and `NOT EXISTS`, a value naming the store's default
/// graph makes it active, so there the graph is maybe the store's. `SERVICE` maybe reads the
/// active graph: the store's own vector search (`nrv:search`) does, another endpoint reads
/// none of the store's graphs. Subqueries, `OPTIONAL`, `MINUS` and `UNION` read in
/// the graph active where they stand. A run enters a `GRAPH` other than the alias only where
/// the store holds a graph it names, which the query doesn't tell: the alias under one reads
/// the store's default graph maybe, never surely. One walk, by recursion as deep as the parser
/// built the query, ended once a read surely reaches it.
pub(crate) fn reach(query: &Query, dataset: &Dataset<'_>) -> Reach {
    let top = if dataset.from_store {
        Active::Default
    } else {
        Active::Other
    };
    let mut reach = Reach::default();
    if matches!(query, Query::Describe { .. }) {
        read(top, &mut reach);
    }
    let at = At {
        active: top,
        substituted: false,
        entered: false,
    };
    reach_at(Node::Pattern(pattern_of(query)), at, dataset, &mut reach);
    reach
}

/// Where a node stands in [`reach`]'s walk: the graph active there, whether an outer
/// solution's values are put in there, and whether it is under a `GRAPH` other than the alias.
#[derive(Clone, Copy)]
struct At {
    active: Active,
    substituted: bool,
    entered: bool,
}

/// A data read where `active` is active.
fn read(active: Active, reach: &mut Reach) {
    match active {
        Active::Other => {}
        Active::Maybe => reach.maybe = true,
        Active::Default => {
            *reach = Reach {
                surely: true,
                maybe: true,
            }
        }
    }
}

/// [`reach`] of `node`, standing `at`.
fn reach_at(node: Node<'_>, at: At, dataset: &Dataset<'_>, reach: &mut Reach) {
    use nrese_sparql_syntax::algebra::Expression;
    if reach.surely {
        return;
    }
    let substituted = At {
        substituted: true,
        ..at
    };
    // Every pattern and expression is named, none by a wildcard: one added to the algebra
    // fails to compile here until its reading is decided, never counts as reading nothing.
    let pattern = match node {
        Node::Pattern(pattern) => pattern,
        Node::Expression(Expression::Exists(pattern)) => {
            reach_at(Node::Pattern(pattern), substituted, dataset, reach);
            return;
        }
        // Terms and operators read no data; their operands are walked.
        Node::Expression(
            expression @ (Expression::NamedNode(_)
            | Expression::Literal(_)
            | Expression::Variable(_)
            | Expression::Bound(_)
            | Expression::Or(..)
            | Expression::And(..)
            | Expression::Equal(..)
            | Expression::SameTerm(..)
            | Expression::Greater(..)
            | Expression::GreaterOrEqual(..)
            | Expression::Less(..)
            | Expression::LessOrEqual(..)
            | Expression::In(..)
            | Expression::Add(..)
            | Expression::Subtract(..)
            | Expression::Multiply(..)
            | Expression::Divide(..)
            | Expression::UnaryPlus(..)
            | Expression::UnaryMinus(..)
            | Expression::Not(..)
            | Expression::If(..)
            | Expression::Coalesce(..)
            | Expression::FunctionCall(..)),
        ) => {
            expression.each_child(&mut |child| reach_at(child, at, dataset, reach));
            return;
        }
    };
    match pattern {
        GraphPattern::Bgp { patterns } => {
            if !patterns.is_empty() {
                read(at.active, reach);
            }
        }
        GraphPattern::Path { .. } => read(at.active, reach),
        // Constants only.
        GraphPattern::Values { .. } => {}
        // The store's own endpoint (`nrv:search`) reads the active graph, another endpoint none
        // of the store's graphs: maybe a read there, never surely.
        GraphPattern::Service { .. } => {
            if !matches!(at.active, Active::Other) {
                reach.maybe = true;
            }
        }
        GraphPattern::Graph { name, inner, .. } => {
            let alias = matches!(name, NamedNodePattern::NamedNode(n)
                if nrese_sparql::compat::names_default_graph(n.as_str()));
            let active = match name {
                // The alias too: its class's representative may be another graph.
                NamedNodePattern::NamedNode(_) if dataset.canonical => Active::Maybe,
                // Under a graph the run may never enter.
                NamedNodePattern::NamedNode(_) if alias && at.entered => Active::Maybe,
                NamedNodePattern::NamedNode(_) if alias => Active::Default,
                NamedNodePattern::NamedNode(n) if !lists(dataset, n.as_str()) => return,
                NamedNodePattern::Variable(_) if at.substituted => Active::Maybe,
                // Over no named graph it enters nothing.
                NamedNodePattern::Variable(_) if dataset.named.is_some_and(<[_]>::is_empty) => {
                    return;
                }
                _ => Active::Other,
            };
            let entered = at.entered || !alias;
            let at = At {
                active,
                entered,
                ..at
            };
            reach_at(Node::Pattern(inner), at, dataset, reach);
        }
        GraphPattern::Lateral { left, right } => {
            reach_at(Node::Pattern(left), at, dataset, reach);
            reach_at(Node::Pattern(right), substituted, dataset, reach);
        }
        // They read in the graph active where they stand, through their children.
        GraphPattern::Join { .. }
        | GraphPattern::LeftJoin { .. }
        | GraphPattern::Filter { .. }
        | GraphPattern::Union { .. }
        | GraphPattern::Extend { .. }
        | GraphPattern::Minus { .. }
        | GraphPattern::OrderBy { .. }
        | GraphPattern::Project { .. }
        | GraphPattern::Distinct { .. }
        | GraphPattern::Reduced { .. }
        | GraphPattern::Slice { .. }
        | GraphPattern::Group { .. } => {
            pattern.each_child(&mut |child| reach_at(child, at, dataset, reach));
        }
    }
}

/// Whether `GRAPH <iri>` may read a graph of `dataset`: every named graph where it lists none.
fn lists(dataset: &Dataset<'_>, iri: &str) -> bool {
    dataset.named.is_none_or(|named| {
        named
            .iter()
            .any(|g| matches!(g, nrese_rdf::NamedOrBlankNode::NamedNode(g) if g.as_str() == iri))
    })
}

/// The first value `query` matches against the data by its spelling, where it may be a
/// typed literal: a literal that is no string (simple or language-tagged) at a pattern's or
/// a path's end; or a variable at such an end, anywhere in the query, that `VALUES` binds to
/// such a literal or a `BIND` (a projection's `(… AS ?v)` too) binds to anything but an IRI
/// or a string constant, a computed value or a copy included. A number, a date or any
/// other typed value has more than one spelling (`"2"`, `"+2"`, `"02"`). The store keeps
/// each as written and matches by spelling, while the regime's answers go by value (SPARQL
/// 1.1 Entailment §7.2). One walk; it allocates for the variables it meets, once per query
/// ([`Reads`]).
pub(super) fn typed_constant(query: &Query) -> Option<String> {
    use nrese_sparql_syntax::{algebra::Expression, term::GroundTerm};
    let typed = |l: &nrese_rdf::Literal| (!l.is_plain()).then(|| l.to_string());
    let (mut found, mut bound, mut ends) = (None, Vec::new(), HashSet::new());
    pattern_of(query).find(&mut |node| {
        let mut end = |t: &TermPattern| match t {
            TermPattern::Literal(l) => typed(l),
            TermPattern::Variable(v) => {
                ends.insert(v.as_str().to_owned());
                None
            }
            _ => None,
        };
        let mut bind = |v: &Variable, what: Option<String>| {
            bound.extend(what.map(|c| (v.as_str().to_owned(), c)));
        };
        found = match node {
            Node::Pattern(GraphPattern::Bgp { patterns }) => patterns
                .iter()
                .find_map(|t| end(&t.subject).or_else(|| end(&t.object))),
            Node::Pattern(GraphPattern::Path {
                subject, object, ..
            }) => end(subject).or_else(|| end(object)),
            Node::Pattern(GraphPattern::Values {
                variables,
                bindings,
            }) => {
                for row in bindings {
                    for (v, value) in variables.iter().zip(row) {
                        if let Some(GroundTerm::Literal(l)) = value {
                            bind(v, typed(l));
                        }
                    }
                }
                None
            }
            Node::Pattern(GraphPattern::Extend { bindings, .. }) => {
                for (v, value) in bindings {
                    bind(
                        v,
                        match value {
                            Expression::Literal(l) => typed(l),
                            Expression::NamedNode(_) => None,
                            _ => Some(format!("the value it computes for ?{}", v.as_str())),
                        },
                    );
                }
                None
            }
            _ => None,
        };
        found.is_some()
    });
    found.or_else(|| {
        bound
            .into_iter()
            .find(|(v, _)| ends.contains(v))
            .map(|(_, c)| c)
    })
}

/// The data values `query` compares by term: each variable or blank node shared across
/// pattern positions, or used once and bound by `VALUES` or `BIND` (a join), or
/// at one that a `DISTINCT` or `REDUCED` returns by its own projection, `GROUP BY` groups or
/// a `DISTINCT` aggregate reads (or an alias `(?n AS ?m)` of one under `DISTINCT` or `GROUP
/// BY`, which the walk meets first); nodes read through a reversed or zero-step path;
/// and each string constant at an object end (a stored `"Rex"^^xsd:token` is
/// `"Rex"` to OWL 2). What it is, and the predicates it is read through: a pattern's, or a
/// path's own (`None`, any: a variable predicate, a negated set, or a path that can match
/// zero steps, whose ends are every term of the graph). The store compares terms, the regime
/// values. Every compared end counts for equality and restricted reads. Only where two values
/// can meet does it carry predicates: at two places that can hold a literal (an object, a path's
/// end, the literal a text or a vector search finds), or at one that is bound, returned under `DISTINCT` or
/// grouped; no other subject, predicate or graph name is a literal. A FILTER that compares values
/// does so by value and adds no spelling comparison. One walk per query ([`Reads`]), which every
/// read's status takes: only what is returned is copied from the query.
pub(super) type SpellingComparisons = Vec<(String, Vec<Option<String>>)>;

/// The names and literals at the ends of each path that can match zero steps as it is written: the
/// parts of a sequence, which the parser joins through made variables, are one path.
pub(super) type NoStepEnds = Vec<Vec<Term>>;

/// A place of a variable or (`true`) a blank node, by its name; and what a literal there is read
/// through, by its range in the walk's list: `None` where none can stand.
type Place<'a> = ((bool, &'a str), Option<Range<usize>>);

pub(super) fn compared_values<'a>(query: &'a Query) -> (SpellingComparisons, NoStepEnds) {
    use nrese_sparql_syntax::algebra::{AggregateExpression::*, Expression};
    // The predicates read, one after another: a place names its own by their range here.
    let mut read: Vec<Option<&'a str>> = Vec::new();
    let mut ends: Vec<Place<'a>> = Vec::new();
    let (mut grouped, mut bound, mut deduped) = (HashSet::new(), HashSet::new(), HashSet::new());
    let (mut distinct, mut all, mut marks, mut written) = (false, false, Vec::new(), Vec::new());
    pattern_of(query).find(&mut |node| {
        // `p`: what a literal there is read through; `None` where none can stand.
        let mut end = |t: &'a TermPattern, p: Option<Range<usize>>| match t {
            TermPattern::Variable(v) => ends.push(((false, v.as_str()), p)),
            TermPattern::BlankNode(b) => ends.push(((true, b.as_str()), p)),
            TermPattern::Literal(l) if l.is_plain() => {
                marks.extend(p.map(|p| (format!("the string {l}"), p)))
            }
            // A name, a typed constant ([`typed_constant`]'s) or a quoted triple: no value
            // compared here.
            TermPattern::NamedNode(_) | TermPattern::Literal(_) | TermPattern::Triple(_) => {}
        };
        match node {
            Node::Pattern(GraphPattern::Bgp { patterns }) => {
                for t in patterns {
                    let (at, predicate) = (read.len(), pattern_reads(t).0);
                    read.push(predicate);
                    let found = predicate.is_some_and(nrese_sparql::finds_literal);
                    end(&t.subject, found.then_some(at..at));
                    end(&t.object, Some(at..at + 1));
                    written.extend(PathPart::of(false, [&t.subject, &t.object]));
                }
                ends.extend(patterns.iter().filter_map(|t| match &t.predicate {
                    NamedNodePattern::Variable(v) => Some(((false, v.as_str()), None)),
                    NamedNodePattern::NamedNode(_) => None,
                }));
            }
            Node::Pattern(GraphPattern::Path {
                subject,
                path,
                object,
            }) => {
                let at = read.len();
                let can_stop_at_start = path.can_match_zero();
                let can_step_back = reversed(path);
                if can_stop_at_start {
                    read.push(None);
                } else {
                    let mut steps = Vec::new();
                    path_reads(path, &mut steps);
                    read.extend(steps.into_iter().map(|(p, _)| p));
                }
                let through = at..read.len();
                end(
                    subject,
                    (can_stop_at_start || can_step_back).then(|| through.clone()),
                );
                end(object, Some(through.clone()));
                written.extend(PathPart::of(can_stop_at_start, [subject, object]));
                if can_stop_at_start {
                    marks.push(("a path that can match zero steps".to_owned(), through));
                } else if can_step_back {
                    let what = "a node inside or at the start of a path with a reversed step";
                    marks.push((what.to_owned(), through));
                }
            }
            Node::Pattern(GraphPattern::Graph {
                name: NamedNodePattern::Variable(v),
                ..
            }) => ends.push(((false, v.as_str()), None)),
            Node::Pattern(GraphPattern::Values { variables, .. }) => {
                bound.extend(variables.iter().map(|v| v.as_str()));
            }
            Node::Pattern(GraphPattern::Extend { bindings, .. }) => {
                for (v, e) in bindings.iter().map(|(v, e)| (v.as_str(), e)) {
                    let alias = distinct || deduped.contains(v) || grouped.contains(v);
                    if alias && let Expression::Variable(n) = e {
                        grouped.insert(n.as_str());
                    }
                    bound.insert(v);
                }
            }
            Node::Pattern(GraphPattern::Distinct { inner } | GraphPattern::Reduced { inner }) => {
                // What it returns: its projection; every end where no projection is under it.
                if let GraphPattern::Project { variables, .. } = &**inner {
                    deduped.extend(variables.iter().map(|v| v.as_str()));
                } else {
                    distinct = true;
                }
            }
            Node::Pattern(GraphPattern::Group {
                variables,
                aggregates,
                ..
            }) => {
                grouped.extend(variables.iter().map(|v| v.as_str()));
                for (_, aggregate) in aggregates {
                    match aggregate {
                        CountSolutions { distinct } => all |= *distinct,
                        FunctionCall { expr, distinct, .. } if *distinct => {
                            variables_of(expr, |v| {
                                grouped.insert(v);
                            })
                        }
                        // Over every value as it comes: no two compared.
                        FunctionCall { .. } => {}
                    }
                }
            }
            // These compare terms at the ends recorded above (a join, LATERAL, OPTIONAL,
            // MINUS: on shared variables), by value (FILTER, `=`, IN, a left join's condition,
            // ORDER BY; `sameTerm` by term, as it means to), or not at all (UNION, GRAPH, a
            // projection, which DISTINCT reads above, a slice; SERVICE's are the remote's).
            Node::Pattern(
                GraphPattern::Join { .. }
                | GraphPattern::LeftJoin { .. }
                | GraphPattern::Lateral { .. }
                | GraphPattern::Filter { .. }
                | GraphPattern::Union { .. }
                | GraphPattern::Graph { .. }
                | GraphPattern::Minus { .. }
                | GraphPattern::OrderBy { .. }
                | GraphPattern::Project { .. }
                | GraphPattern::Slice { .. }
                | GraphPattern::Service { .. },
            )
            | Node::Expression(_) => {}
        }
        false
    });
    let copied = |p: Range<usize>| read[p].iter().map(|p| p.map(str::to_owned));
    ends.sort_by_key(|(name, _)| *name);
    let mut compared: Vec<_> = ends
        .chunk_by(|(a, _), (b, _)| a == b)
        .filter_map(|places| {
            let (blank, v) = places[0].0;
            let bound = !blank && bound.contains(v);
            let returned = distinct || (!blank && deduped.contains(v));
            let grouped = all || (!blank && grouped.contains(v));
            let what = if places.len() > 1 || bound {
                "a join on"
            } else if returned {
                "DISTINCT over"
            } else if grouped {
                "GROUP BY or DISTINCT over"
            } else {
                return None;
            };
            let through = places.iter().filter_map(|(_, p)| p.clone());
            let meets = bound || returned || grouped || through.clone().count() > 1;
            let through = through.filter(|_| meets).flat_map(copied).collect();
            let label = if blank { "_:" } else { "" };
            Some((format!("{what} ?{label}{v}"), through))
        })
        .collect();
    compared.extend(
        marks
            .into_iter()
            .map(|(what, p)| (what, copied(p).collect())),
    );
    compared.sort();
    (compared, no_step_ends(written))
}

/// A path, or a part of a sequence: the made variables at its ends, by which the parser joins the
/// parts, whether it can match zero steps, and what its other ends name.
struct PathPart {
    joins: Vec<String>,
    no_step: bool,
    named: Vec<Term>,
}

impl PathPart {
    /// `None` for a triple pattern or a path that takes a step and is no part of a sequence.
    fn of(no_step: bool, ends: [&TermPattern; 2]) -> Option<Self> {
        let made = |end: &TermPattern| match end {
            TermPattern::Variable(v) => {
                nrese_sparql_syntax::internal::path_spelling(v).map(str::to_owned)
            }
            _ => None,
        };
        let joins: Vec<String> = ends.into_iter().filter_map(made).collect();
        (no_step || !joins.is_empty()).then(|| Self {
            joins,
            no_step,
            named: ends.into_iter().filter_map(constant).collect(),
        })
    }
}

/// [`NoStepEnds`] of `parts`: a sequence can match zero steps where each of its parts can.
fn no_step_ends(parts: Vec<PathPart>) -> NoStepEnds {
    let roots = nrese_sparql::plan::components(parts.iter().map(|part| &part.joins[..]));
    let mut whole: Vec<Option<Vec<Term>>> = parts.iter().map(|_| Some(Vec::new())).collect();
    for (&root, part) in roots.iter().zip(parts) {
        match &mut whole[root] {
            Some(named) if part.no_step => named.extend(part.named),
            path => *path = None,
        }
    }
    let first = whole
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| roots[i] == i);
    first.filter_map(|(_, named)| named).collect()
}

/// The term a pattern's end names, if it names one.
fn constant(end: &TermPattern) -> Option<Term> {
    match end {
        TermPattern::NamedNode(n) => Some(n.clone().into()),
        TermPattern::Literal(l) => Some(l.clone().into()),
        TermPattern::Variable(_) | TermPattern::BlankNode(_) | TermPattern::Triple(_) => None,
    }
}

/// Whether `path` has a reversed step (`^p`, `!(^p)`) anywhere, under `*`, `+`, `?`, `|` or
/// `/`: a node inside it or its start can then be a data value, as its end can (a node is
/// one only before a reversed step: a forward step starts at a subject).
fn reversed(path: &PropertyPathExpression) -> bool {
    use PropertyPathExpression as P;
    match path {
        P::Reverse(_) => true,
        P::NamedNode(_) | P::NegatedPropertySet(_) => false,
        P::Sequence(paths) | P::Alternative(paths) => paths.iter().any(reversed),
        P::ZeroOrMore(p) | P::OneOrMore(p) | P::ZeroOrOne(p) => reversed(p),
    }
}

/// Whether `iri` is in a reserved namespace, rdf:, rdfs: or owl:, whose entailed statements
/// no closure, rewriting or bound holds in full.
fn reserved(iri: &str) -> bool {
    [
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
        "http://www.w3.org/2000/01/rdf-schema#",
        "http://www.w3.org/2002/07/owl#",
    ]
    .iter()
    .any(|ns| iri.starts_with(ns))
}

/// The first IRI outside the [`reserved`] namespaces that `query` names as a pattern's
/// subject or object and `held` says the data doesn't hold.
pub(super) fn named_outside(query: &Query, held: impl Fn(&str) -> bool) -> Option<String> {
    let mut found = None;
    pattern_of(query).find(&mut |node| {
        let ends = match node {
            Node::Pattern(GraphPattern::Bgp { patterns }) => patterns
                .iter()
                .flat_map(|t| [&t.subject, &t.object])
                .collect(),
            Node::Pattern(GraphPattern::Path {
                subject, object, ..
            }) => vec![subject, object],
            _ => Vec::new(),
        };
        found = ends.into_iter().find_map(|end| match end {
            TermPattern::NamedNode(n) if !reserved(n.as_str()) && !held(n.as_str()) => {
                Some(n.as_str().to_owned())
            }
            _ => None,
        });
        found.is_some()
    });
    found
}

/// The first read of `query` that may miss entailed rows wherever it is answered (default
/// deny): any but a predicate outside the [`reserved`] namespaces or `rdf:type` with a
/// class constant outside them. A variable predicate, a negated property set and DESCRIBE
/// read every predicate. On the bounds' path (`bounds`), one more read may be complete:
/// see [`denied_read`]. One walk that allocates only for what it finds.
pub(super) fn denied(query: &Query, bounds: bool) -> Option<String> {
    if matches!(query, Query::Describe { .. }) {
        return Some("every predicate of what DESCRIBE names".to_owned());
    }
    let mut found = None;
    pattern_of(query).find(&mut |node| {
        found = match node {
            Node::Pattern(GraphPattern::Bgp { patterns }) => {
                patterns.iter().find_map(|t| match &t.predicate {
                    NamedNodePattern::NamedNode(p) => {
                        denied_read(p.as_str(), Some((&t.subject, &t.object)), bounds)
                    }
                    NamedNodePattern::Variable(_) => Some("a variable predicate".to_owned()),
                })
            }
            Node::Pattern(GraphPattern::Path { path, .. }) => denied_path(path),
            _ => None,
        };
        found.is_some()
    });
    found
}

fn denied_path(path: &PropertyPathExpression) -> Option<String> {
    use PropertyPathExpression as P;
    match path {
        P::NamedNode(n) => denied_read(n.as_str(), None, false),
        P::Reverse(p) | P::ZeroOrMore(p) | P::OneOrMore(p) | P::ZeroOrOne(p) => denied_path(p),
        P::Sequence(paths) | P::Alternative(paths) => paths.iter().find_map(denied_path),
        P::NegatedPropertySet(_) => Some("a negated property set".to_owned()),
    }
}

/// What the patterns and paths in `pattern` read, those in `EXISTS` and subqueries included: the
/// predicate (`None`: any), and the class of an `rdf:type` read that names one.
pub(crate) fn reads_of(pattern: &GraphPattern) -> Vec<(Option<String>, Option<String>)> {
    let mut reads = Vec::new();
    pattern.find(&mut |node| {
        match node {
            Node::Pattern(GraphPattern::Bgp { patterns }) => {
                reads.extend(patterns.iter().map(pattern_reads));
            }
            Node::Pattern(GraphPattern::Path { path, .. }) => path_reads(path, &mut reads),
            _ => {}
        }
        false
    });
    reads
}

/// The predicates `query` reads, by [`analyse`]'s steps but its own walk (no shape built),
/// each once, `None` for any (a variable predicate, a negated property set, DESCRIBE),
/// `rdf:type` aside: no annotation is a class assertion.
pub(super) fn predicates(query: &Query) -> Vec<Option<String>> {
    let mut reads = Vec::new();
    if matches!(query, Query::Describe { .. }) {
        reads.push((None, None));
    }
    reads.extend(reads_of(pattern_of(query)));
    let reads = reads.into_iter().map(|(p, _)| p);
    let mut reads: Vec<_> = reads.filter(|p| *p != Some(RDF_TYPE)).collect();
    reads.sort_unstable();
    reads.dedup();
    reads.into_iter().map(|p| p.map(str::to_owned)).collect()
}

/// [`denied`] for a read of `predicate` between `ends` (`None`: a path step's, which the
/// query doesn't name). What may be complete, each by its argument:
/// - a predicate outside the [`reserved`] namespaces, and `rdf:type` with a class constant
///   outside them: their entailed statements are facts about individuals, which the bounds
///   bound and a closure holds for its profile;
/// - on the bounds' path only, `owl:sameAs` between two different constant IRIs: U1
///   bounds equality between the individuals it reasons about as it bounds their other
///   facts, so the bounds decide it; the pair neither bound holds, eq-ref's reflexive one,
///   needs one term at both ends. Only where U1 types both as individuals
///   ([`untyped_same_as`]).
fn denied_read(
    predicate: &str,
    ends: Option<(&TermPattern, &TermPattern)>,
    bounds: bool,
) -> Option<String> {
    match (predicate, ends) {
        (p, _) if !reserved(p) => None,
        (RDF_TYPE, Some((_, TermPattern::NamedNode(c)))) if !reserved(c.as_str()) => None,
        (RDF_TYPE, Some((_, TermPattern::NamedNode(c)))) => {
            Some(format!("rdf:type <{}>", c.as_str()))
        }
        (RDF_TYPE, _) => Some("rdf:type of a class it doesn't name".to_owned()),
        (OWL_SAME_AS, Some((TermPattern::NamedNode(a), TermPattern::NamedNode(b))))
            if bounds && a != b =>
        {
            None
        }
        (p, _) => Some(format!("<{p}>")),
    }
}

/// The first `owl:sameAs` read [`denied_read`] allows on the bounds' path with a constant
/// that `view`'s upper bound doesn't type as `owl:Thing`: U1 types the individuals it
/// reasons about so, and a term it doesn't (outside the data, or only a class or property
/// name) may be entailed equal to another where the ontology allows one individual only
/// (`owl:Thing ⊑ {:a}`), though neither bound says so. On the RL route no upper bound is
/// built: denied there (that an OWL 2 RL ontology can't force one individual isn't argued).
pub(super) fn untyped_same_as(
    query: &Query,
    view: &View,
    deadline: Option<std::time::Instant>,
    cancellation: &CancellationToken,
) -> StoreResult<Result<Option<String>, &'static str>> {
    let has_upper = view.has_upper() && !view.rules;
    let id = |iri: &str| view.lower.lookup(NamedNodeRef::new_unchecked(iri).into());
    let stop = || cancellation.is_cancelled();
    let untyped = |n: &str| -> StoreResult<Result<bool, &'static str>> {
        if !has_upper {
            return Ok(Ok(true));
        }
        let (Some(s), Some(p), Some(o)) = (id(n), id(RDF_TYPE), id(OWL_THING)) else {
            return Ok(Ok(true));
        };
        match view
            .upper_exists_until(Some(s), p, Some(o), deadline, Some(&stop))
            .expect("has_upper")
        {
            Ok(exists) => Ok(Ok(!exists)),
            Err(err) => Ok(Err(super::upper_error(err, cancellation)?)),
        }
    };
    let mut found: StoreResult<Result<Option<String>, &'static str>> = Ok(Ok(None));
    pattern_of(query).find(&mut |node| {
        if let Node::Pattern(GraphPattern::Bgp { patterns }) = node {
            for t in patterns {
                if let (
                    TermPattern::NamedNode(a),
                    NamedNodePattern::NamedNode(p),
                    TermPattern::NamedNode(b),
                ) = (&t.subject, &t.predicate, &t.object)
                    && p.as_str() == OWL_SAME_AS
                {
                    for n in [a.as_str(), b.as_str()] {
                        match untyped(n) {
                            Ok(Ok(true)) => {
                                found = Ok(Ok(Some(format!(
                                    "<{OWL_SAME_AS}> of <{n}>, which no upper bound types"
                                ))));
                                return true;
                            }
                            Ok(Ok(false)) => {}
                            Ok(Err(why)) => {
                                found = Ok(Err(why));
                                return true;
                            }
                            Err(err) => {
                                found = Err(err);
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    });
    found
}

/// The class or property of the first atom that may hold of every element, so that every name
/// of the ontology may answer it in an individual's place (SPARQL 1.1 Entailment Regimes §7.2,
/// (C2)), where the store answers only for the individuals it reasons about: U1's own element
/// for every element (`u1:domain`) has the atom's fact at an end that is an answer variable or
/// a name U1 doesn't type as `owl:Thing` (a class or property name, or one the data hasn't;
/// U1 so types every individual it reasons about, as [`untyped_same_as`] reads it). With it,
/// whether an atom does so at a name: then a row of the answer variables can't pose it.
pub(super) fn every_name(
    q: &Analysis,
    view: &View,
    deadline: Option<std::time::Instant>,
    cancellation: &CancellationToken,
) -> StoreResult<Result<Option<(String, bool)>, &'static str>> {
    if !view.has_upper() {
        return Ok(Ok(None));
    }
    let id = |iri: &str| view.lower.lookup(NamedNodeRef::new_unchecked(iri).into());
    let Some(domain) = id(&nrese_dl::internal::u1("domain")) else {
        return Ok(Ok(None));
    };
    let stop = || cancellation.is_cancelled();
    let any = |s, p, o| -> StoreResult<Result<bool, &'static str>> {
        match view
            .upper_exists_until(s, p, o, deadline, Some(&stop))
            .expect("has_upper")
        {
            Ok(exists) => Ok(Ok(exists)),
            Err(err) => Ok(Err(super::upper_error(err, cancellation)?)),
        }
    };
    let typed = |n: &str| -> StoreResult<Result<bool, &'static str>> {
        match (id(n), id(RDF_TYPE), id(OWL_THING)) {
            (Some(s), Some(p), Some(o)) => any(Some(s), p, Some(o)),
            _ => Ok(Ok(false)),
        }
    };
    // An open end: `Some(true)` at a name, or at a variable that reaches the answer only
    // through an expression (one row of the answer variables can't pose either).
    let open = |end: &End, fact: bool| -> StoreResult<Result<Option<bool>, &'static str>> {
        Ok(Ok(match end {
            End::Var(v) if fact && q.answers.as_ref().is_some_and(|a| a.contains(v)) => Some(false),
            End::Var(v) => (fact && q.reaching.contains(v)).then_some(true),
            End::Term(Some(n)) => match fact {
                false => None,
                true => match typed(n)? {
                    Ok(typed) => (!typed).then_some(true),
                    Err(why) => return Ok(Err(why)),
                },
            },
            End::Step => fact.then_some(true),
            End::Term(None) | End::Hidden => None,
        }))
    };
    let mut found: Option<(&str, bool)> = None;
    for atom in &q.atoms {
        let Some(predicate) = atom.predicate.as_deref() else {
            continue;
        };
        let class = atom.class.as_deref();
        let Some(p) = id(predicate) else {
            continue;
        };
        // A class the store has no id for has no fact.
        let c = match class {
            Some(class) => match id(class) {
                Some(id) => Some(id),
                None => continue,
            },
            None => None,
        };
        let subject_fact = match any(Some(domain), p, c)? {
            Ok(fact) => fact,
            Err(why) => return Ok(Err(why)),
        };
        let subject = match open(&atom.ends[0], subject_fact)? {
            Ok(subject) => subject,
            Err(why) => return Ok(Err(why)),
        };
        let object_fact = match class.is_none() {
            false => false,
            true => match any(None, p, Some(domain))? {
                Ok(fact) => fact,
                Err(why) => return Ok(Err(why)),
            },
        };
        let object = match open(&atom.ends[1], object_fact)? {
            Ok(object) => object,
            Err(why) => return Ok(Err(why)),
        };
        let Some(named) = subject.max(object) else {
            continue;
        };
        let what = class.unwrap_or(predicate);
        found = Some(match found {
            None => (what, named),
            Some((first, prev)) => (first, prev || named),
        });
    }
    Ok(Ok(found.map(|(what, named)| (what.to_owned(), named))))
}

/// Whether `pattern`, under its projection, is ordered: then a slice of it keeps the
/// first rows, which a missing row can change.
fn ordered(mut pattern: &GraphPattern) -> bool {
    loop {
        match pattern {
            GraphPattern::Project { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner } => pattern = inner,
            GraphPattern::OrderBy { .. } => return true,
            _ => return false,
        }
    }
}

/// The vocabulary the bounds don't cover: U1 bounds facts about individuals (class
/// memberships, property values, equality); entailed schema statements (subclass,
/// equivalence, subproperty, disjointness axioms as triples) are classification's. A
/// variable predicate reads them too.
pub(super) fn unbounded(analysis: &Analysis) -> Option<String> {
    analysis
        .reads
        .iter()
        .find_map(|(predicate, _)| match predicate {
            None => Some("a variable predicate".to_owned()),
            Some(p) if p == RDF_TYPE || p == OWL_SAME_AS => None,
            Some(p) if reserved(p) => Some(format!("<{p}>")),
            Some(_) => None,
        })
}

/// Whether every predicate and class `analysis` reads has no fact in U1 beyond L.
pub(super) fn closed(analysis: &Analysis, view: &View, snapshot: &Snapshot) -> bool {
    // The RL route: the RL closure is complete for an OWL 2 RL ontology, but for the
    // reflexive owl:sameAs it leaves out (`Analysis::reflexive_same_as`, asked first).
    if view.rules {
        return true;
    }
    // U1 that doesn't cover every axiom bounds nothing: its gap may miss predicates.
    view.unavailable.is_none() && no_gap(analysis, view, snapshot)
}

/// Whether U1 has no fact beyond L on what `analysis` reads: no candidate, whether or not U1
/// bounds the answers ([`closed`] says where it does).
pub(super) fn no_gap(analysis: &Analysis, view: &View, snapshot: &Snapshot) -> bool {
    if !view.has_upper() {
        return false;
    }
    let id = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    let any = view.gap_classes.is_empty() && view.gap_predicates.is_empty();
    analysis.reads.iter().all(|(predicate, class)| {
        let Some(predicate) = predicate else {
            return any;
        };
        if predicate == RDF_TYPE {
            return match class {
                Some(c) => id(c).is_none_or(|c| !view.gap_classes.contains(&c.raw())),
                None => view.gap_classes.is_empty(),
            };
        }
        id(predicate).is_none_or(|p| !view.gap_predicates.contains(&p.raw()))
    })
}

/// Whether U1's facts beyond L on what a monotone query reads all put a Skolem constant
/// where the query has a term or an answer variable. Then an answer over U1 that L lacks
/// has a Skolem constant in it, which is never an answer: L's answers are the certain
/// ones (U1 contains them all where the data is consistent). The predicates are open,
/// but only through individuals no answer names (LUBM's existentials).
pub(super) fn closed_for_answers(analysis: &Analysis, view: &View, snapshot: &Snapshot) -> bool {
    view.unavailable.is_none() && no_named_gap(analysis, view, snapshot)
}

/// Whether every answer over U1 that L lacks has a Skolem constant in it: no candidate,
/// whether or not U1 bounds the answers ([`closed_for_answers`] says where it does).
pub(super) fn no_named_gap(analysis: &Analysis, view: &View, snapshot: &Snapshot) -> bool {
    if !view.has_upper() || analysis.not_monotone.is_some() {
        return false;
    }
    let Some(answers) = &analysis.answers else {
        return false;
    };
    let safe = |end: &End| match end {
        End::Term(_) => true,
        End::Var(v) => answers.contains(v) && !analysis.computed.contains(v),
        End::Hidden | End::Step => false,
    };
    let id = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    analysis.atoms.iter().all(|atom| {
        let Some(predicate) = &atom.predicate else {
            return false;
        };
        let (gap, named) = if predicate == RDF_TYPE {
            match &atom.class {
                Some(c) => id(c).map_or((false, false), |c| {
                    (
                        view.gap_classes.contains(&c.raw()),
                        view.named_gap_classes.contains(&c.raw()),
                    )
                }),
                // Any class: U1's own among them.
                None => (true, !view.named_gap_classes.is_empty()),
            }
        } else {
            id(predicate).map_or((false, false), |p| {
                (
                    view.gap_predicates.contains(&p.raw()),
                    view.named_gap_predicates.contains(&p.raw()),
                )
            })
        };
        !gap || (!named && atom.ends.iter().all(safe))
    })
}

/// In debug builds, what [`closed_for_answers`] claims: U1's answers without a Skolem
/// constant are L's.
#[cfg(debug_assertions)]
pub(super) fn check_closed_for_answers(
    view: &View,
    prepared: &PreparedQuery,
    settings: &crate::query_executor::StoreSettings,
    cancellation: &CancellationToken,
    memory: &nrese_exec::Envelope,
) -> StoreResult<Answers> {
    use crate::query_executor::evaluate_bound;
    let lower = evaluate_bound(&view.lower, prepared, settings, cancellation, memory)?;
    let stop = || cancellation.is_cancelled();
    let upper = match view
        .upper_snapshot_until(prepared.deadline(), Some(&stop))
        .expect("closed_for_answers needs U1")
    {
        Ok(upper) => upper,
        Err(super::super::bounds::UpperError::Left) => {
            cancellation.check()?;
            return Ok(lower);
        }
        Err(_) => return Ok(lower),
    };
    let upper = evaluate_bound(&*upper, prepared, settings, cancellation, memory)?;
    match (&lower, &upper) {
        (Answers::Boolean(l), Answers::Boolean(u)) => {
            assert_eq!(l, u, "skolem-only-gap: {}", prepared.text());
        }
        (Answers::Solutions(l), Answers::Solutions(u)) => {
            let named = |row: &Vec<Option<Term>>| {
                !row.iter()
                    .any(|t| matches!(t, Some(Term::NamedNode(n)) if nrese_dl::internal::is_made(n.as_str())))
            };
            let l: HashSet<Vec<Option<Term>>> = (0..l.len()).map(|i| l.row(i)).collect();
            let u: HashSet<Vec<Option<Term>>> =
                (0..u.len()).map(|i| u.row(i)).filter(named).collect();
            assert_eq!(l, u, "skolem-only-gap: {}", prepared.text());
        }
        _ => {}
    }
    Ok(lower)
}

#[cfg(test)]
#[path = "analysis_reach_tests.rs"]
mod reach_tests;
