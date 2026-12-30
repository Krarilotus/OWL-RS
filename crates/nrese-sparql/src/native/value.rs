//! Term values for the native executor: SPARQL comparison, effective boolean value, and the
//! `ORDER BY` order, following SPARQL 1.1 §17; where the specification leaves room, the
//! reference evaluator shares these functions, and the choices are named where made.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use nrese_engine::term::PAYLOAD_BITS;
use nrese_engine::{TermId, TermKind};
use nrese_exec::UNDEF;
use nrese_rdf::vocab::{rdf, xsd};
use nrese_rdf::{Literal, Term};
use nrese_xsd::owl::Datatype;
use nrese_xsd::{
    Boolean, Date, DateTime, DayTimeDuration, Decimal, Double, Duration, Float, GDay, GMonth,
    GMonthDay, GYear, GYearMonth, Integer, Time, TimezoneOffset, YearMonthDuration,
};

/// A valid XSD integer strictly outside signed 64-bit range (`< i64::MIN` or `> i64::MAX`),
/// stored canonically as a sign and non-empty ASCII decimal digits with no leading zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigInteger {
    negative: bool,
    digits: String,
}

impl BigInteger {
    /// Converts to `xsd:decimal` if the value fits in `Decimal`'s 128-bit scaled range.
    pub fn to_decimal(&self) -> Option<Decimal> {
        let value = parse_signed_i128(self.negative, self.digits.as_bytes())?;
        Decimal::try_from(value).ok()
    }

    /// Rounds to `xsd:float` using IEEE 754 round-to-nearest-even (`±INF` past `f32::MAX`).
    pub fn to_float(&self) -> Float {
        // `f32::MAX` is ~3.40e38 (39 digits), so 40+ canonical digits always overflow.
        let magnitude = if self.digits.len() > 39 {
            f32::INFINITY
        } else {
            self.digits.parse::<f32>().unwrap_or(f32::INFINITY)
        };
        Float::from(if self.negative { -magnitude } else { magnitude })
    }

    /// Rounds to `xsd:double` using IEEE 754 round-to-nearest-even (`±INF` past `f64::MAX`).
    pub fn to_double(&self) -> Double {
        // `f64::MAX` is ~1.80e308 (309 digits), so 310+ canonical digits always overflow.
        let magnitude = if self.digits.len() > 309 {
            f64::INFINITY
        } else {
            self.digits.parse::<f64>().unwrap_or(f64::INFINITY)
        };
        Double::from(if self.negative { -magnitude } else { magnitude })
    }
}

impl Ord for BigInteger {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.negative, other.negative) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => self
                .digits
                .len()
                .cmp(&other.digits.len())
                .then_with(|| self.digits.cmp(&other.digits)),
            (true, true) => other
                .digits
                .len()
                .cmp(&self.digits.len())
                .then_with(|| other.digits.cmp(&self.digits)),
        }
    }
}

impl PartialOrd for BigInteger {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for BigInteger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.negative {
            f.write_str("-")?;
        }
        f.write_str(&self.digits)
    }
}

/// A term's value, as far as operators distinguish them.
#[derive(Debug, Clone)]
pub enum Value {
    Integer(Integer),
    /// An integer outside signed 64-bit range (any unbounded XSD integer subtype, or
    /// `xsd:unsignedLong` in `i64::MAX + 1..=u64::MAX`).
    BigInteger(BigInteger),
    Decimal(Decimal),
    Float(Float),
    Double(Double),
    Boolean(bool),
    /// A simple literal or `xsd:string`.
    String(String),
    LangString(String, String),
    Date(Date),
    DateTime(DateTime),
    Time(Time),
    GYear(GYear),
    GYearMonth(GYearMonth),
    GMonth(GMonth),
    GMonthDay(GMonthDay),
    GDay(GDay),
    Duration(Duration),
    YearMonthDuration(YearMonthDuration),
    DayTimeDuration(DayTimeDuration),
    Iri(String),
    Blank(String),
    /// A literal of another datatype, or an ill-formed typed literal: compared by identity.
    Other(Literal),
    /// A triple term (SPARQL 1.2): compared by identity.
    Triple(Box<nrese_rdf::Triple>),
}

/// Parses canonical ASCII decimal digits with a sign into `i128`, returning `None` on
/// overflow. Accumulates negatively so `i128::MIN` parses without special casing.
fn parse_signed_i128(negative: bool, digits: &[u8]) -> Option<i128> {
    let mut value: i128 = 0;
    for &b in digits {
        value = value.checked_mul(10)?.checked_sub(i128::from(b - b'0'))?;
    }
    if negative {
        Some(value)
    } else {
        value.checked_neg()
    }
}

/// Parses an XSD integer lexical form (`[+-]?[0-9]+`) subject to inclusive `(min, max)`
/// bounds (`None` = unbounded on that side). Values within `i64` stay on the zero-alloc
/// `Value::Integer` fast path; valid values outside `i64` become `Value::BigInteger`.
pub(crate) fn parse_integer(lexical: &str, min: Option<i128>, max: Option<i128>) -> Option<Value> {
    if let Ok(integer) = Integer::from_str(lexical) {
        let value = i128::from(i64::from(integer));
        if min.is_none_or(|lo| value >= lo) && max.is_none_or(|hi| value <= hi) {
            return Some(Value::Integer(integer));
        }
        return None;
    }
    let bytes = lexical.as_bytes();
    let (negative, rest) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        Some(b'+') => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    if rest.is_empty() || !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let stripped = rest
        .iter()
        .position(|&b| b != b'0')
        .map_or(&b"0"[..], |i| &rest[i..]);
    debug_assert!(stripped != b"0" && stripped.len() >= 19);
    let in_bounds = match parse_signed_i128(negative, stripped) {
        Some(value) => min.is_none_or(|lo| value >= lo) && max.is_none_or(|hi| value <= hi),
        None => {
            if negative {
                min.is_none()
            } else {
                max.is_none()
            }
        }
    };
    if !in_bounds {
        return None;
    }
    let digits = std::str::from_utf8(stripped)
        .expect("validated ASCII digits")
        .to_owned();
    Some(Value::BigInteger(BigInteger { negative, digits }))
}

/// The value of a literal whose `datatype` is derived from `xsd:integer`; `None` of any other.
/// Apart from [`Value::of_literal`], as the bounds would lie in its frame for every literal.
#[inline(never)]
fn derived_integer(lexical: &str, datatype: &str) -> Option<Value> {
    let (min, max) = Datatype::from_iri(datatype).and_then(Datatype::integer_bounds)?;
    parse_integer(lexical, min, max)
}

impl Value {
    pub fn of(term: &Term) -> Self {
        match term {
            Term::NamedNode(node) => Self::Iri(node.as_str().to_owned()),
            Term::BlankNode(node) => Self::Blank(node.as_str().to_owned()),
            Term::Literal(literal) => Self::of_literal(literal),
            Term::Triple(triple) => Self::Triple(triple.clone()),
        }
    }

    fn of_literal(literal: &Literal) -> Self {
        if let Some(language) = literal.language() {
            // A base direction (RDF 1.2): equal only to the same term.
            if literal.direction().is_some() {
                return Self::Other(literal.clone());
            }
            return Self::LangString(literal.value().to_owned(), language.to_owned());
        }
        let datatype = literal.datatype();
        let value = literal.value();
        let parsed = if datatype == xsd::STRING {
            Some(Self::String(value.to_owned()))
        } else if datatype == xsd::BOOLEAN {
            Boolean::from_str(value)
                .ok()
                .map(|b| Self::Boolean(b.into()))
        } else if datatype == xsd::DECIMAL {
            Decimal::from_str(value).ok().map(Self::Decimal)
        } else if datatype == xsd::DOUBLE {
            Double::from_str(value).ok().map(Self::Double)
        } else if datatype == xsd::FLOAT {
            Float::from_str(value).ok().map(Self::Float)
        } else if datatype == xsd::DATE {
            Date::from_str(value).ok().map(Self::Date)
        } else if datatype == xsd::DATE_TIME {
            DateTime::from_str(value).ok().map(Self::DateTime)
        } else if datatype == xsd::TIME {
            Time::from_str(value).ok().map(Self::Time)
        } else if datatype == xsd::DAY_TIME_DURATION {
            DayTimeDuration::from_str(value)
                .ok()
                .map(Self::DayTimeDuration)
        } else if datatype == xsd::YEAR_MONTH_DURATION {
            YearMonthDuration::from_str(value)
                .ok()
                .map(Self::YearMonthDuration)
        } else if datatype == xsd::DURATION {
            Duration::from_str(value).ok().map(Self::Duration)
        } else if datatype == xsd::G_YEAR {
            GYear::from_str(value).ok().map(Self::GYear)
        } else if datatype == xsd::G_YEAR_MONTH {
            GYearMonth::from_str(value).ok().map(Self::GYearMonth)
        } else if datatype == xsd::G_MONTH {
            GMonth::from_str(value).ok().map(Self::GMonth)
        } else if datatype == xsd::G_MONTH_DAY {
            GMonthDay::from_str(value).ok().map(Self::GMonthDay)
        } else if datatype == xsd::G_DAY {
            GDay::from_str(value).ok().map(Self::GDay)
        } else if datatype == xsd::INTEGER {
            match Integer::from_str(value) {
                Ok(integer) => Some(Self::Integer(integer)),
                Err(_) => parse_integer(value, None, None),
            }
        } else {
            derived_integer(value, datatype.as_str())
        };
        parsed.unwrap_or_else(|| Self::Other(literal.clone()))
    }

