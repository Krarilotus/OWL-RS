//! SPARQL from algebra. Everything the parser builds prints as text that parses back to
//! the same algebra (up to the numbering of generated names): the writer follows how the
//! parser folds a group's elements (SPARQL 1.1 §18.2.2.6) and wraps an element in braces
//! wherever writing it inline would fold differently. Shapes SPARQL can't state exactly
//! (only engine-built algebra has them) print as an equivalent subquery.

use std::fmt::{self, Display, Formatter};

use nrese_rdf::vocab::xsd;
use nrese_rdf::{Literal, Term, Variable};

use crate::algebra::{
    AggregateExpression, AggregateFunction, Expression, Function, GraphPattern, OrderExpression,
    PropertyPathExpression, QueryDataset,
};
use crate::query::{GraphUpdateOperation, Query, Update};
use crate::term::{GraphName, GraphNamePattern, GroundQuadPattern, QuadPattern};

type Aggregates<'p> = &'p [(Variable, AggregateExpression)];

// --- Terms ------------------------------------------------------------------------------

/// A literal; numbers and booleans in their short form where the grammar reads that form
/// back as the same literal.
pub(crate) fn fmt_literal(literal: &Literal, f: &mut Formatter<'_>) -> fmt::Result {
    let value = literal.value();
    let datatype = literal.datatype();
    let short = (datatype == xsd::INTEGER && is_integer(value))
        || (datatype == xsd::DECIMAL && is_decimal(value))
        || (datatype == xsd::DOUBLE && is_double(value))
        || (datatype == xsd::BOOLEAN && matches!(value, "true" | "false"));
    if short {
        f.write_str(value)
    } else {
        literal.fmt(f)
    }
}

pub(crate) fn fmt_iri(iri: &nrese_rdf::NamedNode, f: &mut Formatter<'_>) -> fmt::Result {
    f.write_str("<")?;
    f.write_str(iri.as_str())?;
    f.write_str(">")
}

pub(crate) fn fmt_variable(v: &Variable, f: &mut Formatter<'_>) -> fmt::Result {
    f.write_str("?")?;
    // A path's inner node by the name the parser generated for it: a variable read back.
    f.write_str(crate::internal::path_spelling(v).unwrap_or(v.as_str()))
}

/// What `write` writes, at most `limit` bytes of it, cut on a character boundary and marked
/// with `…` where it was cut. Writing stops at the cut and nothing is held on the way, so an
/// excerpt of a term as long as the request costs no more than `limit` bytes.
pub(crate) fn fmt_excerpt(
    f: &mut Formatter<'_>,
    limit: usize,
    write: impl Fn(&mut Formatter<'_>) -> fmt::Result,
) -> fmt::Result {
    struct Shown<W>(W);
    impl<W: Fn(&mut Formatter<'_>) -> fmt::Result> Display for Shown<W> {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            (self.0)(f)
        }
    }
    /// Passes text on to `out` until `room` bytes are written; past that, the cut.
    struct Bounded<'f, 'a> {
        out: &'f mut Formatter<'a>,
        room: usize,
        cut: bool,
    }
    impl fmt::Write for Bounded<'_, '_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            if s.len() <= self.room {
                self.room -= s.len();
                return self.out.write_str(s);
            }
            self.out.write_str(&s[..s.floor_char_boundary(self.room)])?;
            self.cut = true;
            Err(fmt::Error)
        }
    }
    let mut bounded = Bounded {
        out: f,
        room: limit,
        cut: false,
    };
    let written = fmt::write(&mut bounded, format_args!("{}", Shown(write)));
    let cut = bounded.cut;
    match written {
        Err(fmt::Error) if cut => f.write_str("…"),
        written => written,
    }
}

/// [`fmt_excerpt`] as a value to put in a message.
pub(crate) fn excerpt(
    limit: usize,
    write: impl Fn(&mut Formatter<'_>) -> fmt::Result,
) -> impl Display {
    struct Excerpt<W>(usize, W);
    impl<W: Fn(&mut Formatter<'_>) -> fmt::Result> Display for Excerpt<W> {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            fmt_excerpt(f, self.0, &self.1)
        }
    }
    Excerpt(limit, write)
}

