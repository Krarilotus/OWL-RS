//! Walking the algebra: the patterns and expressions directly in a node ([`children`], and
//! [`children_mut`] to change them in place), and searches over a whole tree
//! ([`GraphPattern::find`], [`Expression::find`]) that reach every pattern, every expression
//! attached to one (filters, extensions, left-join conditions, order keys, aggregates) and
//! the patterns of `EXISTS`.
//!
//! Each node kind is enumerated here, by reference and by mutable reference alike: an
//! analysis that only looks for something states what, not how to descend, and a new variant
//! of the algebra fails to compile in this module rather than being skipped by a wildcard
//! somewhere else.
//!
//! [`children`]: GraphPattern::children
//! [`children_mut`]: GraphPattern::children_mut

use crate::algebra::{
    AggregateExpression, AggregateFunction, Expression, Function, GraphPattern,
    PropertyPathExpression,
};
use crate::term::{
    GroundTerm, GroundTriple, NamedNode, NamedNodePattern, TermPattern, TriplePattern, Variable,
};

/// A node of the algebra.
#[derive(Debug, Clone, Copy)]
pub enum Node<'a> {
    Pattern(&'a GraphPattern),
    Expression(&'a Expression),
}

/// A node of the algebra, to change in place.
#[derive(Debug)]
pub enum NodeMut<'a> {
    Pattern(&'a mut GraphPattern),
    Expression(&'a mut Expression),
}

impl GraphPattern {
    /// The nodes directly in this pattern: its sub-patterns and the expressions attached
    /// to it, in the order they are written.
    pub fn children(&self) -> Vec<Node<'_>> {
        let mut nodes = Vec::new();
        self.each_child(|node| nodes.push(node));
        nodes
    }

    /// Each of [`Self::children`] given to `f`, in order, without allocating.
    pub fn each_child<'a>(&'a self, mut f: impl FnMut(Node<'a>)) {
        match self {
            Self::Bgp { .. } | Self::Path { .. } | Self::Values { .. } => {}
            Self::Join { inputs } | Self::Union { inputs } => {
                inputs.iter().for_each(|input| f(Node::Pattern(input)));
            }
            Self::Lateral { left, right } | Self::Minus { left, right } => {
                f(Node::Pattern(left));
                f(Node::Pattern(right));
            }
            Self::LeftJoin {
                left,
                right,
                expression,
            } => {
                f(Node::Pattern(left));
                f(Node::Pattern(right));
                if let Some(expression) = expression {
                    f(Node::Expression(expression));
                }
            }
            Self::Filter { expr, inner } => {
                f(Node::Pattern(inner));
                f(Node::Expression(expr));
            }
            Self::Extend { inner, bindings } => {
                f(Node::Pattern(inner));
                bindings.iter().for_each(|(_, e)| f(Node::Expression(e)));
            }
            Self::OrderBy { inner, expression } => {
                f(Node::Pattern(inner));
                for order in expression {
                    f(Node::Expression(order.expression()));
                }
            }
            Self::Group {
                inner, aggregates, ..
            } => {
                f(Node::Pattern(inner));
                for (_, aggregate) in aggregates {
                    match aggregate {
                        AggregateExpression::CountSolutions { .. } => {}
                        AggregateExpression::FunctionCall { expr, .. } => {
                            f(Node::Expression(expr));
                        }
                    }
                }
            }
            Self::Graph { inner, .. }
            | Self::Service { inner, .. }
            | Self::Project { inner, .. }
            | Self::Distinct { inner }
            | Self::Reduced { inner }
            | Self::Slice { inner, .. } => f(Node::Pattern(inner)),
        }
    }

    /// [`Self::children`], to change in place.
    pub fn children_mut(&mut self) -> Vec<NodeMut<'_>> {
        match self {
            Self::Bgp { .. } | Self::Path { .. } | Self::Values { .. } => Vec::new(),
            Self::Join { inputs } | Self::Union { inputs } => {
                inputs.iter_mut().map(NodeMut::Pattern).collect()
            }
            Self::Lateral { left, right } | Self::Minus { left, right } => {
                vec![NodeMut::Pattern(left), NodeMut::Pattern(right)]
            }
            Self::LeftJoin {
                left,
                right,
                expression,
            } => {
                let mut nodes = vec![NodeMut::Pattern(left), NodeMut::Pattern(right)];
                nodes.extend(expression.as_mut().map(NodeMut::Expression));
                nodes
            }
            Self::Filter { expr, inner } => {
                vec![NodeMut::Pattern(inner), NodeMut::Expression(expr)]
            }
            Self::Extend { inner, bindings } => std::iter::once(NodeMut::Pattern(inner))
                .chain(bindings.iter_mut().map(|(_, e)| NodeMut::Expression(e)))
                .collect(),
            Self::OrderBy { inner, expression } => std::iter::once(NodeMut::Pattern(inner))
                .chain(
                    expression
                        .iter_mut()
                        .map(|order| NodeMut::Expression(order.expression_mut())),
                )
                .collect(),
            Self::Group {
                inner, aggregates, ..
            } => std::iter::once(NodeMut::Pattern(inner))
                .chain(
                    aggregates
                        .iter_mut()
                        .filter_map(|(_, aggregate)| match aggregate {
                            AggregateExpression::CountSolutions { .. } => None,
                            AggregateExpression::FunctionCall { expr, .. } => {
                                Some(NodeMut::Expression(expr))
                            }
                        }),
                )
                .collect(),
            Self::Graph { inner, .. }
            | Self::Service { inner, .. }
            | Self::Project { inner, .. }
            | Self::Distinct { inner }
            | Self::Reduced { inner }
            | Self::Slice { inner, .. } => vec![NodeMut::Pattern(inner)],
        }
    }

    /// Whether `f` holds for this pattern or any node in it (depth first, `EXISTS`
    /// patterns included).
    pub fn find<'a>(&'a self, f: &mut impl FnMut(Node<'a>) -> bool) -> bool {
        find(Node::Pattern(self), |node| f(node).then_some(()), true).is_some()
    }

    /// Finds the first result in the local algebra, visiting SERVICE nodes
    /// themselves while leaving their bodies to the endpoints.
    pub fn find_local<'a, T>(&'a self, f: impl FnMut(Node<'a>) -> Option<T>) -> Option<T> {
        find(Node::Pattern(self), f, false)
    }
}