    pub(crate) fn is_numeric(&self) -> bool {
        matches!(
            self,
            Self::Integer(_)
                | Self::BigInteger(_)
                | Self::Decimal(_)
                | Self::Float(_)
                | Self::Double(_)
        )
    }

    /// A duration of any of the three types, as an `xsd:duration`.
    pub(crate) fn duration(&self) -> Option<Duration> {
        match self {
            Self::Duration(d) => Some(*d),
            Self::YearMonthDuration(d) => Some((*d).into()),
            Self::DayTimeDuration(d) => Some((*d).into()),
            _ => None,
        }
    }
}

/// An exact numeric value (`xsd:integer` / `xsd:decimal`), ordered by its exact
/// mathematical value on the real line.
#[derive(Debug, Clone, Copy)]
enum Exact<'a> {
    Decimal(Decimal),
    Big(&'a BigInteger),
}

impl<'a> Exact<'a> {
    fn of(value: &'a Value) -> Option<Self> {
        match value {
            Value::Integer(i) => Some(Self::Decimal(Decimal::from(*i))),
            Value::BigInteger(b) => Some(Self::Big(b)),
            Value::Decimal(d) => Some(Self::Decimal(*d)),
            _ => None,
        }
    }
}

impl PartialEq for Exact<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Exact<'_> {}

impl PartialOrd for Exact<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Exact<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (*self, *other) {
            (Self::Decimal(x), Self::Decimal(y)) => x.cmp(&y),
            (Self::Big(x), Self::Big(y)) => x.cmp(y),
            (Self::Decimal(d), Self::Big(b)) => match b.to_decimal() {
                Some(bd) => d.cmp(&bd),
                // `b` lies strictly outside Decimal's range: negative < every Decimal < positive.
                None => {
                    if b.negative {
                        Ordering::Greater
                    } else {
                        Ordering::Less
                    }
                }
            },
            (Self::Big(b), Self::Decimal(d)) => match b.to_decimal() {
                Some(bd) => bd.cmp(&d),
                None => {
                    if b.negative {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    }
                }
            },
        }
    }
}

/// Numeric comparison with SPARQL type promotion (integer → decimal → float → double).
fn compare_numeric(a: &Value, b: &Value) -> Option<Ordering> {
    use Value::{BigInteger as B, Decimal as D, Float as F, Integer as I};
    match (a, b) {
        (I(x), I(y)) => x.partial_cmp(y),
        (I(_) | B(_) | D(_), I(_) | B(_) | D(_)) => Some(Exact::of(a)?.cmp(&Exact::of(b)?)),
        (I(_) | B(_) | D(_) | F(_), I(_) | B(_) | D(_) | F(_)) => {
            to_float(a)?.partial_cmp(&to_float(b)?)
        }
        _ => to_double(a)?.partial_cmp(&to_double(b)?),
    }
}

fn to_float(value: &Value) -> Option<Float> {
    match value {
        Value::Integer(i) => Some(Float::from(*i)),
        Value::BigInteger(b) => Some(b.to_float()),
        Value::Decimal(d) => Some(Float::from(*d)),
        Value::Float(f) => Some(*f),
        _ => None,
    }
}

fn to_double(value: &Value) -> Option<Double> {
    match value {
        Value::Integer(i) => Some(Double::from(*i)),
        Value::BigInteger(b) => Some(b.to_double()),
        Value::Decimal(d) => Some(Double::from(*d)),
        Value::Float(f) => Some(Double::from(*f)),
        Value::Double(d) => Some(*d),
        _ => None,
    }
}

/// `<`, `>`, `<=`, `>=` as operators: `None` is a type error, `Some(None)` a number
/// unordered with NaN, for which XPath's op:numeric-less-than and op:numeric-greater-than
/// give false.
pub(crate) fn compare_rel(a: &Value, b: &Value) -> Option<Option<Ordering>> {
    if a.is_numeric() && b.is_numeric() {
        return Some(compare_numeric(a, b));
    }
    compare(a, b).map(Some)
}

/// `<`, `>`, `<=`, `>=`: `None` is a type error (or a number unordered with NaN).
pub fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    if a.is_numeric() && b.is_numeric() {
        return compare_numeric(a, b);
    }
    match (a, b) {
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        (Value::LangString(x, lx), Value::LangString(y, ly)) if lx == ly => Some(x.cmp(y)),
        (Value::Boolean(x), Value::Boolean(y)) => Some(x.cmp(y)),
        (Value::Date(x), Value::Date(y)) => x.partial_cmp(y),
        (Value::DateTime(x), Value::DateTime(y)) => x.partial_cmp(y),
        (Value::Time(x), Value::Time(y)) => x.partial_cmp(y),
        (Value::GYear(x), Value::GYear(y)) => x.partial_cmp(y),
        (Value::GYearMonth(x), Value::GYearMonth(y)) => x.partial_cmp(y),
        (Value::GMonth(x), Value::GMonth(y)) => x.partial_cmp(y),
        (Value::GMonthDay(x), Value::GMonthDay(y)) => x.partial_cmp(y),
        (Value::GDay(x), Value::GDay(y)) => x.partial_cmp(y),
        _ => a.duration()?.partial_cmp(&b.duration()?),
    }
}

/// `=` (RDFterm-equal extended by value equality): `None` is a type error.
pub fn equals(a: &Value, b: &Value) -> Option<bool> {
    if a.is_numeric() && b.is_numeric() {
        // Per XPath op:numeric-equal, NaN compares unequal to every numeric value (false,
        // never a type error), so `!=` evaluates to true.
        return Some(compare_numeric(a, b) == Some(Ordering::Equal));
    }
    match (a, b) {
        (Value::Iri(x), Value::Iri(y)) | (Value::Blank(x), Value::Blank(y)) => Some(x == y),
        (Value::String(x), Value::String(y)) => Some(x == y),
        (Value::LangString(x, lx), Value::LangString(y, ly)) => {
            Some(x == y && lx.eq_ignore_ascii_case(ly))
        }
        (Value::Boolean(x), Value::Boolean(y)) => Some(x == y),
        // With a timezone on one side only the order is undetermined (`<` is an error),
        // but the two are not equal: `=` is false and `!=` true.
        (Value::Date(x), Value::Date(y)) => Some(x == y),
        (Value::DateTime(x), Value::DateTime(y)) => Some(x == y),
        (Value::Time(x), Value::Time(y)) => Some(x == y),
        (Value::GYear(x), Value::GYear(y)) => Some(x == y),
        (Value::GYearMonth(x), Value::GYearMonth(y)) => Some(x == y),
        (Value::GMonth(x), Value::GMonth(y)) => Some(x == y),
        (Value::GMonthDay(x), Value::GMonthDay(y)) => Some(x == y),
        (Value::GDay(x), Value::GDay(y)) => Some(x == y),
        // Durations are equal across their types (`"P1Y"^^xsd:duration` = `"P12M"^^xsd:yearMonthDuration`).
        (x, y) if x.duration().is_some() && y.duration().is_some() => {
            Some(x.duration() == y.duration())
        }
        (Value::Other(x), Value::Other(y)) if x == y => Some(true),
        // Triple terms (SPARQL 1.2): the same subject and predicate, and objects equal as
        // values (`<<( :a :b 123 )>> = <<( :a :b 123.0 )>>`).
        (Value::Triple(x), Value::Triple(y)) => {
            if x.subject != y.subject || x.predicate != y.predicate {
                return Some(false);
            }
            equals(&Value::of(&x.object), &Value::of(&y.object))
        }
        (Value::Triple(_), _) | (_, Value::Triple(_)) => Some(false),
        // Different kinds of term (IRI vs literal, …) are simply unequal; two literals of
        // types we can't compare are a type error unless identical.
        (Value::Iri(_) | Value::Blank(_), _) | (_, Value::Iri(_) | Value::Blank(_)) => Some(false),
        // A language-tagged string equals no typed literal, whatever its datatype means.
        (Value::LangString(..), Value::Other(_)) | (Value::Other(_), Value::LangString(..)) => {
            Some(false)
        }
        (Value::Other(_), _) | (_, Value::Other(_)) => None,
        _ => Some(false),
    }
}