pub(crate) fn fmt_term(term: &Term, f: &mut Formatter<'_>) -> fmt::Result {
    match term {
        Term::Literal(l) => fmt_literal(l, f),
        Term::Triple(t) => {
            write!(f, "<<( {} {} ", t.subject, t.predicate)?;
            fmt_term(&t.object, f)?;
            f.write_str(" )>>")
        }
        other => other.fmt(f),
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn unsigned(s: &str) -> &str {
    s.strip_prefix(['+', '-']).unwrap_or(s)
}

fn is_integer(s: &str) -> bool {
    digits(unsigned(s))
}

fn is_decimal(s: &str) -> bool {
    unsigned(s)
        .split_once('.')
        .is_some_and(|(whole, fraction)| (whole.is_empty() || digits(whole)) && digits(fraction))
}

fn is_double(s: &str) -> bool {
    let Some(e) = unsigned(s).find(['e', 'E']) else {
        return false;
    };
    let (mantissa, exponent) = (&unsigned(s)[..e], &unsigned(s)[e + 1..]);
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => {
            (digits(whole) && (fraction.is_empty() || digits(fraction)))
                || (whole.is_empty() && digits(fraction))
        }
        None => digits(mantissa),
    };
    mantissa_ok && digits(unsigned(exponent))
}

// --- Paths and expressions --------------------------------------------------------------

/// A path, every compound part in parentheses.
pub(crate) fn fmt_path(path: &PropertyPathExpression, f: &mut Formatter<'_>) -> fmt::Result {
    match path {
        PropertyPathExpression::NamedNode(p) => p.fmt(f),
        PropertyPathExpression::Reverse(p) => write!(f, "^({p})"),
        PropertyPathExpression::Sequence(steps) => fmt_paths(steps, " / ", f),
        PropertyPathExpression::Alternative(paths) => fmt_paths(paths, " | ", f),
        PropertyPathExpression::ZeroOrMore(p) => write!(f, "({p})*"),
        PropertyPathExpression::OneOrMore(p) => write!(f, "({p})+"),
        PropertyPathExpression::ZeroOrOne(p) => write!(f, "({p})?"),
        PropertyPathExpression::NegatedPropertySet(set) => {
            f.write_str("!(")?;
            for (i, p) in set.iter().enumerate() {
                if i > 0 {
                    f.write_str(" | ")?;
                }
                p.fmt(f)?;
            }
            f.write_str(")")
        }
    }
}

/// An expression; a variable that stands for one of `aggregates` prints as the aggregate.
pub(crate) struct Expr<'p> {
    pub expression: &'p Expression,
    pub aggregates: Aggregates<'p>,
}

impl fmt::Display for Expr<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        fmt_expression(self.expression, self.aggregates, f)
    }
}

/// `FILTER` with its constraint: an expression that prints in brackets of its own, or a
/// call, stands as it is (the grammar's `Constraint`); anything else gets brackets. Each
/// bracket is a nesting level the parser counts, so none is added that isn't needed.
fn fmt_filter(e: &Expression, f: &mut Formatter<'_>) -> fmt::Result {
    let own = level(e) > 0
        || matches!(
            e,
            Expression::In(..)
                | Expression::FunctionCall(..)
                | Expression::Bound(_)
                | Expression::If(..)
                | Expression::Coalesce(_)
                | Expression::SameTerm(..)
                | Expression::Exists(_)
        )
        || matches!(e, Expression::Not(inner) if matches!(**inner, Expression::In(..) | Expression::Exists(_)));
    if own {
        write!(f, "FILTER {e}")
    } else {
        write!(f, "FILTER({e})")
    }
}

/// How tightly a binary expression binds in SPARQL's grammar: `||` 1, `&&` 2, comparisons
/// 3, `+ -` 4, `* /` 5; 0 for what prints as a primary expression (or a unary one).
fn level(e: &Expression) -> u8 {
    match e {
        Expression::Or(..) => 1,
        Expression::And(..) => 2,
        Expression::Equal(..)
        | Expression::Greater(..)
        | Expression::GreaterOrEqual(..)
        | Expression::Less(..)
        | Expression::LessOrEqual(..) => 3,
        Expression::Not(inner) if matches!(**inner, Expression::Equal(..)) => 3,
        Expression::Add(..) | Expression::Subtract(..) => 4,
        Expression::Multiply(..) | Expression::Divide(..) => 5,
        _ => 0,
    }
}

/// A binary expression's operands and operator.
fn operands(e: &Expression) -> Option<(&Expression, &'static str, &Expression)> {
    Some(match e {
        Expression::Or(a, b) => (a, "||", b),
        Expression::And(a, b) => (a, "&&", b),
        Expression::Equal(a, b) => (a, "=", b),
        Expression::Greater(a, b) => (a, ">", b),
        Expression::GreaterOrEqual(a, b) => (a, ">=", b),
        Expression::Less(a, b) => (a, "<", b),
        Expression::LessOrEqual(a, b) => (a, "<=", b),
        Expression::Not(inner) => match &**inner {
            Expression::Equal(a, b) => (a, "!=", b),
            _ => return None,
        },
        Expression::Add(a, b) => (a, "+", b),
        Expression::Subtract(a, b) => (a, "-", b),
        Expression::Multiply(a, b) => (a, "*", b),
        Expression::Divide(a, b) => (a, "/", b),
        _ => return None,
    })
}