impl Expression {
    /// The nodes directly in this expression: its operands, or an `EXISTS`'s pattern.
    pub fn children(&self) -> Vec<Node<'_>> {
        let mut nodes = Vec::new();
        self.each_child(|node| nodes.push(node));
        nodes
    }

    /// Each of [`Self::children`] given to `f`, in order, without allocating.
    pub fn each_child<'a>(&'a self, mut f: impl FnMut(Node<'a>)) {
        match self {
            Self::NamedNode(_) | Self::Literal(_) | Self::Variable(_) | Self::Bound(_) => {}
            Self::Or(a, b)
            | Self::And(a, b)
            | Self::Equal(a, b)
            | Self::SameTerm(a, b)
            | Self::Greater(a, b)
            | Self::GreaterOrEqual(a, b)
            | Self::Less(a, b)
            | Self::LessOrEqual(a, b)
            | Self::Add(a, b)
            | Self::Subtract(a, b)
            | Self::Multiply(a, b)
            | Self::Divide(a, b) => {
                f(Node::Expression(a));
                f(Node::Expression(b));
            }
            Self::In(a, list) => {
                f(Node::Expression(a));
                list.iter().for_each(|e| f(Node::Expression(e)));
            }
            Self::UnaryPlus(a) | Self::UnaryMinus(a) | Self::Not(a) => f(Node::Expression(a)),
            Self::If(a, b, c) => {
                f(Node::Expression(a));
                f(Node::Expression(b));
                f(Node::Expression(c));
            }
            Self::Coalesce(list) | Self::FunctionCall(_, list) => {
                list.iter().for_each(|e| f(Node::Expression(e)));
            }
            Self::Exists(pattern) => f(Node::Pattern(pattern)),
        }
    }

    /// [`Self::children`], to change in place.
    pub fn children_mut(&mut self) -> Vec<NodeMut<'_>> {
        match self {
            Self::NamedNode(_) | Self::Literal(_) | Self::Variable(_) | Self::Bound(_) => {
                Vec::new()
            }
            Self::Or(a, b)
            | Self::And(a, b)
            | Self::Equal(a, b)
            | Self::SameTerm(a, b)
            | Self::Greater(a, b)
            | Self::GreaterOrEqual(a, b)
            | Self::Less(a, b)
            | Self::LessOrEqual(a, b)
            | Self::Add(a, b)
            | Self::Subtract(a, b)
            | Self::Multiply(a, b)
            | Self::Divide(a, b) => vec![NodeMut::Expression(a), NodeMut::Expression(b)],
            Self::In(a, list) => std::iter::once(NodeMut::Expression(a))
                .chain(list.iter_mut().map(NodeMut::Expression))
                .collect(),
            Self::UnaryPlus(a) | Self::UnaryMinus(a) | Self::Not(a) => {
                vec![NodeMut::Expression(a)]
            }
            Self::If(a, b, c) => vec![
                NodeMut::Expression(a),
                NodeMut::Expression(b),
                NodeMut::Expression(c),
            ],
            Self::Coalesce(list) | Self::FunctionCall(_, list) => {
                list.iter_mut().map(NodeMut::Expression).collect()
            }
            Self::Exists(pattern) => vec![NodeMut::Pattern(pattern)],
        }
    }

    /// Whether `f` holds for this expression or any node in it (depth first, the patterns
    /// of `EXISTS` included).
    pub fn find<'a>(&'a self, f: &mut impl FnMut(Node<'a>) -> bool) -> bool {
        find(Node::Expression(self), |node| f(node).then_some(()), true).is_some()
    }
}