/// SPARQL's `langMatches` (RFC 4647 basic filtering): whether the language tag `tag`
/// matches `range`; `*` matches every non-empty tag.
pub fn lang_matches(tag: &str, range: &str) -> bool {
    if range == "*" {
        return !tag.is_empty();
    }
    tag.len() >= range.len()
        && tag.is_char_boundary(range.len())
        && tag[..range.len()].eq_ignore_ascii_case(range)
        && (tag.len() == range.len() || tag.as_bytes()[range.len()] == b'-')
}

/// Effective boolean value (SPARQL §17.2.2); `None` is a type error.
pub(crate) fn effective_boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Boolean(b) => Some(*b),
        Value::String(s) => Some(!s.is_empty()),
        Value::Integer(i) => Some(*i != Integer::from(0)),
        // BigInteger is strictly outside i64, so never zero.
        Value::BigInteger(_) => Some(true),
        Value::Decimal(d) => Some(*d != Decimal::from(0)),
        Value::Float(f) => Some(!(f.is_nan() || *f == Float::from(0.))),
        Value::Double(d) => Some(!(d.is_nan() || *d == Double::from(0.))),
        _ => None,
    }
}

/// A term with its literal value parsed once: for sorting many terms, where [`order`]
/// would parse both literals at every comparison.
pub struct Sortable {
    term: Option<Term>,
    value: Option<Value>,
}

impl Sortable {
    pub fn new(term: Option<Term>) -> Self {
        let value = match &term {
            Some(Term::Literal(literal)) => Some(Value::of_literal(literal)),
            _ => None,
        };
        Self { term, value }
    }

    /// [`order`] of the two terms.
    pub fn order(&self, other: &Self) -> Ordering {
        match (&self.term, &self.value, &other.term, &other.value) {
            (Some(Term::Literal(x)), Some(xv), Some(Term::Literal(y)), Some(yv)) => {
                order_literals(xv, x, yv, y)
            }
            _ => order(self.term.as_ref(), other.term.as_ref()),
        }
    }
}

/// `ORDER BY` order (SPARQL §15.1): unbound < blank nodes < IRIs < literals < triple
/// terms. It is a total order, as sorting needs (a comparison that isn't one makes a sort
/// panic or return a wrong order): literals first by their kind of value (numbers,
/// booleans, strings, language-tagged strings by language, each date and time type,
/// durations, the rest), then by value within it, then by lexical form, datatype, language
/// and direction. Where SPARQL's `<` orders two values, this order agrees; where `<` leaves
/// them unordered (a number and a string, dates with and without a timezone close to each
/// other, durations of months and of days, NaN), the order is this implementation's
/// choice (§15.1 leaves it to the implementation), made per value, never per pair: a
/// choice per pair (by value where comparable, else by text) is not transitive (2 < 10 by
/// value, "10" < "15" < "2" by text).
pub fn order(a: Option<&Term>, b: Option<&Term>) -> Ordering {
    fn rank(term: Option<&Term>) -> u8 {
        match term {
            None => 0,
            Some(Term::BlankNode(_)) => 1,
            Some(Term::NamedNode(_)) => 2,
            Some(Term::Literal(_)) => 3,
            // SPARQL 1.2: triple terms after literals.
            Some(Term::Triple(_)) => 4,
        }
    }
    match (a, b) {
        // Triple terms by subject, then predicate, then object.
        (Some(Term::Triple(x)), Some(Term::Triple(y))) => {
            let subject = |t: &nrese_rdf::Triple| Term::from(t.subject.clone());
            order(Some(&subject(x)), Some(&subject(y)))
                .then_with(|| x.predicate.as_str().cmp(y.predicate.as_str()))
                .then_with(|| order(Some(&x.object), Some(&y.object)))
        }
        (Some(Term::BlankNode(x)), Some(Term::BlankNode(y))) => x.as_str().cmp(y.as_str()),
        (Some(Term::NamedNode(x)), Some(Term::NamedNode(y))) => x.as_str().cmp(y.as_str()),
        // Two texts, compared where they stand: a value would be a copy of each.
        (Some(Term::Literal(x)), Some(Term::Literal(y)))
            if [x, y]
                .iter()
                .all(|text| text.is_plain() && text.language().is_none()) =>
        {
            x.value().cmp(y.value())
        }
        (Some(Term::Literal(x)), Some(Term::Literal(y))) if x == y => Ordering::Equal,
        (Some(Term::Literal(x)), Some(Term::Literal(y))) => order_numbers(x, y)
            .unwrap_or_else(|| order_literals(&Value::of_literal(x), x, &Value::of_literal(y), y)),
        _ => rank(a).cmp(&rank(b)),
    }
}

/// [`order_literals`] of two numbers, dates or times of one datatype that differ in value, read
/// without a [`Value`] of each. `None` for any other two, NaN and a text that is none of its
/// datatype among them.
fn order_numbers(x: &Literal, y: &Literal) -> Option<Ordering> {
    fn read<T: FromStr>(x: &Literal, y: &Literal) -> Option<(T, T)> {
        let alike = x.datatype() == y.datatype();
        alike.then(|| Some((x.value().parse().ok()?, y.value().parse().ok()?)))?
    }
    let order = match x.datatype().as_str().strip_prefix(xsd::NAMESPACE)? {
        "double" => read::<Double>(x, y).and_then(|(x, y)| x.partial_cmp(&y)),
        "decimal" => read::<Decimal>(x, y).map(|(x, y)| x.cmp(&y)),
        "integer" => read::<Integer>(x, y).map(|(x, y)| x.cmp(&y)),
        "date" => read::<Date>(x, y).map(|(x, y)| utc(x, y, Date::or_timezone)),
        "dateTime" => read::<DateTime>(x, y).map(|(x, y)| utc(x, y, DateTime::or_timezone)),
        "time" => read::<Time>(x, y).map(|(x, y)| utc(x, y, Time::or_timezone)),
        "gYear" => read::<GYear>(x, y).map(|(x, y)| utc(x, y, GYear::or_timezone)),
        "gYearMonth" => read::<GYearMonth>(x, y).map(|(x, y)| utc(x, y, GYearMonth::or_timezone)),
        "gMonth" => read::<GMonth>(x, y).map(|(x, y)| utc(x, y, GMonth::or_timezone)),
        "gMonthDay" => read::<GMonthDay>(x, y).map(|(x, y)| utc(x, y, GMonthDay::or_timezone)),
        "gDay" => read::<GDay>(x, y).map(|(x, y)| utc(x, y, GDay::or_timezone)),
        _ => None,
    };
    order.filter(|order| order.is_ne())
}

/// [`order`] of equal inline integers is by datatype IRI: each datatype's rank among the
/// 13 IRIs, by the engine's derived datatype code; `xsd:integer` is [`INTEGER_RANK`].
const DERIVED_RANK: [u8; 12] = [6, 4, 3, 1, 8, 0, 5, 11, 10, 12, 9, 7];
const INTEGER_RANK: u8 = 2;

/// The payload layout the engine's typed-literal encoder writes for inline integers
/// (`encode_integer` and `encode_derived` in `nrese_engine`'s `term::inline`): an
/// `xsd:integer`'s payload is its value plus 2^59; a derived integer's holds its value
/// plus 2^55 above a 4-bit datatype code. `DERIVED_OFFSET` moves the second onto the first.
const CODE_BITS: u32 = 4;
const DERIVED_OFFSET: u64 = (1 << (PAYLOAD_BITS - 1)) - (1 << (PAYLOAD_BITS - CODE_BITS - 1));

/// An order key of `id`: its value plus 2^59, above its datatype's rank in the low 4 bits.
/// It takes the ids of inline integers (`xsd:integer` and the datatypes derived from it,
/// each a canonical lexical form), and the comparison of two keys is [`order`] of the two
/// terms; [`order_key_id`] gives the id back; no key is 0 or `u64::MAX`. `None` for other
/// ids (dictionary literals, other types), whose order is [`order`]'s own, and for a
/// derived integer's id with a datatype code no datatype has.
#[inline]
pub(crate) fn order_key(id: TermId) -> Option<u64> {
    let payload = id.payload();
    let (offset, rank) = match id.kind() {
        TermKind::Integer => (payload, INTEGER_RANK),
        TermKind::DerivedInteger => (
            (payload >> CODE_BITS) + DERIVED_OFFSET,
            *DERIVED_RANK.get((payload & ((1 << CODE_BITS) - 1)) as usize)?,
        ),
        _ => return None,
    };
    Some(offset << 4 | rank as u64)
}