/// A binary expression without its brackets: its left operand flat too when it continues
/// the same chain (the same left-associative level; comparisons don't chain). Iterative
/// down the chain, so a long chain doesn't recurse.
fn fmt_flat(e: &Expression, aggregates: Aggregates<'_>, f: &mut Formatter<'_>) -> fmt::Result {
    // `||` and `&&` are associative (the parser builds their chains balanced): every
    // operand of the chain, in order, on both sides.
    if matches!(level(e), 1 | 2) {
        let (_, op, _) = operands(e).expect("a binary expression");
        let mut stack = vec![e];
        let mut first = true;
        while let Some(x) = stack.pop() {
            if level(x) == level(e) {
                let (a, _, b) = operands(x).expect("a binary expression");
                stack.push(b);
                stack.push(a);
                continue;
            }
            if !first {
                write!(f, " {op} ")?;
            }
            first = false;
            fmt_expression(x, aggregates, f)?;
        }
        return Ok(());
    }
    let chained = |x: &Expression| level(x) == level(e) && level(e) != 3;
    // The chain's start, then each operator with its right operand, left to right.
    let mut rights = Vec::new();
    let mut start = e;
    while let Some((a, op, b)) = operands(start) {
        rights.push((op, b));
        if !chained(a) {
            start = a;
            break;
        }
        start = a;
    }
    fmt_expression(start, aggregates, f)?;
    for (op, b) in rights.into_iter().rev() {
        write!(f, " {op} ")?;
        fmt_expression(b, aggregates, f)?;
    }
    Ok(())
}

fn fmt_expression(
    e: &Expression,
    aggregates: Aggregates<'_>,
    f: &mut Formatter<'_>,
) -> fmt::Result {
    let sub = |e| Expr {
        expression: e,
        aggregates,
    };
    // A binary expression in brackets; a chain of one left-associative operator flat inside
    // them (`(a + b + c)`), since every bracket is a nesting level the parser counts.
    let binary = |f: &mut Formatter<'_>, _, _, _| {
        f.write_str("(")?;
        fmt_flat(e, aggregates, f)?;
        f.write_str(")")
    };
    match e {
        Expression::NamedNode(n) => n.fmt(f),
        Expression::Literal(l) => fmt_literal(l, f),
        Expression::Variable(v) => match aggregates.iter().find(|(a, _)| a == v) {
            Some((_, aggregate)) => fmt_aggregate(aggregate, f),
            None => v.fmt(f),
        },
        Expression::Or(a, b) => binary(f, a, "||", b),
        Expression::And(a, b) => binary(f, a, "&&", b),
        Expression::Equal(a, b) => binary(f, a, "=", b),
        Expression::SameTerm(a, b) => write!(f, "sameTerm({}, {})", sub(a), sub(b)),
        Expression::Greater(a, b) => binary(f, a, ">", b),
        Expression::GreaterOrEqual(a, b) => binary(f, a, ">=", b),
        Expression::Less(a, b) => binary(f, a, "<", b),
        Expression::LessOrEqual(a, b) => binary(f, a, "<=", b),
        Expression::In(a, list) => {
            write!(f, "({} IN ", sub(a))?;
            fmt_list(list, aggregates, f)?;
            f.write_str(")")
        }
        Expression::Add(a, b) => binary(f, a, "+", b),
        Expression::Subtract(a, b) => binary(f, a, "-", b),
        Expression::Multiply(a, b) => binary(f, a, "*", b),
        Expression::Divide(a, b) => binary(f, a, "/", b),
        Expression::UnaryPlus(e) => write!(f, "+({})", sub(e)),
        Expression::UnaryMinus(e) => write!(f, "-({})", sub(e)),
        Expression::Not(inner) => match inner.as_ref() {
            Expression::Equal(a, b) => binary(f, a, "!=", b),
            Expression::In(a, list) => {
                write!(f, "({} NOT IN ", sub(a))?;
                fmt_list(list, aggregates, f)?;
                f.write_str(")")
            }
            Expression::Exists(p) => {
                f.write_str("NOT EXISTS ")?;
                fmt_braced(p, f)
            }
            // `!` before a primary expression or another `!` (SPARQL 1.2's `!!x`) needs no
            // brackets of its own.
            other
                if level(other) == 0
                    && !matches!(other, Expression::UnaryPlus(_) | Expression::UnaryMinus(_)) =>
            {
                write!(f, "!{}", sub(other))
            }
            other => write!(f, "!({})", sub(other)),
        },
        Expression::Exists(p) => {
            f.write_str("EXISTS ")?;
            fmt_braced(p, f)
        }
        Expression::Bound(v) => write!(f, "BOUND({v})"),
        Expression::If(a, b, c) => write!(f, "IF({}, {}, {})", sub(a), sub(b), sub(c)),
        Expression::Coalesce(list) => {
            f.write_str("COALESCE")?;
            fmt_list(list, aggregates, f)
        }
        Expression::FunctionCall(function, args) => {
            match function {
                Function::Custom(iri) => iri.fmt(f)?,
                other => f.write_str(other.keyword().unwrap_or_default())?,
            }
            fmt_list(args, aggregates, f)
        }
    }
}