/// The nodes [`find`]'s stack holds in place before it allocates: more than a query's algebra
/// leaves pending at once (its nesting and its widest node's children), so a search of one
/// allocates nothing; a deeper or wider tree is still searched, its stack on the heap.
const FIND_INLINE: usize = 32;

/// Depth first and left to right, with a stack of its own: any tree can be searched.
fn find<'a, T>(
    mut node: Node<'a>,
    mut f: impl FnMut(Node<'a>) -> Option<T>,
    service_bodies: bool,
) -> Option<T> {
    let mut stack: smallvec::SmallVec<[Node<'a>; FIND_INLINE]> = smallvec::SmallVec::new();
    loop {
        if let Some(found) = f(node) {
            return Some(found);
        }
        if service_bodies || !matches!(node, Node::Pattern(GraphPattern::Service { .. })) {
            let first = stack.len();
            node.each_child(|child| stack.push(child));
            if stack.len() > first + 1 {
                stack[first..].reverse();
            }
        }
        node = stack.pop()?;
    }
}

/// What a copy of `t` takes: its slot and the text of its terms.
pub fn triple_bytes(t: &TriplePattern) -> usize {
    size_of::<TriplePattern>()
        + term_bytes(&t.subject)
        + name_bytes(&t.predicate)
        + term_bytes(&t.object)
}

/// The text a term holds beyond its slot.
fn term_bytes(term: &TermPattern) -> usize {
    match term {
        TermPattern::NamedNode(n) => n.heap_bytes(),
        TermPattern::BlankNode(b) => b.heap_bytes(),
        TermPattern::Literal(l) => l.heap_bytes(),
        TermPattern::Variable(v) => v.as_str().len(),
        TermPattern::Triple(t) => triple_bytes(t),
    }
}

/// The text a name of a graph, an endpoint or a predicate holds beyond its slot.
fn name_bytes(name: &NamedNodePattern) -> usize {
    match name {
        NamedNodePattern::NamedNode(n) => n.heap_bytes(),
        NamedNodePattern::Variable(v) => v.as_str().len(),
    }
}

/// What a list of variables holds: its slots and their names.
fn variables_bytes(variables: &[Variable]) -> usize {
    size_of_val(variables) + variables.iter().map(|v| v.as_str().len()).sum::<usize>()
}

/// What a path holds beyond its slot: its steps and their IRIs, walked by recursion, as
/// deep as the parser lets a path nest (ADR-0012).
fn path_bytes(path: &PropertyPathExpression) -> usize {
    match path {
        PropertyPathExpression::NamedNode(n) => n.heap_bytes(),
        PropertyPathExpression::NegatedPropertySet(iris) => {
            size_of_val(iris.as_slice()) + iris.iter().map(NamedNode::heap_bytes).sum::<usize>()
        }
        PropertyPathExpression::Reverse(p)
        | PropertyPathExpression::ZeroOrMore(p)
        | PropertyPathExpression::OneOrMore(p)
        | PropertyPathExpression::ZeroOrOne(p) => {
            size_of::<PropertyPathExpression>() + path_bytes(p)
        }
        PropertyPathExpression::Sequence(paths) | PropertyPathExpression::Alternative(paths) => {
            size_of_val(paths.as_slice()) + paths.iter().map(path_bytes).sum::<usize>()
        }
    }
}

impl Node<'_> {
    /// What a copy of this node takes, its sub-nodes included ([`Self::own_bytes`]).
    pub fn held_bytes(self) -> usize {
        // The plainest pattern has no sub-nodes to walk.
        if let Node::Pattern(GraphPattern::Bgp { .. }) = self {
            return self.own_bytes();
        }
        let mut bytes = 0usize;
        let add = |node: Node<'_>| {
            bytes = bytes.saturating_add(node.own_bytes());
            None::<()>
        };
        find(self, add, true);
        bytes
    }

    /// What a copy of this node takes without its sub-nodes: its slot, the triple patterns
    /// and rows it holds, and the text of its terms and names. The names, lists and path
    /// steps the node holds besides are not counted ([`Self::own_bytes_in_full`]).
    pub fn own_bytes(self) -> usize {
        fn ground(term: &GroundTerm) -> usize {
            match term {
                GroundTerm::NamedNode(n) => n.heap_bytes(),
                GroundTerm::Literal(l) => l.heap_bytes(),
                GroundTerm::Triple(t) => {
                    let parts = t.subject.heap_bytes() + t.predicate.heap_bytes();
                    size_of::<GroundTriple>() + parts + ground(&t.object)
                }
            }
        }
        match self {
            Node::Pattern(GraphPattern::Bgp { patterns }) => {
                size_of::<GraphPattern>() + patterns.iter().map(triple_bytes).sum::<usize>()
            }
            Node::Pattern(GraphPattern::Values { bindings, .. }) => {
                let terms =
                    |row: &[Option<GroundTerm>]| row.iter().flatten().map(ground).sum::<usize>();
                let rows = bindings
                    .iter()
                    .map(|row| size_of_val(row.as_slice()) + terms(row));
                size_of::<GraphPattern>() + rows.sum::<usize>()
            }
            Node::Pattern(_) => size_of::<GraphPattern>(),
            Node::Expression(expression) => {
                size_of::<Expression>()
                    + match expression {
                        Expression::NamedNode(n) => n.heap_bytes(),
                        Expression::Literal(l) => l.heap_bytes(),
                        Expression::Variable(v) | Expression::Bound(v) => v.as_str().len(),
                        _ => 0,
                    }
            }
        }
    }

    /// [`Self::own_bytes`], and all else the node owns but its sub-nodes: the lists and
    /// path steps it holds, and the text of their names and IRIs (a custom function's and a
    /// custom aggregate's included). What a `HAVING`'s aliases are weighed by before they
    /// are read or written out, so their charge is what they take.
    pub fn own_bytes_in_full(self) -> usize {
        let besides = match self {
            Node::Pattern(pattern) => match pattern {
                GraphPattern::Values {
                    variables,
                    bindings,
                } => variables_bytes(variables) + size_of_val(bindings.as_slice()),
                GraphPattern::Path {
                    subject,
                    path,
                    object,
                } => term_bytes(subject) + path_bytes(path) + term_bytes(object),
                GraphPattern::Graph { name, .. } | GraphPattern::Service { name, .. } => {
                    name_bytes(name)
                }
                // A list's expressions and patterns are its sub-nodes, each its slot; the
                // rest of a list's slots, and their names, are the node's.
                GraphPattern::Extend { bindings, .. } => {
                    let names = bindings.iter().map(|(v, _)| v.as_str().len());
                    bindings.len() * size_of::<Variable>() + names.sum::<usize>()
                }
                GraphPattern::Project { variables, .. } => variables_bytes(variables),
                GraphPattern::OrderBy { expression, .. } => size_of_val(expression.as_slice()),
                GraphPattern::Group {
                    variables,
                    aggregates,
                    ..
                } => {
                    let aggregate = |(v, a): &(Variable, AggregateExpression)| {
                        let held = match a {
                            AggregateExpression::FunctionCall { name, .. } => match name {
                                AggregateFunction::Custom(iri) => iri.heap_bytes(),
                                AggregateFunction::GroupConcat {
                                    separator: Some(separator),
                                } => separator.len(),
                                _ => 0,
                            },
                            AggregateExpression::CountSolutions { .. } => 0,
                        };
                        v.as_str().len() + held
                    };
                    variables_bytes(variables)
                        + size_of_val(aggregates.as_slice())
                        + aggregates.iter().map(aggregate).sum::<usize>()
                }
                GraphPattern::Bgp { .. }
                | GraphPattern::Join { .. }
                | GraphPattern::Union { .. }
                | GraphPattern::LeftJoin { .. }
                | GraphPattern::Lateral { .. }
                | GraphPattern::Filter { .. }
                | GraphPattern::Minus { .. }
                | GraphPattern::Distinct { .. }
                | GraphPattern::Reduced { .. }
                | GraphPattern::Slice { .. } => 0,
            },
            Node::Expression(Expression::FunctionCall(Function::Custom(iri), _)) => {
                iri.heap_bytes()
            }
            Node::Expression(_) => 0,
        };
        self.own_bytes() + besides
    }
}