/// The id of an [`order_key`].
pub(crate) fn order_key_id(key: u64) -> TermId {
    let offset = key >> 4;
    let rank = (key & 15) as u8;
    TermId::from_raw(match DERIVED_RANK.iter().position(|&r| r == rank) {
        None => (TermKind::Integer as u64) << PAYLOAD_BITS | offset,
        Some(code) => {
            (TermKind::DerivedInteger as u64) << PAYLOAD_BITS
                | (offset - DERIVED_OFFSET) << CODE_BITS
                | code as u64
        }
    })
}

/// The rank of an inline integer's datatype among the 13 datatype IRIs ([`order_key`]'s
/// low bits); `None` where [`order_key`] is.
#[inline]
pub(crate) fn inline_integer_rank(id: TermId) -> Option<u64> {
    order_key(id).map(|key| key & 15)
}

/// Over a column's ids (`UNDEF` aside): `None` unless each is an inline integer; then whether they
/// hold several datatypes, as [`inline_integer_rank`] tells them apart, and whether one has no
/// order key. Each id's datatype is its kind's tag above a derived integer's code (0 for
/// `xsd:integer`), with every code no datatype has as one. Up to the first id of another datatype
/// than the first's, only that is asked; from there on it stops within 64 ids of one that isn't
/// an inline integer.
pub(crate) fn inline_integer_datatypes(ids: &[u64]) -> Option<(bool, bool)> {
    const DERIVED: u64 = TermKind::DerivedInteger as u64;
    const INTEGER: u64 = (TermKind::Integer as u64) << CODE_BITS;
    const KEYLESS: u64 = DERIVED << CODE_BITS | DERIVED_RANK.len() as u64;
    let datatype = |raw: u64| {
        let tag = raw >> PAYLOAD_BITS;
        let code = (raw & ((1 << CODE_BITS) - 1)).min(DERIVED_RANK.len() as u64);
        (tag << CODE_BITS) | (code * u64::from(tag == DERIVED))
    };
    let Some(&first) = ids.iter().find(|&&raw| raw != UNDEF) else {
        return Some((false, false));
    };
    let derived = first >> PAYLOAD_BITS == DERIVED;
    if !derived && datatype(first) != INTEGER {
        return None;
    }
    let code = u64::from(derived) * ((1 << CODE_BITS) - 1);
    let as_first = |raw: u64| (raw ^ first) & (u64::MAX << PAYLOAD_BITS | code) == 0;
    let same = ids.iter().take_while(|&&raw| as_first(raw) || raw == UNDEF);
    let rest = &ids[same.count()..];
    let first = datatype(first);
    let (mut several, mut keyless) = (false, first == KEYLESS);
    for chunk in rest.chunks(64) {
        let mut other = false;
        for &raw in chunk {
            let (bound, datatype) = (raw != UNDEF, datatype(raw));
            other |= bound & (datatype != INTEGER) & (datatype >> CODE_BITS != DERIVED);
            several |= bound & (datatype != first);
            keyless |= bound & (datatype == KEYLESS);
        }
        if other {
            return None;
        }
    }
    Some((several, keyless))
}

/// [`order`] of two literals, given their values.
fn order_literals(xv: &Value, x: &Literal, yv: &Value, y: &Literal) -> Ordering {
    kind(xv)
        .cmp(&kind(yv))
        .then_with(|| within_kind(xv, yv))
        .then_with(|| {
            // The canonical forms ("03" as "3", an xsd:int as an xsd:integer), then the
            // datatype, the language and the base direction (last, so strings differing
            // only in it don't tie).
            let (Term::Literal(x), Term::Literal(y)) =
                (canonical(x.clone().into()), canonical(y.clone().into()))
            else {
                unreachable!("canonical keeps literals literals")
            };
            (
                x.value(),
                x.datatype(),
                x.language(),
                x.direction().map(|d| d.as_str()),
            )
                .cmp(&(
                    y.value(),
                    y.datatype(),
                    y.language(),
                    y.direction().map(|d| d.as_str()),
                ))
        })
        // Literals of one canonical form ("1" and "01") by their own lexical form and
        // datatype: the order is total over distinct terms, so every evaluation (and
        // every `LIMIT` cutting through equal values) takes the same one first.
        .then_with(|| (x.value(), x.datatype()).cmp(&(y.value(), y.datatype())))
}

/// The kinds of literal value `ORDER BY` ranks apart ([`order`]).
fn kind(value: &Value) -> u8 {
    match value {
        Value::Integer(_)
        | Value::BigInteger(_)
        | Value::Decimal(_)
        | Value::Float(_)
        | Value::Double(_) => 0,
        Value::Boolean(_) => 1,
        Value::String(_) => 2,
        Value::LangString(..) => 3,
        Value::Date(_) => 4,
        Value::DateTime(_) => 5,
        Value::Time(_) => 6,
        Value::GYear(_) => 7,
        Value::GYearMonth(_) => 8,
        Value::GMonth(_) => 9,
        Value::GMonthDay(_) => 10,
        Value::GDay(_) => 11,
        Value::Duration(_) | Value::YearMonthDuration(_) | Value::DayTimeDuration(_) => 12,
        Value::Other(_) | Value::Iri(_) | Value::Blank(_) | Value::Triple(_) => 13,
    }
}

/// Two values of one [`kind`] by a key of each (so the result is transitive), equal where
/// the key is: numbers as doubles (NaN first; an integer or decimal before a float or
/// double of the same double value, integers and decimals among themselves exactly), dates
/// and times without a timezone as if in UTC (where `<` orders them, the same order),
/// durations by their average length (months of 30.436875 days), then months and seconds.
fn within_kind(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Boolean(x), Value::Boolean(y)) => x.cmp(y),
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::LangString(x, lx), Value::LangString(y, ly)) => (lx, x).cmp(&(ly, y)),
        (Value::Date(x), Value::Date(y)) => utc(*x, *y, Date::or_timezone),
        (Value::DateTime(x), Value::DateTime(y)) => utc(*x, *y, DateTime::or_timezone),
        (Value::Time(x), Value::Time(y)) => utc(*x, *y, Time::or_timezone),
        (Value::GYear(x), Value::GYear(y)) => utc(*x, *y, GYear::or_timezone),
        (Value::GYearMonth(x), Value::GYearMonth(y)) => utc(*x, *y, GYearMonth::or_timezone),
        (Value::GMonth(x), Value::GMonth(y)) => utc(*x, *y, GMonth::or_timezone),
        (Value::GMonthDay(x), Value::GMonthDay(y)) => utc(*x, *y, GMonthDay::or_timezone),
        (Value::GDay(x), Value::GDay(y)) => utc(*x, *y, GDay::or_timezone),
        (Value::Integer(x), Value::Integer(y)) => x.cmp(y),
        _ if a.is_numeric() && b.is_numeric() => match (Exact::of(a), Exact::of(b)) {
            // As their keys order them: a double is never less than that of a smaller number.
            (Some(x), Some(y)) => x.cmp(&y),
            _ => numeric_key(a).cmp(&numeric_key(b)),
        },
        _ => match (a.duration(), b.duration()) {
            // As their keys order them: with the same months the length never falls as the seconds grow.
            (Some(x), Some(y)) if x.all_months() == y.all_months() => {
                x.as_seconds().cmp(&y.as_seconds())
            }
            (Some(x), Some(y)) => duration_key(x).cmp(&duration_key(y)),
            _ => Ordering::Equal,
        },
    }
}

/// Two dates or times of one type, each without a timezone taken as in UTC: then both have
/// one, and their instants are totally ordered.
fn utc<T: PartialOrd + Copy>(x: T, y: T, or_timezone: fn(T, TimezoneOffset) -> T) -> Ordering {
    or_timezone(x, TimezoneOffset::UTC)
        .partial_cmp(&or_timezone(y, TimezoneOffset::UTC))
        .unwrap_or(Ordering::Equal)
}

/// A number's key for [`within_kind`]: whether it is a number at all (NaN isn't), its
/// double value (-0 as 0), its exact-vs-floating bucket (`-INF` floats before negative
/// integers past `-f64::MAX`, exact values in the middle, other floats/doubles including
/// `+INF` after), and the exact value of an integer or decimal.
fn numeric_key(value: &Value) -> (bool, OrderedDouble, u8, Option<Exact<'_>>) {
    let double = to_double(value).map_or(f64::NAN, f64::from);
    let exact = Exact::of(value);
    let bucket = if exact.is_some() {
        1
    } else if double == f64::NEG_INFINITY {
        0
    } else {
        2
    };
    (
        !double.is_nan(),
        OrderedDouble(if double == 0. { 0. } else { double }),
        bucket,
        exact,
    )
}

/// A duration's key for [`within_kind`]: its average length in seconds, then its months
/// and seconds.
fn duration_key(duration: Duration) -> (OrderedDouble, i64, Decimal) {
    const MONTH_SECONDS: f64 = 30.436_875 * 86_400.;
    let seconds = f64::from(Double::from(duration.as_seconds()));
    (
        OrderedDouble(duration.all_months() as f64 * MONTH_SECONDS + seconds),
        duration.all_months(),
        duration.as_seconds(),
    )
}