fn fmt_list(list: &[Expression], aggregates: Aggregates<'_>, f: &mut Formatter<'_>) -> fmt::Result {
    f.write_str("(")?;
    for (i, e) in list.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        fmt_expression(e, aggregates, f)?;
    }
    f.write_str(")")
}

pub(crate) fn fmt_aggregate(aggregate: &AggregateExpression, f: &mut Formatter<'_>) -> fmt::Result {
    match aggregate {
        AggregateExpression::CountSolutions { distinct } => f.write_str(if *distinct {
            "COUNT(DISTINCT *)"
        } else {
            "COUNT(*)"
        }),
        AggregateExpression::FunctionCall {
            name,
            expr,
            distinct,
        } => {
            match name {
                AggregateFunction::Count => f.write_str("COUNT")?,
                AggregateFunction::Sum => f.write_str("SUM")?,
                AggregateFunction::Avg => f.write_str("AVG")?,
                AggregateFunction::Min => f.write_str("MIN")?,
                AggregateFunction::Max => f.write_str("MAX")?,
                AggregateFunction::Sample => f.write_str("SAMPLE")?,
                AggregateFunction::GroupConcat { .. } => f.write_str("GROUP_CONCAT")?,
                AggregateFunction::Custom(iri) => iri.fmt(f)?,
            }
            f.write_str("(")?;
            if *distinct {
                f.write_str("DISTINCT ")?;
            }
            // An aggregate's argument holds no aggregate.
            fmt_expression(expr, &[], f)?;
            if let AggregateFunction::GroupConcat {
                separator: Some(separator),
            } = name
            {
                write!(
                    f,
                    "; SEPARATOR = {}",
                    Literal::new_simple_literal(separator.as_str())
                )?;
            }
            f.write_str(")")
        }
    }
}

pub(crate) fn fmt_order(
    order: &OrderExpression,
    aggregates: Aggregates<'_>,
    f: &mut Formatter<'_>,
) -> fmt::Result {
    let (keyword, e) = match order {
        OrderExpression::Asc(e) => ("ASC", e),
        OrderExpression::Desc(e) => ("DESC", e),
    };
    write!(
        f,
        "{keyword}({})",
        Expr {
            expression: e,
            aggregates
        }
    )
}

// --- Graph patterns ---------------------------------------------------------------------

/// What the written elements of a group end with, for the next element to know whether
/// writing its triples inline would merge them into the same block.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tail {
    Nothing,
    /// Triples of a basic graph pattern.
    Triples,
    /// A path: its block is still open.
    Path,
    Other,
}

/// Whether a pattern prints as a subquery (it has solution modifiers).
fn is_subquery(p: &GraphPattern) -> bool {
    matches!(
        p,
        GraphPattern::Project { .. }
            | GraphPattern::Distinct { .. }
            | GraphPattern::Reduced { .. }
            | GraphPattern::Slice { .. }
            | GraphPattern::OrderBy { .. }
            | GraphPattern::Group { .. }
    )
}

/// `{ content }`.
fn fmt_braced(p: &GraphPattern, f: &mut Formatter<'_>) -> fmt::Result {
    f.write_str("{ ")?;
    fmt_group(p, f)?;
    f.write_str(" }")
}

/// The content of a group: `{ ` + this + ` }` parses back to `p`.
pub(crate) fn fmt_group(p: &GraphPattern, f: &mut Formatter<'_>) -> fmt::Result {
    if is_subquery(p) {
        return fmt_select(p, None, Form::SubSelect, f);
    }
    fmt_sequence(p, f).map(|_| ())
}

