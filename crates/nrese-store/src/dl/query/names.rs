//! Which variables of a query stand for a name, and so where one of U1's own terms can't
//! stand: asked for each triple pattern where it stands, by what a row needs there.

use nrese_sparql_syntax::algebra::{AggregateExpression, Expression, Function};

use super::analysis::{owned, path_reads, pattern_reads};
use super::*;

/// A triple pattern or path step: what it reads and what stands at its ends.
#[derive(Debug, Clone)]
pub(super) struct Atom {
    pub(super) predicate: Option<String>,
    pub(super) class: Option<String>,
    pub(super) ends: [End; 2],
    /// Both ends are terms or variables whose value a row needs there ([`atoms_of`]): a
    /// solution with one of U1's own terms at an end is none.
    pub(super) named: bool,
}

/// One end of an [`Atom`], as the gap's Skolem constants see it.
#[derive(Debug, Clone)]
pub(super) enum End {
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

fn atom_of(t: &TriplePattern, read: &Names<'_>) -> Atom {
    let (predicate, class) = owned(pattern_reads(t));
    let ends = [end_of(&t.subject), end_of(&t.object)];
    let named = |end: &End| match end {
        End::Term(_) => true,
        End::Var(v) => read.contains(v.as_str()),
        End::Hidden | End::Step => false,
    };
    Atom {
        predicate,
        class,
        named: ends.iter().all(named),
        ends,
    }
}

/// Variables by name, in one scope.
pub(super) type Names<'a> = HashSet<&'a str>;

/// The variables without whose value `e` has none: of several ways to one, what each needs.
/// `holds`: without which it isn't true, as a filter asks. No default, as in [`atoms_of`].
fn needs(e: &Expression, holds: bool) -> Names<'_> {
    use Expression as E;
    // Neither builds a third set: a long condition has two for each of its parts.
    fn either<'a>(a: Names<'a>, b: Names<'a>) -> Names<'a> {
        let (few, mut many) = if a.len() < b.len() { (a, b) } else { (b, a) };
        many.extend(few);
        many
    }
    fn both<'a>(a: Names<'a>, b: Names<'a>) -> Names<'a> {
        let (mut few, many) = if a.len() < b.len() { (a, b) } else { (b, a) };
        few.retain(|v| many.contains(v));
        few
    }
    match e {
        E::NamedNode(_) | E::Literal(_) | E::Bound(_) | E::Exists(_) => Names::new(),
        E::Variable(v) => Names::from([v.as_str()]),
        E::And(a, b) if holds => either(needs(a, true), needs(b, true)),
        E::And(a, b) => both(needs(a, false), needs(b, false)),
        E::Or(a, b) => both(needs(a, holds), needs(b, holds)),
        E::If(test, a, b) => either(needs(test, false), both(needs(a, false), needs(b, false))),
        E::Coalesce(list) => {
            let each = list.iter().map(|e| needs(e, false));
            each.reduce(both).unwrap_or_default()
        }
        E::In(a, list) => {
            let each = list.iter().map(|e| needs(e, false));
            each.reduce(both)
                .map_or_else(Names::new, |list| either(needs(a, false), list))
        }
        E::Equal(a, b)
        | E::SameTerm(a, b)
        | E::Greater(a, b)
        | E::GreaterOrEqual(a, b)
        | E::Less(a, b)
        | E::LessOrEqual(a, b)
        | E::Add(a, b)
        | E::Subtract(a, b)
        | E::Multiply(a, b)
        | E::Divide(a, b) => either(needs(a, false), needs(b, false)),
        E::UnaryPlus(a) | E::UnaryMinus(a) | E::Not(a) => needs(a, false),
        // What kind of term it is, an individual without a name has an answer to.
        E::FunctionCall(
            Function::IsIri
            | Function::IsBlank
            | Function::IsLiteral
            | Function::IsNumeric
            | Function::IsTriple
            | Function::HasLang
            | Function::HasLangDir,
            _,
        ) => Names::new(),
        E::FunctionCall(_, list) => list.iter().flat_map(|e| needs(e, false)).collect(),
    }
}

/// [`atoms_of`] `p`, where no variable is a name, whatever asks for it there: only a term.
fn nameless(p: &GraphPattern, out: &mut Vec<Atom>) {
    let from = out.len();
    atoms_of(p, &Names::new(), out);
    for atom in &mut out[from..] {
        atom.named &= atom.ends.iter().all(|end| matches!(end, End::Term(_)));
    }
}

/// [`nameless`] the pattern of each `EXISTS` in `node`.
fn inside(node: Node<'_>, out: &mut Vec<Atom>) {
    match node {
        Node::Pattern(p) => nameless(p, out),
        Node::Expression(e) => e.each_child(|child| inside(child, out)),
    }
}