/// A double ordered by [`f64::total_cmp`] (keys hold no NaN, see [`numeric_key`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct OrderedDouble(f64);

impl Eq for OrderedDouble {}

impl PartialOrd for OrderedDouble {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedDouble {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.0.is_nan() && other.0.is_nan() {
            return Ordering::Equal;
        }
        self.0.total_cmp(&other.0)
    }
}

/// A literal of a core XSD type in its value's canonical form (derived integer types as
/// xsd:integer), for casts and for the implementation-defined tail of the ORDER BY order;
/// other terms unchanged. Stored terms that are bound directly keep their lexical form.
pub fn canonical(term: Term) -> Term {
    let Term::Literal(literal) = &term else {
        return term;
    };
    let canonical = |lexical: String| literal.with_value(lexical).into();
    match Value::of_literal(literal) {
        // Every integer type becomes xsd:integer.
        Value::Integer(i) => Literal::new_typed_literal(i.to_string(), xsd::INTEGER).into(),
        Value::BigInteger(b) => Literal::new_typed_literal(b.to_string(), xsd::INTEGER).into(),
        Value::Decimal(d) => canonical(d.to_string()),
        Value::Double(d) => canonical(d.to_string()),
        Value::Float(f) => canonical(f.to_string()),
        Value::Boolean(b) => canonical(b.to_string()),
        Value::Date(d) => canonical(d.to_string()),
        Value::DateTime(d) => canonical(d.to_string()),
        Value::Time(d) => canonical(d.to_string()),
        Value::GYear(d) => canonical(d.to_string()),
        Value::GYearMonth(d) => canonical(d.to_string()),
        Value::GMonth(d) => canonical(d.to_string()),
        Value::GMonthDay(d) => canonical(d.to_string()),
        Value::GDay(d) => canonical(d.to_string()),
        Value::Duration(d) => canonical(d.to_string()),
        Value::YearMonthDuration(d) => canonical(d.to_string()),
        Value::DayTimeDuration(d) => canonical(d.to_string()),
        _ => term,
    }
}

/// The literal for a boolean result.
pub(crate) fn boolean_term(value: bool) -> Term {
    Literal::new_typed_literal(if value { "true" } else { "false" }, xsd::BOOLEAN).into()
}

/// True for `rdf:langString`-typed literals; used by `DATATYPE` and `LANG`.
pub(crate) fn is_lang_string(literal: &Literal) -> bool {
    literal.datatype() == rdf::LANG_STRING
}

#[cfg(test)]
mod tests {
    use nrese_rdf::NamedNode;

    use super::*;

    fn typed(lexical: &str, datatype: &str) -> Term {
        let iri = NamedNode::new_unchecked(format!("{}{datatype}", xsd::NAMESPACE));
        Literal::new_typed_literal(lexical, nrese_rdf::Datatype::new(iri).unwrap()).into()
    }

    /// An integer-derived literal outside its datatype's range is ill-typed: not a number
    /// (so arithmetic on it is an error), but a literal of its own (found by the Jena oracle:
    /// `"300"^^xsd:byte * 1.5` was 450).
    #[test]
    fn integers_outside_their_derived_range_are_not_numbers() {
        for (lexical, datatype, number) in [
            ("127", "byte", true),
            ("128", "byte", false),
            ("300", "byte", false),
            ("-129", "byte", false),
            ("255", "unsignedByte", true),
            ("256", "unsignedByte", false),
            ("-1", "unsignedInt", false),
            ("0", "positiveInteger", false),
            ("0", "nonNegativeInteger", true),
            ("-0", "nonNegativeInteger", true),
            ("-1", "nonNegativeInteger", false),
            ("1", "negativeInteger", false),
            ("2147483648", "int", false),
            ("2147483647", "int", true),
            ("123456789012", "integer", true),
            ("+7", "integer", true),
            ("007", "integer", true),
            (" 7", "integer", false),
            ("7 ", "byte", false),
            ("7.0", "integer", false),
            ("32767", "short", true),
            ("32768", "short", false),
            ("-32768", "short", true),
            ("-32769", "short", false),
            ("65535", "unsignedShort", true),
            ("65536", "unsignedShort", false),
            ("-2147483648", "int", true),
            ("-2147483649", "int", false),
            ("0", "nonPositiveInteger", true),
            ("1", "nonPositiveInteger", false),
            ("7", "token", false),
            ("7", "unknownType", false),
        ] {
            let value = Value::of(&typed(lexical, datatype));
            assert_eq!(
                matches!(value, Value::Integer(_)),
                number,
                "{lexical}^^xsd:{datatype}"
            );
        }
    }

    #[test]
    fn big_integer_bounds_and_canonical_forms() {
        let huge_pos = format!("1{}", "0".repeat(400));
        let huge_neg = format!("-1{}", "0".repeat(400));
        // Values fitting in i64 stay on the Value::Integer fast path.
        for (lexical, datatype) in [
            ("9223372036854775807", "integer"),
            ("-9223372036854775808", "integer"),
            ("9223372036854775807", "long"),
            ("9223372036854775807", "unsignedLong"),
            ("+0000000000000000000000000001", "positiveInteger"),
            ("-0000000000000000000000000000", "nonNegativeInteger"),
        ] {
            assert!(
                matches!(Value::of(&typed(lexical, datatype)), Value::Integer(_)),
                "expected Value::Integer for {lexical}^^xsd:{datatype}"
            );
        }
        // Valid integers outside i64 become Value::BigInteger with canonical Display.
        for (lexical, datatype, expected) in [
            ("9223372036854775808", "integer", "9223372036854775808"),
            (
                "+0009223372036854775808",
                "nonNegativeInteger",
                "9223372036854775808",
            ),
            (
                "9223372036854775808",
                "positiveInteger",
                "9223372036854775808",
            ),
            ("9223372036854775808", "unsignedLong", "9223372036854775808"),
            (
                "18446744073709551615",
                "unsignedLong",
                "18446744073709551615",
            ),
            ("18446744073709551616", "integer", "18446744073709551616"),
            ("-9223372036854775809", "integer", "-9223372036854775809"),
            (
                "-009223372036854775809",
                "negativeInteger",
                "-9223372036854775809",
            ),
            (
                "-9223372036854775809",
                "nonPositiveInteger",
                "-9223372036854775809",
            ),
            (huge_pos.as_str(), "integer", huge_pos.as_str()),
            (huge_pos.as_str(), "nonNegativeInteger", huge_pos.as_str()),
            (huge_pos.as_str(), "positiveInteger", huge_pos.as_str()),
            (huge_neg.as_str(), "integer", huge_neg.as_str()),
            (huge_neg.as_str(), "nonPositiveInteger", huge_neg.as_str()),
            (huge_neg.as_str(), "negativeInteger", huge_neg.as_str()),
        ] {
            let term = typed(lexical, datatype);
            match Value::of(&term) {
                Value::BigInteger(b) => {
                    assert_eq!(b.to_string(), expected, "{lexical}^^xsd:{datatype}")
                }
                other => panic!(
                    "expected Value::BigInteger for {lexical}^^xsd:{datatype}, got {other:?}"
                ),
            }
            assert_eq!(
                canonical(term),
                typed(expected, "integer"),
                "canonical({lexical}^^xsd:{datatype})"
            );
        }
        // Out-of-range bounded subtypes and malformed big integer forms stay Value::Other.
        for (lexical, datatype) in [
            ("9223372036854775808", "long"),
            ("-9223372036854775809", "long"),
            ("18446744073709551616", "unsignedLong"),
            ("-9223372036854775809", "unsignedLong"),
            (huge_pos.as_str(), "unsignedLong"),
            (huge_neg.as_str(), "unsignedLong"),
            (huge_neg.as_str(), "nonNegativeInteger"),
            (huge_neg.as_str(), "positiveInteger"),
            (huge_pos.as_str(), "nonPositiveInteger"),
            (huge_pos.as_str(), "negativeInteger"),
            ("9223372036854775808a", "integer"),
            (" 9223372036854775808", "integer"),
            ("9223372036854775808.0", "integer"),
            ("1e30", "integer"),
            ("", "integer"),
            ("+", "integer"),
            ("-", "integer"),
        ] {
            assert!(
                matches!(Value::of(&typed(lexical, datatype)), Value::Other(_)),
                "expected Value::Other for {lexical}^^xsd:{datatype}"
            );
        }
    }