/// Elements whose fold is `p`.
fn fmt_sequence(p: &GraphPattern, f: &mut Formatter<'_>) -> Result<Tail, fmt::Error> {
    match p {
        GraphPattern::Bgp { patterns } => {
            for (i, t) in patterns.iter().enumerate() {
                if i > 0 {
                    f.write_str(" ")?;
                }
                t.fmt(f)?;
                f.write_str(" .")?;
            }
            Ok(if patterns.is_empty() {
                Tail::Nothing
            } else {
                Tail::Triples
            })
        }
        GraphPattern::Path {
            subject,
            path,
            object,
        } => {
            write!(f, "{subject} {path} {object} .")?;
            Ok(Tail::Path)
        }
        GraphPattern::Join { inputs } => {
            let Some((first, rest)) = inputs.split_first() else {
                return Ok(Tail::Nothing);
            };
            let mut tail = fmt_prefix(first, f)?;
            for input in rest {
                tail = fmt_element(input, tail, f)?;
            }
            Ok(tail)
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            space(fmt_prefix(left, f)?, f)?;
            f.write_str("OPTIONAL { ")?;
            match expression {
                Some(e) => {
                    space(fmt_prefix(right, f)?, f)?;
                    fmt_filter(e, f)?;
                }
                // A group that is a filter would become the optional's condition: keep
                // it a filter with a subquery around.
                None if matches!(right.as_ref(), GraphPattern::Filter { .. }) => {
                    f.write_str("SELECT * WHERE ")?;
                    fmt_braced(right, f)?;
                }
                None => fmt_group(right, f)?,
            }
            f.write_str(" }")?;
            Ok(Tail::Other)
        }
        GraphPattern::Lateral { left, right } => {
            space(fmt_prefix(left, f)?, f)?;
            f.write_str("LATERAL ")?;
            fmt_braced(right, f)?;
            Ok(Tail::Other)
        }
        GraphPattern::Minus { left, right } => {
            space(fmt_prefix(left, f)?, f)?;
            f.write_str("MINUS ")?;
            fmt_braced(right, f)?;
            Ok(Tail::Other)
        }
        GraphPattern::Extend { inner, bindings } => {
            space(fmt_prefix(inner, f)?, f)?;
            for (i, (variable, expression)) in bindings.iter().enumerate() {
                if i > 0 {
                    f.write_str(" ")?;
                }
                write!(f, "BIND({expression} AS {variable})")?;
            }
            Ok(Tail::Other)
        }
        GraphPattern::Filter { expr, inner } => {
            space(fmt_prefix(inner, f)?, f)?;
            fmt_filter(expr, f)?;
            Ok(Tail::Other)
        }
        other => fmt_element(other, Tail::Nothing, f),
    }
}

/// Elements whose fold is `p`, to be followed by more: a filter would take in what
/// follows, so it goes in braces.
fn fmt_prefix(p: &GraphPattern, f: &mut Formatter<'_>) -> Result<Tail, fmt::Error> {
    if matches!(p, GraphPattern::Filter { .. }) {
        fmt_braced(p, f)?;
        return Ok(Tail::Other);
    }
    fmt_sequence(p, f)
}

fn space(tail: Tail, f: &mut Formatter<'_>) -> fmt::Result {
    if tail == Tail::Nothing {
        Ok(())
    } else {
        f.write_str(" ")
    }
}

/// `p` as one element after elements ending in `tail`, joined to them.
fn fmt_element(p: &GraphPattern, tail: Tail, f: &mut Formatter<'_>) -> Result<Tail, fmt::Error> {
    match p {
        // Triples join the block before them unless that would merge two basic graph
        // patterns into one: after triples or a path the block is still open, and a pattern's
        // triples come before its paths, so a basic graph pattern there is another one.
        GraphPattern::Bgp { patterns }
            if !patterns.is_empty() && !matches!(tail, Tail::Triples | Tail::Path) =>
        {
            space(tail, f)?;
            fmt_sequence(p, f)
        }
        GraphPattern::Path { .. } => {
            space(tail, f)?;
            fmt_sequence(p, f)
        }
        GraphPattern::Union { .. } => {
            space(tail, f)?;
            fmt_union(p, f)?;
            Ok(Tail::Other)
        }
        GraphPattern::Graph { name, inner } => {
            space(tail, f)?;
            write!(f, "GRAPH {name} ")?;
            fmt_braced(inner, f)?;
            Ok(Tail::Other)
        }
        GraphPattern::Service {
            name,
            inner,
            silent,
        } => {
            space(tail, f)?;
            f.write_str(if *silent {
                "SERVICE SILENT "
            } else {
                "SERVICE "
            })?;
            write!(f, "{name} ")?;
            fmt_braced(inner, f)?;
            Ok(Tail::Other)
        }
        GraphPattern::Values {
            variables,
            bindings,
        } => {
            space(tail, f)?;
            f.write_str("VALUES (")?;
            for v in variables {
                write!(f, " {v}")?;
            }
            f.write_str(" ) {")?;
            for row in bindings {
                f.write_str(" (")?;
                for value in row {
                    match value {
                        Some(value) => write!(f, " {value}")?,
                        None => f.write_str(" UNDEF")?,
                    }
                }
                f.write_str(" )")?;
            }
            f.write_str(" }")?;
            Ok(Tail::Other)
        }
        other => {
            space(tail, f)?;
            fmt_braced(other, f)?;
            Ok(Tail::Other)
        }
    }
}