impl<'a> Node<'a> {
    fn children(self) -> Vec<Node<'a>> {
        match self {
            Node::Pattern(pattern) => pattern.children(),
            Node::Expression(expression) => expression.children(),
        }
    }

    /// Each node directly in this one given to `f`, in order, without allocating.
    pub fn each_child(self, f: impl FnMut(Node<'a>)) {
        match self {
            Node::Pattern(pattern) => pattern.each_child(f),
            Node::Expression(expression) => expression.each_child(f),
        }
    }
}

impl GraphPattern {
    /// How deep the algebra nests: patterns, the expressions attached to them, the
    /// patterns of `EXISTS`, and the steps of property paths, one level each. The passes
    /// over the algebra recurse this deep, so the parser refuses a query deeper than its
    /// nesting limit ([`crate::SparqlParser::with_max_nesting`]). A join of basic graph
    /// patterns alone counts as one of them does: `{ A } { B }` nests no deeper than `A B`,
    /// and nothing nests below it. Measured with a stack of its own: any tree can be measured.
    pub fn depth(&self) -> usize {
        let mut deepest = 0;
        let mut stack = vec![(Node::Pattern(self), 1)];
        while let Some((node, level)) = stack.pop() {
            let path = match node {
                Node::Pattern(Self::Path { path, .. }) => path_depth(path),
                _ => 0,
            };
            deepest = deepest.max(level + path);
            let flat = |p: &Self| matches!(p, Self::Bgp { .. });
            if matches!(node, Node::Pattern(Self::Join { inputs }) if inputs.iter().all(flat)) {
                continue;
            }
            stack.extend(node.children().into_iter().map(|child| (child, level + 1)));
        }
        deepest
    }
}