    /// Literals whose values `<` orders only partly: numbers of every type (NaN, -0, an
    /// integer and a float of nearly the same value), strings, language strings, dates
    /// with and without timezones close to each other, durations of months and of days,
    /// unknown datatypes.
    fn pool() -> Vec<Term> {
        let mut terms = vec![
            typed("2", "integer"),
            typed("02", "integer"),
            typed("+2", "integer"),
            typed("10", "integer"),
            typed("02", "int"),
            typed("1", "unsignedByte"),
            typed("1.0", "decimal"),
            typed("0.1", "decimal"),
            typed("0.10000000149011612", "decimal"),
            typed("0.1", "float"),
            typed("0.1", "double"),
            typed("NaN", "double"),
            typed("-0", "double"),
            typed("0", "integer"),
            typed("INF", "float"),
            typed("1e300", "double"),
            // Integers of one double value.
            typed("9007199254740993", "integer"),
            typed("9007199254740992", "integer"),
            typed("-9007199254740993", "integer"),
            typed("-9007199254740992", "integer"),
            typed("9007199254740992.5", "decimal"),
            typed("9007199254740992", "double"),
            typed("9223372036854775806", "integer"),
            typed("9223372036854775807", "integer"),
            typed("9223372036854775808", "integer"),
            typed("9223372036854775808", "unsignedLong"),
            typed("+09223372036854775808", "nonNegativeInteger"),
            typed("18446744073709551615", "unsignedLong"),
            typed("18446744073709551616", "unsignedLong"),
            typed("18446744073709551616", "double"),
            typed("100000000000000000000", "integer"),
            typed("100000000000000000000.0", "decimal"),
            typed("100000000000000000002", "positiveInteger"),
            typed("170141183460469231731", "integer"),
            typed("170141183460469231731.687303715884105727", "decimal"),
            typed("170141183460469231732", "integer"),
            typed("-170141183460469231731", "integer"),
            typed("-170141183460469231731.687303715884105728", "decimal"),
            typed("-170141183460469231732", "integer"),
            typed("3.4028235E38", "float"),
            typed("-3.4028235E38", "float"),
            typed("340282356779733661637539395458142568447", "integer"),
            typed("340282356779733661637539395458142568448", "integer"),
            typed("-340282356779733661637539395458142568448", "integer"),
            typed("-9223372036854775807", "integer"),
            typed("-9223372036854775808", "integer"),
            typed("-9223372036854775809", "integer"),
            typed("-9223372036854775809", "negativeInteger"),
            typed("-1e300", "double"),
            typed("-INF", "double"),
            typed("-INF", "float"),
            typed("INF", "double"),
            typed(&format!("1{}", "0".repeat(40)), "integer"),
            typed(&format!("-1{}", "0".repeat(40)), "integer"),
            typed(&format!("1{}", "0".repeat(400)), "integer"),
            typed(&format!("1{}", "0".repeat(401)), "integer"),
            typed(&format!("-1{}", "0".repeat(400)), "integer"),
            typed(&format!("-1{}", "0".repeat(401)), "integer"),
            typed("true", "boolean"),
            typed("2000-01-01T00:00:00", "dateTime"),
            typed("2000-01-01T10:00:00Z", "dateTime"),
            typed("2000-01-01T20:00:00", "dateTime"),
            typed("2000-01-02T00:00:00+14:00", "dateTime"),
            typed("2000-01-01", "date"),
            typed("2000-01-01Z", "date"),
            typed("2000-01-01+01:00", "date"),
            typed("1999-12-31", "date"),
            typed("2000-13-01", "date"),
            typed("2000-01-01T11:00:00+01:00", "dateTime"),
            typed("2000-01-01T10:00:00", "dateTime"),
            typed("2000-01-01T10:00:00.0Z", "dateTime"),
            typed("10:00:00", "time"),
            typed("10:00:00Z", "time"),
            typed("11:00:00+01:00", "time"),
            typed("24:00:00", "time"),
            typed("09:59:59.5", "time"),
            typed("ten", "time"),
            typed("2000", "gYear"),
            typed("2000Z", "gYear"),
            typed("1999-14:00", "gYear"),
            typed("-0044", "gYear"),
            typed("12000", "gYear"),
            typed("2000-02", "gYearMonth"),
            typed("2000-02Z", "gYearMonth"),
            typed("1999-12", "gYearMonth"),
            typed("--02", "gMonth"),
            typed("--02Z", "gMonth"),
            typed("--11", "gMonth"),
            typed("--02-28", "gMonthDay"),
            typed("--02-28+14:00", "gMonthDay"),
            typed("--02-27", "gMonthDay"),
            typed("---02", "gDay"),
            typed("---02Z", "gDay"),
            typed("---11", "gDay"),
            typed("P1M", "duration"),
            typed("P30D", "duration"),
            typed("P31D", "dayTimeDuration"),
            typed("-P1M", "duration"),
            typed("-P30D", "duration"),
            typed("P1MT0.1S", "duration"),
            typed("P0M", "yearMonthDuration"),
            typed("PT0S", "dayTimeDuration"),
            typed("-PT0S", "dayTimeDuration"),
            typed("P1Y", "yearMonthDuration"),
            typed("abc", "unknownType"),
            // Doubles, then decimals: equal values written differently, neighbours, no numbers.
            typed("1.0", "double"),
            typed("1.00", "double"),
            typed("1e0", "double"),
            typed("1.0000000000000002", "double"),
            typed("0", "double"),
            typed("-1", "double"),
            typed("5e-324", "double"),
            typed("abc", "double"),
            typed("1.0", "decimal"),
            typed("1.00", "decimal"),
            typed("-0.0", "decimal"),
            typed("-1", "decimal"),
            // One double: two values 18 digits tell apart, and two that differ past them, read as one.
            typed("1.000000000000000001", "decimal"),
            typed("1.00000000000000000001", "decimal"),
            typed("0.100000000000000001", "decimal"),
            typed("9007199254740992.6", "decimal"),
            typed("1e0", "decimal"),
            typed(&format!("1{}", "0".repeat(40)), "decimal"),
            typed(&format!("2{}", "0".repeat(40)), "decimal"),
            Literal::new_simple_literal("15").into(),
            Literal::new_simple_literal("2").into(),
            Literal::new_simple_literal("10").into(),
            Literal::new_language_tagged_literal_unchecked("b", "en").into(),
            Literal::new_language_tagged_literal_unchecked("a", "de").into(),
            Literal::new_language_tagged_literal_unchecked("c", "de").into(),
            Literal::new_language_tagged_literal_unchecked("15", "en").into(),
        ];
        terms.push(NamedNode::new_unchecked("http://example.com/x").into());
        terms
    }

    #[test]
    fn the_order_by_order_is_total_and_agrees_with_less_than() {
        let terms = pool();
        let all: Vec<Option<&Term>> = terms.iter().map(Some).chain([None]).collect();
        let sortable: Vec<Sortable> = all.iter().map(|t| Sortable::new(t.cloned())).collect();
        for (i, &a) in all.iter().enumerate() {
            for (j, &b) in all.iter().enumerate() {
                let ab = order(a, b);
                assert_eq!(ab, order(b, a).reverse(), "antisymmetric: {a:?} {b:?}");
                // Total over distinct terms: only a term ties with itself, so a `LIMIT`
                // cutting through equal values takes the same one everywhere.
                assert_eq!(ab.is_eq(), a == b, "total: {a:?} {b:?}");
                assert_eq!(ab, sortable[i].order(&sortable[j]), "cached: {a:?} {b:?}");
                // Where `<` orders two literals, `ORDER BY` agrees.
                if let (Some(Term::Literal(x)), Some(Term::Literal(y))) = (a, b)
                    && let Some(less) = compare(&Value::of_literal(x), &Value::of_literal(y))
                    && less.is_ne()
                {
                    assert_eq!(ab, less, "agrees with <: {x} {y}");
                }
                for &c in &all {
                    let (bc, ac) = (order(b, c), order(a, c));
                    if ab.is_le() && bc.is_le() {
                        assert!(ac.is_le(), "transitive: {a:?} <= {b:?} <= {c:?}");
                    }
                }
            }
        }
        // And sorting gives one order, whatever the input order.
        let mut ordered = all.clone();
        ordered.sort_by(|a, b| order(*a, *b));
        let mut shuffled = all.clone();
        for round in 0..50 {
            shuffled.rotate_left(round % 7 + 1);
            let n = shuffled.len();
            shuffled.swap(round % n, (round * 13) % n);
            let mut sorted = shuffled.clone();
            sorted.sort_by(|a, b| order(*a, *b));
            assert_eq!(sorted, ordered, "round {round}");
        }
    }