/// `{ a } UNION { b } UNION …`.
fn fmt_union(p: &GraphPattern, f: &mut Formatter<'_>) -> fmt::Result {
    match p {
        GraphPattern::Union { inputs } => {
            for (i, input) in inputs.iter().enumerate() {
                if i > 0 {
                    f.write_str(" UNION ")?;
                }
                fmt_braced(input, f)?;
            }
            Ok(())
        }
        other => fmt_braced(other, f),
    }
}

/// Paths in parentheses, `separator` between them.
fn fmt_paths(
    paths: &[PropertyPathExpression],
    separator: &str,
    f: &mut Formatter<'_>,
) -> fmt::Result {
    f.write_str("(")?;
    for (i, path) in paths.iter().enumerate() {
        if i > 0 {
            f.write_str(separator)?;
        }
        fmt_path(path, f)?;
    }
    f.write_str(")")
}

// --- Queries ----------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    Select,
    SubSelect,
    Construct,
    Describe,
    Ask,
}

/// A query form's pattern: projection and modifiers from the algebra above the `WHERE`
/// pattern, as the parser built them (SPARQL 1.1 §18.2.4).
fn fmt_select(
    pattern: &GraphPattern,
    dataset: Option<&QueryDataset>,
    form: Form,
    f: &mut Formatter<'_>,
) -> fmt::Result {
    let mut p = pattern;
    let mut slice = None;
    let mut modifier = "";
    let mut projection = None;
    let mut order = None;
    if let GraphPattern::Slice {
        inner,
        start,
        length,
    } = p
    {
        slice = Some((*start, *length));
        p = inner;
    }
    match p {
        GraphPattern::Distinct { inner } => {
            modifier = " DISTINCT";
            p = inner;
        }
        GraphPattern::Reduced { inner } => {
            modifier = " REDUCED";
            p = inner;
        }
        _ => {}
    }
    if let GraphPattern::Project { inner, variables } = p {
        projection = Some(variables.as_slice());
        p = inner;
    }
    if let GraphPattern::OrderBy { inner, expression } = p {
        order = Some(expression.as_slice());
        p = inner;
    }

    // Above a group, the select expressions, VALUES and HAVING belong to the query, not
    // to its WHERE pattern.
    let mut expressions: Vec<(&Variable, &Expression)> = Vec::new();
    let mut values = None;
    let mut having = None;
    let mut group = None;
    {
        let mut q = p;
        let projected = |bindings: &[(Variable, Expression)]| {
            projection.is_some_and(|vars| bindings.iter().all(|(v, _)| vars.contains(v)))
        };
        let mut extends = Vec::new();
        if let GraphPattern::Extend { inner, bindings } = q
            && projected(bindings)
        {
            extends.extend(bindings.iter().map(|(v, e)| (v, e)));
            q = inner;
        }
        let mut found_values = None;
        if let GraphPattern::Join { inputs } = q
            && let [left, right] = inputs.as_slice()
            && matches!(right, GraphPattern::Values { .. })
            && leads_to_group(left)
        {
            found_values = Some(right);
            q = left;
        }
        let mut found_having = None;
        if let GraphPattern::Filter { expr, inner } = q
            && matches!(inner.as_ref(), GraphPattern::Group { .. })
        {
            found_having = Some(expr);
            q = inner;
        }
        if let GraphPattern::Group { .. } = q {
            expressions = extends;
            values = found_values;
            having = found_having;
            group = Some(q);
            p = q;
        } else if form == Form::Describe {
            // `DESCRIBE <iri>`: the IRI bound to a projected variable.
            if let GraphPattern::Extend { inner, bindings } = p
                && projected(bindings)
                && bindings
                    .iter()
                    .all(|(_, e)| matches!(e, Expression::NamedNode(_)))
            {
                expressions = bindings.iter().map(|(v, e)| (v, e)).collect();
                p = inner;
            }
        }
    }
    let (where_pattern, group_variables, aggregates): (&GraphPattern, &[Variable], Aggregates<'_>) =
        match group {
            Some(GraphPattern::Group {
                inner,
                variables,
                aggregates,
            }) => (inner, variables, aggregates),
            _ => (p, &[], &[]),
        };

    match form {
        Form::Select | Form::SubSelect => {
            f.write_str("SELECT")?;
            f.write_str(modifier)?;
            match projection {
                Some(vars) if !vars.is_empty() => {
                    for v in vars {
                        match expressions.iter().find(|(e, _)| *e == v) {
                            Some((_, e)) => write!(
                                f,
                                " ({} AS {v})",
                                Expr {
                                    expression: e,
                                    aggregates
                                }
                            )?,
                            None => write!(f, " {v}")?,
                        }
                    }
                }
                // A group with no projection above: its variables and aggregates.
                None if group.is_some() => {
                    for v in group_variables {
                        write!(f, " {v}")?;
                    }
                    for (v, aggregate) in aggregates {
                        f.write_str(" (")?;
                        fmt_aggregate(aggregate, f)?;
                        write!(f, " AS {v})")?;
                    }
                }
                _ => f.write_str(" *")?,
            }
        }
        Form::Describe => {
            f.write_str("DESCRIBE")?;
            match projection {
                Some(vars) if !vars.is_empty() => {
                    for v in vars {
                        match expressions.iter().find(|(e, _)| *e == v) {
                            Some((_, e)) => write!(f, " {e}")?,
                            None => write!(f, " {v}")?,
                        }
                    }
                }
                _ => f.write_str(" *")?,
            }
        }
        Form::Construct | Form::Ask => {}
    }
    if let Some(dataset) = dataset {
        write!(f, "{dataset}")?;
    }
    f.write_str(" WHERE ")?;
    fmt_braced(where_pattern, f)?;
    if !group_variables.is_empty() {
        f.write_str(" GROUP BY")?;
        for v in group_variables {
            write!(f, " {v}")?;
        }
    }
    if let Some(expr) = having {
        write!(
            f,
            " HAVING ({})",
            Expr {
                expression: expr,
                aggregates
            }
        )?;
    }
    if let Some(order) = order {
        f.write_str(" ORDER BY")?;
        for o in order {
            f.write_str(" ")?;
            fmt_order(o, aggregates, f)?;
        }
    }
    if let Some((start, length)) = slice {
        if let Some(length) = length {
            write!(f, " LIMIT {length}")?;
        }
        if start > 0 || length.is_none() {
            write!(f, " OFFSET {start}")?;
        }
    }
    if let Some(values) = values {
        f.write_str(" ")?;
        fmt_element(values, Tail::Nothing, f)?;
    }
    Ok(())
}

/// Whether `p` is a group under at most a `HAVING` filter.
fn leads_to_group(p: &GraphPattern) -> bool {
    match p {
        GraphPattern::Group { .. } => true,
        GraphPattern::Filter { inner, .. } => matches!(inner.as_ref(), GraphPattern::Group { .. }),
        _ => false,
    }
}

fn fmt_base(base: Option<&nrese_rdf::Iri<String>>, f: &mut Formatter<'_>) -> fmt::Result {
    match base {
        Some(base) => write!(f, "BASE <{}> ", base.as_str()),
        None => Ok(()),
    }
}

pub(crate) fn fmt_query(query: &Query, f: &mut Formatter<'_>) -> fmt::Result {
    fmt_base(query.base_iri(), f)?;
    match query {
        Query::Select {
            dataset, pattern, ..
        } => fmt_select(pattern, dataset.as_ref(), Form::Select, f),
        Query::Construct {
            template,
            dataset,
            pattern,
            ..
        } => {
            f.write_str("CONSTRUCT {")?;
            for t in template {
                write!(f, " {t} .")?;
            }
            f.write_str(" }")?;
            fmt_select(pattern, dataset.as_ref(), Form::Construct, f)
        }
        Query::Describe {
            dataset, pattern, ..
        } => fmt_select(pattern, dataset.as_ref(), Form::Describe, f),
        Query::Ask {
            dataset, pattern, ..
        } => {
            f.write_str("ASK")?;
            fmt_select(pattern, dataset.as_ref(), Form::Ask, f)
        }
    }
}

// --- Updates ----------------------------------------------------------------------------

pub(crate) fn fmt_update(update: &Update, f: &mut Formatter<'_>) -> fmt::Result {
    fmt_base(update.base_iri.as_ref(), f)?;
    for (i, operation) in update.operations.iter().enumerate() {
        if i > 0 {
            f.write_str(" ;\n")?;
        }
        fmt_operation(operation, f)?;
    }
    Ok(())
}

/// Quads as triples of the default graph and `GRAPH` blocks, in their order.
fn fmt_quads<'q, G: PartialEq + fmt::Display + 'q, T: fmt::Display + 'q>(
    quads: impl Iterator<Item = (Option<&'q G>, T)>,
    f: &mut Formatter<'_>,
) -> fmt::Result {
    f.write_str("{")?;
    let mut open: Option<&G> = None;
    for (graph, triple) in quads {
        if open != graph {
            if open.is_some() {
                f.write_str(" }")?;
            }
            if let Some(g) = graph {
                write!(f, " GRAPH {g} {{")?;
            }
            open = graph;
        }
        write!(f, " {triple} .")?;
    }
    if open.is_some() {
        f.write_str(" }")?;
    }
    f.write_str(" }")
}

/// A quad's triple, for [`fmt_quads`].
struct TripleOf<'q, S, P, O>(&'q S, &'q P, &'q O);