/// The triple patterns and path steps of `p`, each with whether names stand at its ends: `read`
/// are the variables of `p` whose value a row needs above it.
///
/// **A variable stands for a name only where the row would go, or what it returns would have no
/// value, without one:** the answer returns it; a filter isn't true without it; a column, a
/// group's key or an aggregate that is itself needed has no value without it ([`needs`]); and
/// `COUNT(*)`, which counts solutions, needs every one of its group. Any other may stand for an
/// individual without a name, and so does a path's middle: such a row is an answer that L may
/// lack.
///
/// **What decides at each node: can a row that goes for want of a name change another?** If so,
/// no variable is a name below it ([`nameless`]).
/// - No: a pattern, a path, `VALUES`, a join, `UNION`, `DISTINCT`, `REDUCED`, a projection,
///   `FILTER`, `ORDER BY`, `BIND`.
/// - Yes: the right of an `OPTIONAL`, a `MINUS` or a `LATERAL`, an `EXISTS`; a subquery's
///   `LIMIT` or `OFFSET`, where another row takes its place. The query's own counts answers,
///   and an answer has names.
/// - A group with an aggregate: yes, and there it is a choice and no proof: a count is a count
///   of names, and so is any aggregate.
///
/// No default: a new kind of node doesn't compile until it says what it passes on.
pub(super) fn atoms_of<'a>(p: &'a GraphPattern, read: &Names<'a>, out: &mut Vec<Atom>) {
    use GraphPattern as G;
    match p {
        G::Bgp { patterns } => out.extend(patterns.iter().map(|t| atom_of(t, read))),
        G::Path { path, .. } => {
            let mut steps = Vec::new();
            path_reads(path, &mut steps);
            // A step's ends are nodes the query doesn't fix: any can be one.
            out.extend(steps.into_iter().map(owned).map(|(predicate, class)| Atom {
                predicate,
                class,
                ends: [End::Step, End::Step],
                named: false,
            }));
        }
        G::Values { .. } => {}
        G::Join { inputs } | G::Union { inputs } => {
            inputs.iter().for_each(|input| atoms_of(input, read, out));
        }
        G::Distinct { inner }
        | G::Reduced { inner }
        | G::Graph { inner, .. }
        | G::Service { inner, .. } => atoms_of(inner, read, out),
        G::Slice { inner, .. } => nameless(inner, out),
        G::Project { inner, variables } => {
            // A subquery's too: what it returns and nobody needs is none.
            let returned = variables.iter().map(|v| v.as_str());
            atoms_of(inner, &returned.filter(|v| read.contains(v)).collect(), out);
        }
        G::Minus { left, right } | G::Lateral { left, right } => {
            atoms_of(left, read, out);
            nameless(right, out);
        }
        G::LeftJoin {
            left,
            right,
            expression,
        } => {
            atoms_of(left, read, out);
            nameless(right, out);
            expression
                .iter()
                .for_each(|e| inside(Node::Expression(e), out));
        }
        G::Filter { expr, inner } => {
            atoms_of(inner, &(read | &needs(expr, true)), out);
            inside(Node::Expression(expr), out);
        }
        G::OrderBy { inner, expression } => {
            // A key without a value drops no row.
            atoms_of(inner, read, out);
            let keys = expression.iter().map(|order| order.expression());
            keys.for_each(|e| inside(Node::Expression(e), out));
        }
        G::Extend { inner, bindings } => {
            // A binding may read those before it.
            let mut here = read.clone();
            for (v, e) in bindings.iter().rev() {
                if here.contains(v.as_str()) {
                    here.extend(needs(e, false));
                }
                inside(Node::Expression(e), out);
            }
            atoms_of(inner, &here, out);
        }
        G::Group {
            inner,
            variables,
            aggregates,
        } => {
            let keys = variables.iter().map(|v| v.as_str());
            let mut here: Names<'a> = keys.filter(|v| read.contains(v)).collect();
            for (v, aggregate) in aggregates {
                let needed = read.contains(v.as_str());
                match aggregate {
                    AggregateExpression::CountSolutions { .. } if needed => {
                        inner.on_in_scope_variable(|v| {
                            // Not one the parser makes, as for the middle of a path.
                            if !nrese_sparql_syntax::internal::is_variable(v) {
                                here.insert(v.as_str());
                            }
                        });
                    }
                    AggregateExpression::CountSolutions { .. } => {}
                    AggregateExpression::FunctionCall { expr, .. } => {
                        if needed {
                            here.extend(needs(expr, false));
                        }
                        inside(Node::Expression(expr), out);
                    }
                }
            }
            atoms_of(inner, &here, out);
        }
    }
}