    /// Integers past every double stand between the infinities, by their values, and one a double still
    /// reaches among the doubles; NaN comes before all numbers ([`within_kind`]).
    #[test]
    fn integers_past_the_doubles_stand_between_the_infinities() {
        let power = |sign: &str, zeros: usize| format!("{sign}1{}", "0".repeat(zeros));
        let ordered = [
            typed("NaN", "double"),
            typed("-INF", "double"),
            typed(&power("-", 401), "integer"),
            typed(&power("-", 400), "integer"),
            typed("-1e300", "double"),
            typed("-0.5", "decimal"),
            typed("0.499999999999999999", "decimal"),
            typed("0.5", "decimal"),
            typed("1e300", "double"),
            typed(&power("", 308), "integer"),
            typed("1.5e308", "double"),
            typed(&power("", 400), "integer"),
            typed(&power("", 401), "integer"),
            typed("INF", "double"),
        ];
        for (i, a) in ordered.iter().enumerate() {
            for (j, b) in ordered.iter().enumerate() {
                assert_eq!(order(Some(a), Some(b)), i.cmp(&j), "{a} and {b}");
            }
        }
    }

    /// Two exact numbers are compared without their doubles, any other two by their keys: that is one order
    /// only if both ways agree wherever both can be asked. Numbers of every type, neighbours that share a
    /// double among them.
    #[test]
    fn seeded_exact_numbers_stand_as_their_keys_do() {
        let mut x = nrese_seed::varied(1 << 40);
        let mut digits = |from: usize, most: usize| -> String {
            let mut next = || {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                (x >> 33) as usize
            };
            let many = from + next() % (most + 1 - from);
            (0..many)
                .map(|_| char::from(b'0' + (next() % 10) as u8))
                .collect()
        };
        let mut terms = pool();
        for i in 0..40 {
            let sign = if i % 2 == 0 { "" } else { "-" };
            let (whole, fraction) = (format!("{sign}{}", digits(1, 20)), digits(17, 17));
            terms.extend([
                typed(&whole, "integer"),
                typed(&format!("{whole}{}", digits(1, 40)), "integer"),
                typed(&format!("{whole}.{fraction}1"), "decimal"),
                typed(&format!("{whole}.{fraction}2"), "decimal"),
                typed(&format!("{whole}.{fraction}"), "double"),
                typed(&format!("{whole}.{fraction}"), "float"),
            ]);
        }
        let numbers: Vec<Value> = terms
            .iter()
            .map(Value::of)
            .filter(Value::is_numeric)
            .collect();
        let keys: Vec<_> = numbers.iter().map(numeric_key).collect();
        for (a, a_key) in numbers.iter().zip(&keys) {
            for (b, b_key) in numbers.iter().zip(&keys) {
                assert_eq!(within_kind(a, b), a_key.cmp(b_key), "{a:?} and {b:?}");
            }
        }
    }

    /// Durations by their average length, a month as 30.436875 days, whichever of the three types they
    /// have; two that differ only past what a double holds by their seconds ([`within_kind`]).
    #[test]
    fn durations_are_ordered_by_their_average_length() {
        let ordered = [
            typed("-P1Y", "yearMonthDuration"),
            typed("-P31D", "dayTimeDuration"),
            typed("-P1MT0.1S", "duration"),
            typed("-P1M", "duration"),
            typed("-P30D", "duration"),
            typed("-PT0.2S", "dayTimeDuration"),
            typed("-PT0.1S", "duration"),
            typed("PT0S", "duration"),
            typed("PT0.000000000000000001S", "dayTimeDuration"),
            typed("PT0.1S", "dayTimeDuration"),
            typed("P30D", "duration"),
            typed("P30DT10H29M5.9S", "dayTimeDuration"),
            typed("P1M", "yearMonthDuration"),
            typed("P30DT10H29M6.1S", "dayTimeDuration"),
            typed("P1MT0.2S", "duration"),
            typed("P31D", "dayTimeDuration"),
            typed("P1Y", "duration"),
            typed("PT9007199254740992.1S", "dayTimeDuration"),
            typed("PT9007199254740992.2S", "duration"),
        ];
        for (i, a) in ordered.iter().enumerate() {
            for (j, b) in ordered.iter().enumerate() {
                assert_eq!(order(Some(a), Some(b)), i.cmp(&j), "{a} and {b}");
            }
        }
    }