/// How deep a property path nests.
fn path_depth(path: &PropertyPathExpression) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(path, 1)];
    while let Some((path, level)) = stack.pop() {
        deepest = deepest.max(level);
        match path {
            PropertyPathExpression::NamedNode(_)
            | PropertyPathExpression::NegatedPropertySet(_) => {}
            PropertyPathExpression::Reverse(p)
            | PropertyPathExpression::ZeroOrMore(p)
            | PropertyPathExpression::OneOrMore(p)
            | PropertyPathExpression::ZeroOrOne(p) => stack.push((p, level + 1)),
            PropertyPathExpression::Sequence(paths)
            | PropertyPathExpression::Alternative(paths) => {
                stack.extend(paths.iter().map(|p| (p, level + 1)));
            }
        }
    }
    deepest
}

#[cfg(test)]
mod tests {
    use super::{Node, NodeMut};
    use crate::SparqlParser;
    use crate::algebra::{Expression, GraphPattern};
    use crate::query::Query;

    fn pattern(text: &str) -> GraphPattern {
        match SparqlParser::new().parse_query(text).unwrap() {
            Query::Select { pattern, .. } => pattern,
            _ => unreachable!(),
        }
    }

    /// Spec ([`Node::held_bytes`]): a copy's size is each node's own, added up over the pattern; a
    /// basic graph pattern alone gives the same without the walk.
    #[test]
    fn a_patterns_bytes_are_its_nodes_own_added_up() {
        for body in [
            "?s <urn:p> \"a text of some length\"@en",
            "?s ?p <urn:o> ; <urn:q> << ?a <urn:r> _:b >>",
            "",
            "?s ?p ?o FILTER(?o > 7) OPTIONAL { ?s <urn:q> ?t } VALUES ?o { 1 2 }",
        ] {
            let GraphPattern::Project { inner, .. } = pattern(&format!("SELECT * {{ {body} }}"))
            else {
                panic!("no projection: {body}");
            };
            let mut walked = 0;
            inner.find(&mut |node| {
                walked += node.own_bytes();
                false
            });
            assert_eq!(Node::Pattern(&inner).held_bytes(), walked, "{body}");
        }
    }