impl<S: fmt::Display, P: fmt::Display, O: fmt::Display> fmt::Display for TripleOf<'_, S, P, O> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.0, self.1, self.2)
    }
}

struct TermOf<'t>(&'t Term);

impl fmt::Display for TermOf<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        fmt_term(self.0, f)
    }
}

fn named_graph(g: &GraphName) -> Option<&GraphName> {
    match g {
        GraphName::DefaultGraph => None,
        named => Some(named),
    }
}

fn graph_pattern_name<'g>(
    g: &'g GraphNamePattern,
    with: Option<&GraphNamePattern>,
) -> Option<&'g GraphNamePattern> {
    match g {
        GraphNamePattern::DefaultGraph => None,
        g if Some(g) == with => None,
        g => Some(g),
    }
}

pub(crate) fn fmt_operation(
    operation: &GraphUpdateOperation,
    f: &mut Formatter<'_>,
) -> fmt::Result {
    match operation {
        GraphUpdateOperation::InsertData { data } => {
            f.write_str("INSERT DATA ")?;
            fmt_quads(
                data.iter().map(|q| {
                    (
                        named_graph(&q.graph_name),
                        TripleOf(&q.subject, &q.predicate, &TermOf(&q.object)).to_string(),
                    )
                }),
                f,
            )
        }
        GraphUpdateOperation::DeleteData { data } => {
            f.write_str("DELETE DATA ")?;
            fmt_quads(
                data.iter().map(|q| {
                    (
                        named_graph(&q.graph_name),
                        TripleOf(&q.subject, &q.predicate, &q.object).to_string(),
                    )
                }),
                f,
            )
        }
        GraphUpdateOperation::DeleteInsert {
            delete,
            insert,
            using,
            pattern,
        } => {
            // `WITH g` is what leaves the named graphs of the dataset open.
            let with = match using {
                Some(QueryDataset {
                    default,
                    named: None,
                }) if default.len() == 1 => Some(GraphNamePattern::NamedNode(default[0].clone())),
                _ => None,
            };
            if let Some(GraphNamePattern::NamedNode(g)) = &with {
                write!(f, "WITH {g} ")?;
            }
            if !delete.is_empty() || insert.is_empty() {
                f.write_str("DELETE ")?;
                fmt_quads(
                    delete.iter().map(|q: &GroundQuadPattern| {
                        (
                            graph_pattern_name(&q.graph_name, with.as_ref()),
                            TripleOf(&q.subject, &q.predicate, &q.object).to_string(),
                        )
                    }),
                    f,
                )?;
                f.write_str(" ")?;
            }
            if !insert.is_empty() {
                f.write_str("INSERT ")?;
                fmt_quads(
                    insert.iter().map(|q: &QuadPattern| {
                        (
                            graph_pattern_name(&q.graph_name, with.as_ref()),
                            TripleOf(&q.subject, &q.predicate, &q.object).to_string(),
                        )
                    }),
                    f,
                )?;
                f.write_str(" ")?;
            }
            if with.is_none()
                && let Some(using) = using
            {
                for g in &using.default {
                    write!(f, "USING {g} ")?;
                }
                for g in using.named.iter().flatten() {
                    write!(f, "USING NAMED {g} ")?;
                }
            }
            f.write_str("WHERE ")?;
            fmt_braced(pattern, f)
        }
        GraphUpdateOperation::Load {
            silent,
            source,
            destination,
        } => {
            f.write_str(if *silent { "LOAD SILENT " } else { "LOAD " })?;
            source.fmt(f)?;
            if let GraphName::NamedNode(g) = destination {
                write!(f, " INTO GRAPH {g}")?;
            }
            Ok(())
        }
        GraphUpdateOperation::Clear { silent, graph } => {
            f.write_str(if *silent { "CLEAR SILENT " } else { "CLEAR " })?;
            graph.fmt(f)
        }
        GraphUpdateOperation::Drop { silent, graph } => {
            f.write_str(if *silent { "DROP SILENT " } else { "DROP " })?;
            graph.fmt(f)
        }
        GraphUpdateOperation::Create { silent, graph } => {
            f.write_str(if *silent { "CREATE SILENT " } else { "CREATE " })?;
            write!(f, "GRAPH {graph}")
        }
        GraphUpdateOperation::Transfer {
            op,
            silent,
            from,
            to,
        } => {
            let silent = if *silent { " SILENT" } else { "" };
            write!(f, "{}{silent} {from} TO {to}", op.keyword())
        }
    }
}