    /// Two durations of the same months are compared without their lengths, any other two by their
    /// keys: that is one order only if both ways agree wherever both can be asked. Durations of the
    /// three types, neighbours whose lengths share a double among them, and zero in every spelling.
    #[test]
    fn seeded_durations_stand_as_their_keys_do() {
        let mut x = nrese_seed::varied(1 << 41);
        let mut below = |n: u64| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (x >> 33) % n
        };
        let mut terms = vec![
            typed("P0M", "yearMonthDuration"),
            typed("P0M", "duration"),
            typed("PT0S", "dayTimeDuration"),
            typed("-PT0S", "dayTimeDuration"),
            typed("-PT0S", "duration"),
        ];
        for i in 0..60 {
            let sign = if i % 2 == 0 { "" } else { "-" };
            // Few different months, so that many pairs share them; seconds of up to 19 digits.
            let months = [0, 1, 12, 1_200_000_000][below(4) as usize];
            let whole = (0..=below(19)).fold(0, |n, _| n * 10 + below(10));
            let fraction = format!("{:08}{:09}", below(100_000_000), below(1_000_000_000));
            for last in 1..=2 {
                let seconds = format!("T{whole}.{fraction}{last}S");
                terms.push(typed(&format!("{sign}P{seconds}"), "dayTimeDuration"));
                terms.push(typed(&format!("{sign}P{months}M{seconds}"), "duration"));
            }
            terms.push(typed(&format!("{sign}P{months}M"), "yearMonthDuration"));
        }
        let durations: Vec<Duration> = terms
            .iter()
            .map(|term| Value::of(term).duration().expect("a duration"))
            .collect();
        for (a, x) in terms.iter().zip(&durations) {
            for (b, y) in terms.iter().zip(&durations) {
                let keys = duration_key(*x).cmp(&duration_key(*y));
                assert_eq!(
                    within_kind(&Value::of(a), &Value::of(b)),
                    keys,
                    "{a} and {b}"
                );
            }
        }
    }

    /// The order has a term equal to itself, and to no other; `=` compares values (SPARQL 1.1 §17.3,
    /// XPath's op:numeric-equal and op:dateTime-equal). So NaN is itself in the order and not by `=`,
    /// a text that is no date is itself by both, and one moment written in two ways is equal by `=`
    /// alone.
    #[test]
    fn a_term_is_itself_in_the_order_whatever_its_value_equals() {
        let (nan, one, same) = (
            typed("NaN", "double"),
            typed("2000-01-01T10:00:00Z", "dateTime"),
            typed("2000-01-01T11:00:00+01:00", "dateTime"),
        );
        let no_date = typed("2000-13-01", "date");
        for (a, b, ordering, equal) in [
            (&nan, &nan, Ordering::Equal, Some(false)),
            (&no_date, &no_date, Ordering::Equal, Some(true)),
            (&one, &one, Ordering::Equal, Some(true)),
            (&one, &same, Ordering::Less, Some(true)),
        ] {
            assert_eq!(order(Some(a), Some(b)), ordering, "in order: {a} and {b}");
            assert_eq!(equals(&Value::of(a), &Value::of(b)), equal, "{a} = {b}");
        }
    }

    /// Dates before date-times, each by its moment, one without a timezone as in UTC ([`order`]);
    /// two of one moment by their canonical forms, then as they are written. What is no date comes
    /// after them. Written down by hand from XSD 1.1 (a timezone is taken off, 24:00:00 is the next
    /// day's start, a year may be negative or have more than four digits), so also the first and the
    /// last of a column (MIN, MAX), in whatever order its rows stand.
    #[test]
    fn dates_and_date_times_are_ordered_by_their_moments() {
        let dates = [
            "-0044-03-15",
            "1999-12-31",
            "2000-01-01+14:00", // 1999-12-31T10:00:00Z
            "2000-01-01+01:00", // 1999-12-31T23:00:00Z
            "2000-01-01",
            "2000-01-01Z",
            "2000-01-01-14:00", // 2000-01-01T14:00:00Z
            "2000-01-02",
            "12000-01-01",
        ];
        let date_times = [
            "-0044-03-15T00:00:00Z",
            "2000-01-01T12:00:00+14:00", // 1999-12-31T22:00:00Z
            "1999-12-31T24:00:00",       // 2000-01-01T00:00:00
            "2000-01-01T00:00:00",
            "2000-01-01T00:00:00Z",
            "2000-01-01T10:00:00Z",
            "2000-01-01T11:00:00+01:00", // 2000-01-01T10:00:00Z
            "2000-01-01T10:00:00.25Z",
            "2000-01-01T10:00:00.5",
            "2000-01-01T12:00:00-14:00", // 2000-01-02T02:00:00Z
            "12000-01-01T00:00:00Z",
        ];
        let dates = dates.map(|text| typed(text, "date"));
        let date_times = date_times.map(|text| typed(text, "dateTime"));
        // A type of another namespace is no date, whatever its name ends with: ordered as texts, so
        // the year 12000 comes first.
        let other = |text: &str| -> Term {
            let iri = NamedNode::new_unchecked("http://example.org/other#date");
            Literal::new_typed_literal(text, nrese_rdf::Datatype::new(iri).unwrap()).into()
        };
        let others = ["12000-01-01", "1999-12-31", "2000-01-01"].map(other);
        let ill_typed = [typed("2000-13-01", "date"), typed("abc", "dateTime")];
        let none = [&others[..], &ill_typed[..]].concat();
        let ordered: Vec<&Term> = dates.iter().chain(&date_times).chain(&none).collect();
        for (i, a) in ordered.iter().enumerate() {
            for (j, b) in ordered.iter().enumerate() {
                assert_eq!(order(Some(a), Some(b)), i.cmp(&j), "{a} and {b}");
            }
        }
        let snapshot = nrese_engine::Engine::new(nrese_engine::EngineConfig::default())
            .unwrap()
            .snapshot();
        let both = [&dates[..], &date_times[..]].concat();
        let all = [&both[..], &none[..]].concat();
        for column in [
            &dates[..],
            &date_times[..],
            &both[..],
            &others[..],
            &all[..],
        ] {
            // Every other one from the front, then the rest from the back.
            let (even, odd): (Vec<_>, Vec<_>) = (0..column.len()).partition(|i| i % 2 == 0);
            let mixed = even.into_iter().chain(odd.into_iter().rev());
            let rows: String = mixed.map(|i| format!("{} ", column[i])).collect();
            let answer = |text: &str| -> Vec<Term> {
                let query = format!("SELECT {text} {{ VALUES ?d {{ {rows} }} }}");
                let (query, order) = match text {
                    "?d" => (
                        format!("{query} ORDER BY (IF(BOUND(?d), ?d, 0))"),
                        "ORDER BY",
                    ),
                    _ => (query, "MIN, MAX"),
                };
                let query = nrese_sparql_syntax::SparqlParser::new().parse_query(&query);
                let query = query.unwrap_or_else(|e| panic!("{order}: {e}"));
                let options = crate::QueryOptions::default();
                match crate::evaluate_query(&snapshot, &query, &options).unwrap() {
                    crate::QueryResults::Solutions(found) => found
                        .flat_map(|row| {
                            let row = row.unwrap();
                            row.iter().map(|(_, term)| term.clone()).collect::<Vec<_>>()
                        })
                        .collect(),
                    _ => panic!("a SELECT"),
                }
            };
            assert_eq!(answer("?d"), column, "ORDER BY");
            let ends = [column[0].clone(), column[column.len() - 1].clone()];
            assert_eq!(answer("(MIN(?d) AS ?a) (MAX(?d) AS ?b)"), ends);
        }
    }

    /// What [`inline_integer_datatypes`] tells of a column doesn't depend on where in it one
    /// other id stands: whether it holds several datatypes, one that no datatype has, or an id
    /// that is no inline integer. An unbound value is none of these.
    #[test]
    fn a_column_tells_its_datatypes_wherever_one_stands() {
        use nrese_engine::{Engine, EngineConfig};
        let snapshot = Engine::new(EngineConfig::default()).unwrap().snapshot();
        let id = |lexical: &str, datatype: &str| {
            let term = typed(lexical, datatype);
            snapshot.lookup(term.as_ref()).unwrap().raw()
        };
        let (integer, byte) = (id("5", "integer"), id("5", "byte"));
        let reserved = (byte & !15) | 12;
        for (filled, other, expected) in [
            (integer, integer, Some((false, false))),
            (integer, UNDEF, Some((false, false))),
            (integer, byte, Some((true, false))),
            (integer, id("5", "unsignedShort"), Some((true, false))),
            (integer, reserved, Some((true, true))),
            (integer, id("true", "boolean"), None),
            (byte, byte, Some((false, false))),
            (byte, UNDEF, Some((false, false))),
            (byte, integer, Some((true, false))),
            (byte, id("5", "unsignedShort"), Some((true, false))),
            (UNDEF, integer, Some((false, false))),
            (UNDEF, byte, Some((false, false))),
            (reserved, reserved, Some((false, true))),
        ] {
            for place in [0, 1, 63, 64, 65, 128, 129] {
                let mut ids = [filled; 130];
                ids[place] = other;
                let told = inline_integer_datatypes(&ids);
                assert_eq!(told, expected, "{filled:x} with {other:x} at {place}");
            }
        }
        // Two others, the second far behind the first.
        for (last, expected) in [
            (id("true", "boolean"), None),
            (reserved, Some((true, true))),
            (integer, Some((true, false))),
        ] {
            let mut ids = [integer; 200];
            (ids[1], ids[129]) = (byte, last);
            assert_eq!(inline_integer_datatypes(&ids), expected, "{last:x} at 129");
        }
        for none in [&[][..], &[UNDEF; 130]] {
            assert_eq!(inline_integer_datatypes(none), Some((false, false)));
        }
        // Two codes that no datatype has are one datatype.
        let two = [reserved, reserved + 1];
        assert_eq!(inline_integer_datatypes(&two), Some((false, true)));
    }

    /// [`order_key`] on canonical inline integers: each of the 13 datatypes at the bounds of
    /// its value space and of the inline ranges, and at small values all of them share. Each
    /// key holds the term's value plus 2^59 above its datatype's position among the 13 sorted
    /// IRIs, gives the term's id back, and compares with every other key as [`order`] compares
    /// the two terms. That comparison is exhaustive over these terms only; values between them
    /// are covered by the key's form, the same affine map (value + 2^59) for every value of
    /// one datatype, which keeps order and is undone exactly. Each id comes from the engine's
    /// own encoder (a typed literal's lookup), so the key's reading of the layout is checked
    /// against what the engine writes.
    #[test]
    fn order_key_is_term_order_on_inline_integers() {
        use nrese_engine::{Engine, EngineConfig};
        const BY_IRI: [&str; 13] = [
            "byte",
            "int",
            "integer",
            "long",
            "negativeInteger",
            "nonNegativeInteger",
            "nonPositiveInteger",
            "positiveInteger",
            "short",
            "unsignedByte",
            "unsignedInt",
            "unsignedLong",
            "unsignedShort",
        ];
        assert!(BY_IRI.is_sorted());
        let (plain, derived) = (1i128 << 59, 1i128 << 55);
        let types: [(&str, i128, i128); 13] = [
            ("integer", i128::MIN, i128::MAX),
            ("nonPositiveInteger", i128::MIN, 0),
            ("negativeInteger", i128::MIN, -1),
            ("long", i64::MIN.into(), i64::MAX.into()),
            ("int", i32::MIN.into(), i32::MAX.into()),
            ("short", i16::MIN.into(), i16::MAX.into()),
            ("byte", i8::MIN.into(), i8::MAX.into()),
            ("nonNegativeInteger", 0, i128::MAX),
            ("unsignedLong", 0, u64::MAX.into()),
            ("unsignedInt", 0, u32::MAX.into()),
            ("unsignedShort", 0, u16::MAX.into()),
            ("unsignedByte", 0, u8::MAX.into()),
            ("positiveInteger", 1, i128::MAX),
        ];
        let mut values: Vec<i128> = (-4..=4).collect();
        for bound in [
            plain,
            derived,
            1 << 31,
            1 << 32,
            1 << 15,
            1 << 16,
            1 << 7,
            1 << 8,
        ] {
            values.extend([-bound - 1, -bound, -bound + 1, bound - 2, bound - 1, bound]);
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let snapshot = engine.snapshot();
        let mut terms = Vec::new();
        for (datatype, low, high) in types {
            let inline = if datatype == "integer" {
                plain
            } else {
                derived
            };
            for &value in values.iter().filter(|v| (low..=high).contains(*v)) {
                let term = typed(&value.to_string(), datatype);
                let id = snapshot
                    .lookup(term.as_ref())
                    .filter(|id| matches!(id.kind(), TermKind::Integer | TermKind::DerivedInteger));
                assert_eq!(
                    id.is_some(),
                    (-inline..inline).contains(&value),
                    "inline {term}"
                );
                terms.extend(id.map(|id| (term, id, value, datatype)));
            }
        }
        assert!(terms.len() > 150, "{} terms", terms.len());
        for (term, id, value, datatype) in &terms {
            let key = order_key(*id).unwrap();
            let rank = BY_IRI.iter().position(|d| d == datatype).unwrap();
            assert_eq!(key & 15, rank as u64, "rank of {term}");
            assert_eq!(i128::from(key >> 4), value + plain, "offset of {term}");
            assert!(key != 0 && key != u64::MAX, "{term}");
            assert_eq!(order_key_id(key), *id, "round trip of {term}");
            for (other, other_id, ..) in &terms {
                let ours = key.cmp(&order_key(*other_id).unwrap());
                assert_eq!(
                    ours,
                    order(Some(term), Some(other)),
                    "{term} against {other}"
                );
            }
        }
    }
}