    /// Spec ([`Node::held_bytes`]): every node counts. A join of triple patterns and `VALUES` takes
    /// what the three nodes take, named here one by one, not by the walk that adds them up.
    #[test]
    fn a_joins_bytes_are_its_own_and_its_parts() {
        let query = pattern("SELECT * { ?s <urn:p> ?o VALUES ?o { 1 2 } }");
        let GraphPattern::Project { inner: join, .. } = &query else {
            panic!("no projection: {query:?}");
        };
        let GraphPattern::Join { inputs } = &**join else {
            panic!("no join: {join:?}");
        };
        let [
            bgp @ GraphPattern::Bgp { .. },
            values @ GraphPattern::Values { .. },
        ] = &inputs[..]
        else {
            panic!("other parts: {inputs:?}");
        };
        let by_hand = [&**join, bgp, values].map(|part| Node::Pattern(part).own_bytes());
        assert_eq!(
            Node::Pattern(join).held_bytes(),
            by_hand.iter().sum::<usize>()
        );
    }

    #[test]
    fn find_reaches_expressions_and_exists_patterns() {
        let query = pattern(
            "SELECT ?x (SUM(?n * 2) AS ?s) WHERE {
               ?x <urn:p> ?n FILTER EXISTS { ?x <urn:q> << ?a <urn:r> ?b >> }
             } GROUP BY ?x ORDER BY DESC(STRLEN(STR(?x)))",
        );
        let mut patterns = 0;
        let mut multiplications = 0;
        query.find(&mut |node| {
            match node {
                Node::Pattern(_) => patterns += 1,
                Node::Expression(Expression::Multiply(..)) => multiplications += 1,
                Node::Expression(_) => {}
            }
            false
        });
        assert_eq!(multiplications, 1, "in the aggregate");
        assert!(patterns >= 5);
        // The BGP inside the EXISTS is reached.
        let inner = query.find(&mut |node| {
            matches!(node, Node::Pattern(GraphPattern::Bgp { patterns })
                if patterns.iter().any(|t| t.predicate.to_string() == "<urn:q>"))
        });
        assert!(inner);
        // The order key's function is reached.
        assert!(
            query.find(&mut |node| matches!(node, Node::Expression(Expression::FunctionCall(..))))
        );
    }

    /// A node by its kind and address.
    fn place(node: &Node<'_>) -> (bool, *const ()) {
        match node {
            Node::Pattern(p) => (true, *p as *const GraphPattern as *const ()),
            Node::Expression(e) => (false, *e as *const Expression as *const ()),
        }
    }

    #[test]
    fn children_mut_gives_children_s_nodes_in_order() {
        // Every pattern kind with nodes in it, and every expression kind with operands.
        let mut query = pattern(
            "SELECT DISTINCT ?x (SUM(?n) AS ?s) (COUNT(*) AS ?c) WHERE {
               { ?x <urn:p> ?n } UNION { GRAPH ?g { ?x <urn:q> ?n } }
               OPTIONAL { ?x <urn:r> ?m FILTER(?m > 1 && ?m < 9 || ?m = 0) }
               MINUS { ?x <urn:s> ?n }
               LATERAL { SELECT REDUCED ?y WHERE { ?x <urn:t> ?y } }
               SERVICE <urn:e> { ?x <urn:u> ?n }
               BIND(IF(?n IN (1, 2), COALESCE(-?n + +?n, ?n * 2 / 3), !BOUND(?m)) AS ?b)
               VALUES ?n { 1 2 }
               FILTER EXISTS { ?x <urn:v> ?n FILTER(STRLEN(STR(?x)) >= 0 && sameTerm(?x, ?x)) }
             } GROUP BY ?x ORDER BY DESC(?s - 1) LIMIT 5",
        );
        let mut stack = vec![NodeMut::Pattern(&mut query)];
        let mut nodes = 0;
        while let Some(node) = stack.pop() {
            let shared: Vec<_> = match &node {
                NodeMut::Pattern(p) => p.children(),
                NodeMut::Expression(e) => e.children(),
            }
            .iter()
            .map(place)
            .collect();
            let children = match node {
                NodeMut::Pattern(p) => p.children_mut(),
                NodeMut::Expression(e) => e.children_mut(),
            };
            let changing: Vec<_> = children
                .iter()
                .map(|child| match child {
                    NodeMut::Pattern(p) => place(&Node::Pattern(p)),
                    NodeMut::Expression(e) => place(&Node::Expression(e)),
                })
                .collect();
            assert_eq!(
                changing, shared,
                "SPEC children_mut: children's nodes, in order"
            );
            nodes += children.len();
            stack.extend(children);
        }
        assert!(nodes > 40, "the whole tree was walked: {nodes} nodes");
    }

    /// Spec: what a copy of a node takes in full counts the names and IRIs the node holds
    /// itself: a custom function's and a custom aggregate's IRI, the variables a projection,
    /// an extension, a grouping, an aggregate and a `VALUES` name, the graph and the endpoint
    /// a pattern names, and the steps of a path.
    #[test]
    fn a_node_s_own_bytes_in_full_count_the_names_it_holds() {
        let long = "n".repeat(1 << 12);
        let iri = format!("<urn:{long}>");
        let var = format!("?{long}");
        type Holds = fn(&Node<'_>) -> bool;
        let custom: Holds = |n| matches!(n, Node::Expression(Expression::FunctionCall(..)));
        let project: Holds = |n| matches!(n, Node::Pattern(GraphPattern::Project { .. }));
        let extend: Holds = |n| matches!(n, Node::Pattern(GraphPattern::Extend { .. }));
        let group: Holds = |n| matches!(n, Node::Pattern(GraphPattern::Group { .. }));
        let values: Holds = |n| matches!(n, Node::Pattern(GraphPattern::Values { .. }));
        let graph: Holds = |n| matches!(n, Node::Pattern(GraphPattern::Graph { .. }));
        let service: Holds = |n| matches!(n, Node::Pattern(GraphPattern::Service { .. }));
        let path: Holds = |n| matches!(n, Node::Pattern(GraphPattern::Path { .. }));
        let cases = [
            (
                "a custom function",
                custom,
                format!("SELECT * {{ BIND({iri}(1) AS ?y) }}"),
            ),
            (
                "a projection",
                project,
                format!("SELECT {var} {{ {var} <urn:p> 1 }}"),
            ),
            (
                "an extension",
                extend,
                format!("SELECT * {{ BIND(1 AS {var}) }}"),
            ),
            (
                "a grouping",
                group,
                format!("SELECT {var} {{ {var} <urn:p> 1 }} GROUP BY {var}"),
            ),
            (
                "an aggregate",
                group,
                format!("SELECT (<urn:a{long}>(?o) AS ?c) {{ ?s <urn:p> ?o }}"),
            ),
            (
                "a VALUES",
                values,
                format!("SELECT * {{ VALUES {var} {{ 1 }} }}"),
            ),
            (
                "a graph",
                graph,
                format!("SELECT * {{ GRAPH {iri} {{ ?s ?p ?o }} }}"),
            ),
            (
                "an endpoint",
                service,
                format!("SELECT * {{ SERVICE {iri} {{ ?s ?p ?o }} }}"),
            ),
            ("a path", path, format!("SELECT * {{ ?s {iri}+ ?o }}")),
        ];
        let parser = SparqlParser::new().with_custom_aggregate_function(
            crate::term::NamedNode::new_unchecked(format!("urn:a{long}")),
        );
        for (holder, holds, text) in cases {
            let Query::Select { pattern, .. } = parser.parse_query(&text).unwrap() else {
                unreachable!()
            };
            let mut found = None;
            pattern.find(&mut |node| {
                found = holds(&node).then(|| node.own_bytes_in_full());
                found.is_some()
            });
            let own = found.unwrap_or_else(|| panic!("{holder} in {pattern:?}"));
            assert!(own >= long.len(), "SPEC {holder}: {own}");
        }
    }
}
