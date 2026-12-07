//! OWL 2 RL's datatype consistency rules (table 8), completion plan 1.6.
//!
//! The rules derive facts about literals that RDF can't store (a literal subject); the
//! reasoner computes them, and the store drops them after checking two rules on them:
//!
//! - **dt-not-type:** `lt rdf:type dt` where the data value of `lt` isn't in the value
//!   space of the datatype `dt`: a string where a property's range is `xsd:integer`, a
//!   decimal where it is `xsd:double` (their value spaces are disjoint in OWL 2), 300
//!   where it is `xsd:byte`.
//! - **dt-diff** (with eq-diff1): `lt1 owl:sameAs lt2` for literals with different data
//!   values: a functional data property with two values.
//! - **prp-pdw and prp-adp by value** (`prp-pdw-value`, `prp-adp-value`): two disjoint data
//!   properties giving one subject one data value under two lexical forms, which the rules'
//!   join on the stored term doesn't see ([`disjoint_values_within`]).
//!
//! Values, value spaces and their identity are the owner's, `nrese_xsd::owl` (OWL 2's
//! datatype map, as the DL route reads it): `+0.0` and `-0.0` are two values, NaN is one,
//! one instant at two offsets is two. An ill-typed literal (a datatype of the map, a lexical
//! form outside it) has no value, so it is in no value space: under a range it breaks
//! dt-not-type (RDF 1.2 Concepts §3.4: "a semantic inconsistency").
//!
//! Not done: dt-type1/2 and dt-eq (typing and equating literals by value), which would
//! fold lexical forms into each other. Not judged: a datatype outside the map, and a value
//! beyond what the owner represents (`LiteralError::Unsupported`).

use crate::eval::{Poller, Stopped};
use crate::ir::{Rule, Triple, Violations};
use crate::representatives::EqualityClasses;
use nrese_engine::TermId;
use nrese_exec::Budget;
use nrese_rdf::{Literal, Term};
use nrese_xsd::owl::{Datatype, LiteralError, Value, ValueSet};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// What a literal is under OWL 2's datatype map.
#[derive(Debug, PartialEq)]
enum Judged {
    Value(Value),
    /// A datatype of the map, a lexical form outside it: no value.
    IllTyped,
    /// A datatype outside the map, or a value the owner doesn't represent.
    Unjudged,
}

fn judge(literal: &Literal) -> Judged {
    let Some(datatype) = Datatype::from_iri(literal.datatype().as_str()) else {
        return Judged::Unjudged;
    };
    match Value::parse(literal.value(), datatype, literal.language()) {
        Ok(value) => Judged::Value(value),
        Err(LiteralError::IllTyped(_)) => Judged::IllTyped,
        Err(LiteralError::Unsupported(_)) => Judged::Unjudged,
    }
}

/// Whether `literal` is in the value space of the datatype `datatype`; `None` where it isn't
/// judged: `datatype` outside the map (a class, say) is asked first, so such a literal isn't
/// read at all.
fn in_value_space(
    literal: &Literal,
    datatype: &str,
    lexically_invalid_is_clash: bool,
) -> Option<bool> {
    let datatype = Datatype::from_iri(datatype)?;
    match judge(literal) {
        Judged::Value(value) => Some(ValueSet::of(datatype).contains(&value)),
        Judged::IllTyped => lexically_invalid_is_clash.then_some(false),
        Judged::Unjudged => None,
    }
}

/// The datatype violations among `facts` (derived facts, generalised ones included),
/// finished, charged to `memory` as [`Violations`] are: a budget without room ends the
/// list there, still inconsistent.
///
/// `classes`: the `owl:sameAs` classes of a closure that keeps them by representatives
/// (`reasoner.equality = "compact"`). Its facts are then its representatives' only, and its
/// literal equalities only `member owl:sameAs representative`: both checks read each class's
/// literals through `classes`. `None` where every identity's facts are listed.
pub(crate) fn violations(
    facts: &[Triple],
    rdf_type: u64,
    same_as: Option<u64>,
    classes: Option<&EqualityClasses>,
    decode: &dyn Fn(u64) -> Option<Term>,
    memory: &Arc<Budget>,
    lexically_invalid_is_clash: bool,
) -> Violations {
    let literal = |id: u64| match decode(id) {
        Some(Term::Literal(l)) => Some(l),
        _ => None,
    };
    let is_literal = |id: &&u64| TermId::from_raw(**id).kind().is_literal();
    let mut out = Violations::new(Arc::clone(memory));
    let (mut not_type, mut diff) = (None, None);
    for &[s, p, o] in facts {
        if !out.complete() {
            break;
        }
        if p == rdf_type {
            // A type of a class's representative is every member's.
            let one = [s];
            let class = classes.and_then(|c| c.class_of(s)).unwrap_or(&one);
            let mut members = class.iter().filter(is_literal).peekable();
            // The datatype only where a literal needs it: most type rows have none.
            let Some(_) = members.peek() else { continue };
            let Some(Term::NamedNode(dt)) = decode(o) else {
                continue;
            };
            for &m in members {
                if let Some(lt) = literal(m)
                    && in_value_space(&lt, dt.as_str(), lexically_invalid_is_clash) == Some(false)
                    && let Some(group) =
                        *not_type.get_or_insert_with(|| out.group("dt-not-type", 2))
                {
                    out.record(group, [m, o]);
                }
            }
        } else if Some(p) == same_as && is_literal(&&s) && is_literal(&&o) && s != o {
            // Either direction; the pair is recorded smaller id first, and the list drops
            // it where the other direction is listed too.
            let (Some(a), Some(b)) = (literal(s), literal(o)) else {
                continue;
            };
            if let (Judged::Value(x), Judged::Value(y)) = (judge(&a), judge(&b))
                && x != y
                && let Some(group) = *diff.get_or_insert_with(|| out.group("dt-diff", 2))
            {
                out.record(group, [s.min(o), s.max(o)]);
            }
        }
    }
    // dt-diff over kept classes: the representative may hold no value (an IRI, a blank
    // node, an ill-typed or unrepresented literal), so the class's judged literals are
    // compared among themselves. Value equality is transitive: if two of them differ, one
    // differs from the first. The pair is recorded smaller id first.
    for (_, class) in classes.into_iter().flat_map(|c| c.classes()) {
        let mut values = class.iter().filter(is_literal).filter_map(|&m| {
            let Judged::Value(v) = judge(&literal(m)?) else {
                return None;
            };
            Some((m, v))
        });
        if let Some((f, x)) = values.next()
            && let Some((m, _)) = values.find(|(_, v)| *v != x)
            && let Some(group) = *diff.get_or_insert_with(|| out.group("dt-diff", 2))
        {
            out.record(group, [m.min(f), m.max(f)]);
        }
    }
    out.finish();
    out
}

/// Whether the built-in term denial prp-pdw (`denial`, as the run binds it) skips a property
/// (its annotation guard: `owl2-ql`'s rules read no annotation property's facts), so the
/// value check stands beside it on the same properties.
pub(crate) fn skipped_by_denial(denial: Option<&Rule>) -> impl Fn(u64) -> bool + '_ {
    let guards = denial.into_iter().flat_map(|rule| &rule.guards);
    let sets: Vec<_> = guards
        .filter_map(|guard| match guard {
            crate::ir::Guard::NotAnnotation(_, set) => Some(set),
            _ => None,
        })
        .collect();
    move |p| sets.iter().any(|set| set.contains(p))
}

/// The properties declared disjoint, as prp-pdw and prp-adp read them: `p
/// owl:propertyDisjointWith q`, and the member lists of `owl:AllDisjointProperties` axioms
/// as the list machinery reads them, one list per axiom.
#[derive(Default)]
pub(crate) struct DisjointProperties {
    /// Each property's `owl:propertyDisjointWith` partners, either direction.
    pairs: HashMap<u64, Vec<u64>>,
    /// The member lists.
    lists: Vec<Vec<u64>>,
    /// Each property's places in `lists`: the list and its position there.
    places: HashMap<u64, Vec<(usize, usize)>>,
}

impl DisjointProperties {
    /// As [`Self::new`], without a property the term denial skips (`skipped`).
    pub(crate) fn guarded(
        pairs: impl IntoIterator<Item = (u64, u64)>,
        lists: Vec<Vec<u64>>,
        skipped: &dyn Fn(u64) -> bool,
    ) -> Self {
        let pairs = (pairs.into_iter()).filter(|&(p, q)| !skipped(p) && !skipped(q));
        let lists = (lists.into_iter())
            .map(|list| list.into_iter().filter(|&p| !skipped(p)).collect())
            .collect();
        Self::new(pairs, lists)
    }

    pub(crate) fn new(pairs: impl IntoIterator<Item = (u64, u64)>, lists: Vec<Vec<u64>>) -> Self {
        let mut out = Self::default();
        for (p, q) in pairs {
            out.pairs.entry(p).or_default().push(q);
            out.pairs.entry(q).or_default().push(p);
        }
        for (list, members) in lists.iter().enumerate() {
            for (position, &member) in members.iter().enumerate() {
                out.places.entry(member).or_default().push((list, position));
            }
        }
        out.lists = lists;
        out
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pairs.is_empty() && self.places.is_empty()
    }

    /// The properties disjoint with some property.
    pub(crate) fn properties(&self) -> BTreeSet<u64> {
        self.pairs
            .keys()
            .chain(self.places.keys())
            .copied()
            .collect()
    }

    /// Whether `p` is disjoint with some property.
    pub(crate) fn has(&self, p: u64) -> bool {
        self.pairs.contains_key(&p) || self.places.contains_key(&p)
    }

    /// The properties `p` is disjoint with (a property more than once where two axioms say
    /// so).
    pub(crate) fn partners(&self, p: u64) -> impl Iterator<Item = u64> + '_ {
        let pairs = self.pairs.get(&p).into_iter().flatten().copied();
        let lists = (self.places.get(&p).into_iter().flatten()).flat_map(move |&(list, at)| {
            (self.lists[list].iter().enumerate())
                .filter(move |&(position, _)| position != at)
                .map(|(_, &member)| member)
        });
        pairs.chain(lists)
    }

    /// The constraint two facts of `p` and `q` about one subject break where they give it one
    /// data value: `prp-pdw-value` for a disjoint pair, `prp-adp-value` for two places of one
    /// member list; `None` where `p` and `q` aren't declared disjoint.
    pub(crate) fn clash(&self, p: u64, q: u64) -> Option<&'static str> {
        if self
            .pairs
            .get(&p)
            .is_some_and(|partners| partners.contains(&q))
        {
            return Some("prp-pdw-value");
        }
        let (of_p, of_q) = (self.places.get(&p)?, self.places.get(&q)?);
        of_p.iter()
            .any(|&(list, at)| {
                of_q.iter()
                    .any(|&(other, there)| other == list && there != at)
            })
            .then_some("prp-adp-value")
    }
}

/// The facts of one subject and data value: each property's literal terms, each with whether
/// the change being judged added it (a full closure counts every fact as added).
type ByProperty = BTreeMap<u64, BTreeMap<u64, bool>>;

/// [`disjoint_values_within`], never stopped.
#[cfg(test)]
pub(crate) fn disjoint_values(
    facts: impl IntoIterator<Item = (Triple, bool)>,
    disjoint: &DisjointProperties,
    declared: &dyn Fn(u64, u64) -> bool,
    subject: &dyn Fn(u64) -> u64,
    decode: &dyn Fn(u64) -> Option<Term>,
    memory: &Arc<Budget>,
) -> Violations {
    let never = Poller::never();
    disjoint_values_within(facts, disjoint, declared, subject, decode, memory, &never)
        .expect("never stops")
}

/// prp-pdw and prp-adp by data value: two facts of disjoint properties about one subject
/// whose objects are two terms of one data value (an integer and its spelling with a leading
/// zero). The same term is the rules' own join, left to them. A literal without a value (an
/// ill-typed one, a datatype outside the map, a value the owner doesn't represent) has
/// nothing to compare, so only its term joins.
///
/// `facts`: each fact with whether the change being judged added it; a clash is reported
/// only where one of its two facts was added, or the change declared its two properties
/// disjoint (`declared`), as the delta executor's check reports what a change introduces. A
/// fact listed twice counts once. `subject` maps a subject to the one its facts are kept
/// under (a class's representative over a compact closure).
///
/// Charged to `memory` as [`Violations`] are; the value map is reasoning's working memory,
/// watched rather than charged, as the closure it reads is. Each subject and value's facts are
/// kept by property, and a property is paired only with its declared partners there, each
/// pair once: O(facts × log + the pairs of declared partners). Each fact and each pair counts
/// on `poll`: [`Stopped`] where it stopped, never a report that missed what it didn't weigh.
pub(crate) fn disjoint_values_within(
    facts: impl IntoIterator<Item = (Triple, bool)>,
    disjoint: &DisjointProperties,
    declared: &dyn Fn(u64, u64) -> bool,
    subject: &dyn Fn(u64) -> u64,
    decode: &dyn Fn(u64) -> Option<Term>,
    memory: &Arc<Budget>,
    poll: &Poller<'_>,
) -> Result<Violations, Stopped> {
    let mut out = Violations::new(Arc::clone(memory));
    let mut by_value: BTreeMap<(u64, Value), ByProperty> = BTreeMap::new();
    for ([s, p, o], added) in facts {
        if poll.tick() {
            return Err(Stopped);
        }
        if !disjoint.has(p) || !TermId::from_raw(o).kind().is_literal() {
            continue;
        }
        let Some(Term::Literal(literal)) = decode(o) else {
            continue;
        };
        let Judged::Value(value) = judge(&literal) else {
            continue;
        };
        let of_p = by_value.entry((subject(s), value)).or_default();
        *of_p.entry(p).or_default().entry(o).or_default() |= added;
    }
    let mut partners = Vec::new();
    'values: for ((s, _), by_property) in &by_value {
        for (&p, of_p) in by_property {
            // The partners this subject and value have facts of, each visit counted, a miss
            // too: a property disjoint with many costs its visits, never an unpolled stretch.
            partners.clear();
            for q in disjoint.partners(p) {
                if poll.tick() {
                    return Err(Stopped);
                }
                if q >= p && by_property.contains_key(&q) {
                    partners.push(q);
                }
            }
            partners.sort_unstable();
            partners.dedup();
            for &q in &partners {
                let Some(of_q) = by_property.get(&q) else {
                    continue;
                };
                for (i, (&a, &a_added)) in of_p.iter().enumerate() {
                    // A property's own terms, each pair once.
                    for (&b, &b_added) in of_q.iter().skip(if q == p { i + 1 } else { 0 }) {
                        if poll.tick() {
                            return Err(Stopped);
                        }
                        if a == b || !(a_added || b_added || declared(p, q)) {
                            continue;
                        }
                        // A report that takes nothing more, its group or its record refused,
                        // ends the search.
                        if let Some(name) = disjoint.clash(p, q) {
                            let Some(group) = out.group(name, 5) else {
                                break 'values;
                            };
                            if !out.record(group, [*s, p, a, q, b]) {
                                break 'values;
                            }
                        }
                    }
                }
            }
        }
    }
    out.finish();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nrese_rdf::NamedNode;

    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

    fn typed(value: &str, local: &str) -> Literal {
        Literal::new_typed_literal(value, NamedNode::new_unchecked(format!("{XSD}{local}")))
    }

    /// The rules on a materialisation (moved from the store's mutation pipeline tests,
    /// which keep the commit's rejection): a value outside a data property's range
    /// datatype breaks dt-not-type, a functional data property with two different values
    /// dt-diff; equal values under two lexical forms, and values in range, break neither.
    #[test]
    fn a_materialisation_reports_values_outside_their_range_and_two_functional_values() {
        use nrese_engine::{Engine, EngineConfig};
        use nrese_rdf_io::{RdfFormat, RdfParser};
        let rules = |data: &str| -> Vec<String> {
            let engine = Engine::new(EngineConfig::default()).unwrap();
            let mut tx = engine.transaction();
            let text = format!(
                "@prefix ex: <http://example.com/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
                 @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> . @prefix xsd: <{XSD}> .
                 ex:age a owl:DatatypeProperty, owl:FunctionalProperty ;
                     rdfs:range xsd:nonNegativeInteger .
                 ex:weight rdfs:range xsd:double .
                 ex:name rdfs:range xsd:string .
                 ex:code rdfs:range xsd:token .
                 ex:big rdfs:range xsd:long .
                 ex:hex rdfs:range xsd:hexBinary .
                 ex:born a owl:DatatypeProperty, owl:FunctionalProperty .
                 ex:when rdfs:range xsd:dateTime .
                 ex:any rdfs:range rdfs:Literal .
                 @prefix rdf: <{RDF}> .
                 {data}"
            );
            for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
                tx.insert(quad.unwrap().as_ref());
            }
            let program =
                super::super::Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| {
                    tx.intern(t)
                });
            tx.commit().unwrap();
            let closure = super::super::materialise(&program, &engine.snapshot());
            let mut rules: Vec<String> = closure
                .violations
                .iter()
                .map(|(rule, _)| rule.to_owned())
                .collect();
            rules.sort();
            rules.dedup();
            rules
        };
        let none: Vec<String> = Vec::new();
        assert_eq!(
            rules("ex:a ex:age 42 ; ex:weight 1.5e0 ; ex:name \"Ann\" ."),
            none
        );
        // Equal values under two lexical forms are one value.
        assert_eq!(rules("ex:a ex:age 42, \"042\"^^xsd:integer ."), none);
        assert_eq!(rules("ex:a ex:age 42, 43 ."), ["dt-diff"], "two ages");
        assert_eq!(
            rules("ex:a ex:age -1 ."),
            ["dt-not-type"],
            "below the range"
        );
        assert_eq!(
            rules("ex:a ex:age \"forty\" ."),
            ["dt-not-type"],
            "a string"
        );
        assert_eq!(
            rules("ex:a ex:weight 70 ."),
            ["dt-not-type"],
            "an integer is no double"
        );
        assert_eq!(
            rules("ex:a ex:name \"Ann\"@en ."),
            ["dt-not-type"],
            "a language string is no xsd:string"
        );
        // A string with two inner spaces is no xsd:token (XML Schema 1.1 Part 2 §3.4.2).
        assert_eq!(
            rules("ex:a ex:code \"a  b\" ."),
            ["dt-not-type"],
            "no token"
        );
        // Guard (holds on the base too).
        assert_eq!(rules("ex:a ex:code \"a b\" ."), none, "a token");
        // rdf:PlainLiteral's strings hold XML's Char only (rdf:PlainLiteral §§2-3): a language
        // string holding U+0001 is outside it;
        // an ordinary one is inside.
        assert_eq!(
            rules("ex:plain rdfs:range rdf:PlainLiteral . ex:a ex:plain \"a\\u0001b\"@en ."),
            ["dt-not-type"],
            "U+0001 is no PlainLiteral text"
        );
        assert_eq!(
            rules("ex:plain rdfs:range rdf:PlainLiteral . ex:a ex:plain \"a\"@en ."),
            none,
            "an ordinary language string is a PlainLiteral"
        );
        // Every literal of OWL 2's datatype map is judged by its data value (OWL 2 Structural
        // Specification §4, OWL 2 Profiles table 8). An ill-typed literal has no value, so it is
        // in no value space (RDF 1.2 Concepts §3.4: "a semantic inconsistency"). Every row is
        // checked and the wrong ones reported together.
        let dt_not_type: &[&str] = &["dt-not-type"];
        let dt_diff: &[&str] = &["dt-diff"];
        let red: &[(&str, &[&str], &str)] = &[
            (
                "ex:a ex:age \"abc\"^^xsd:integer .",
                dt_not_type,
                "an ill-typed integer",
            ),
            (
                "ex:a ex:name \"yes\"^^xsd:boolean .",
                dt_not_type,
                "an ill-typed boolean",
            ),
            (
                "ex:a ex:hex \"F\"^^xsd:hexBinary .",
                dt_not_type,
                "an ill-typed hexBinary",
            ),
            // §4.2: integers have no bound; 2^63 is past xsd:long's.
            (
                "ex:a ex:big 9223372036854775808 .",
                dt_not_type,
                "2^63 is no long",
            ),
            (
                "ex:a ex:age 18446744073709551616, 18446744073709551617 .",
                dt_diff,
                "two ages past 2^64",
            ),
            // §4.5: the value spaces of hexBinary and base64Binary are disjoint.
            (
                "ex:a ex:hex \"AQ==\"^^xsd:base64Binary .",
                dt_not_type,
                "base64 is no hex",
            ),
            // rdf:PlainLiteral "abc@en" is the tagged string "abc"@en, no xsd:string.
            (
                "ex:a ex:name \"abc@en\"^^rdf:PlainLiteral .",
                dt_not_type,
                "a tagged plain literal",
            ),
            // §4.7: one instant at two offsets is equal but not identical: two values.
            (
                "ex:a ex:born \"1956-06-25T04:00:00-05:00\"^^xsd:dateTime, \
                 \"1956-06-25T10:00:00+01:00\"^^xsd:dateTime .",
                dt_diff,
                "one instant at two offsets",
            ),
            // A year past what is represented doesn't excuse the rest of the form (XML
            // Schema 1.1 Part 2 §3.3.7.2, §3.4.28.1): still ill-typed.
            (
                "ex:a ex:when \"100000000001-13-01T00:00:00Z\"^^xsd:dateTime .",
                dt_not_type,
                "a year past what is represented, month 13",
            ),
            (
                "ex:a ex:any \"100000000001-01-01T00:00:00\"^^xsd:dateTimeStamp .",
                dt_not_type,
                "a year past what is represented, a dateTimeStamp without a timezone",
            ),
        ];
        // Guards (accepted on the base too): values in their range, one value under two
        // lexical forms, and a datatype outside the map, which is not judged.
        let guards: &[(&str, &[&str], &str)] = &[
            ("ex:a ex:hex \"0F\"^^xsd:hexBinary .", &[], "a hexBinary"),
            (
                "ex:a ex:age 18446744073709551616 .",
                &[],
                "2^64 is a nonNegativeInteger",
            ),
            ("ex:a ex:big -9223372036854775808 .", &[], "-2^63 is a long"),
            (
                "ex:a ex:name \"abc@\"^^rdf:PlainLiteral .",
                &[],
                "an untagged plain literal",
            ),
            (
                "ex:a ex:born \"2000-01-01T00:00:00Z\"^^xsd:dateTime, \
                 \"2000-01-01T00:00:00.000Z\"^^xsd:dateTime .",
                &[],
                "one date-time under two lexical forms",
            ),
            (
                "ex:a ex:age \"2001\"^^xsd:gYear .",
                &[],
                "gYear is outside the map",
            ),
            // A year has no bound (XML Schema 1.1 Part 2 §3.3.7.2): one past what is
            // represented is valid, not judged, never an inconsistency.
            (
                "ex:a ex:when \"100000000001-01-01T00:00:00Z\"^^xsd:dateTime .",
                &[],
                "a year past what is represented, under xsd:dateTime",
            ),
            (
                "ex:a ex:any \"100000000001-01-01T00:00:00Z\"^^xsd:dateTime .",
                &[],
                "a year past what is represented, under rdfs:Literal",
            ),
        ];
        let wrong: Vec<String> = red
            .iter()
            .chain(guards)
            .filter_map(|&(data, expected, why)| {
                let got = rules(data);
                (got != expected).then(|| format!("{why}: {got:?}, not {expected:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn value_spaces() {
        let space = |l: Literal, dt: &str| in_value_space(&l, &format!("{XSD}{dt}"), true);
        assert_eq!(space(typed("5", "integer"), "decimal"), Some(true));
        assert_eq!(space(typed("5", "integer"), "byte"), Some(true));
        assert_eq!(space(typed("300", "integer"), "byte"), Some(false));
        assert_eq!(
            space(typed("-1", "integer"), "nonNegativeInteger"),
            Some(false)
        );
        assert_eq!(space(typed("1.5", "decimal"), "integer"), Some(false));
        assert_eq!(space(typed("2.0", "decimal"), "integer"), Some(true));
        assert_eq!(space(typed("5", "integer"), "double"), Some(false));
        assert_eq!(space(typed("5", "double"), "decimal"), Some(false));
        assert_eq!(
            space(Literal::new_simple_literal("abc"), "integer"),
            Some(false)
        );
        assert_eq!(
            space(Literal::new_simple_literal("abc"), "string"),
            Some(true)
        );
        assert_eq!(
            space(
                Literal::new_language_tagged_literal_unchecked("a", "en"),
                "string"
            ),
            Some(false)
        );
        assert_eq!(
            space(typed("2001-01-01T00:00:00", "dateTime"), "dateTimeStamp"),
            Some(false)
        );
        assert_eq!(space(typed("true", "boolean"), "boolean"), Some(true));
        // The string types' value spaces (XML Schema 1.1 Part 2 §3.4.1–3.4.7, each equal to
        // its lexical space): a string outside one isn't in it (RSH-12). Every row is checked
        // and the wrong ones reported together.
        let outside = [
            ("a\tb", "normalizedString"),
            ("a  b", "token"),
            (" a", "token"),
            ("a b", "NMTOKEN"),
            ("1a", "Name"),
            ("a:b", "NCName"),
            ("abcdefghi", "language"),
        ];
        // Guards (in the value space, so they hold on the base too).
        let inside = [
            ("a b", "normalizedString"),
            ("a b", "token"),
            ("1a", "NMTOKEN"),
            ("a:b", "Name"),
            ("_a", "NCName"),
            ("en-US", "language"),
        ];
        let rows = outside
            .map(|(v, l)| (v, l, false))
            .into_iter()
            .chain(inside.map(|(v, l)| (v, l, true)));
        let wrong: Vec<String> = rows
            .filter_map(|(value, local, expected)| {
                let got = space(Literal::new_simple_literal(value), local);
                (got != Some(expected))
                    .then(|| format!("{value:?} in xsd:{local}: {got:?}, not {expected}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert_eq!(space(typed("5", "integer"), "gYear"), None);
        assert_eq!(
            space(typed("2001", "gYear"), "integer"),
            None,
            "outside the map"
        );
        // An ill-typed literal has no value: in no value space (RDF 1.2 Concepts §3.4).
        assert_eq!(judge(&typed("abc", "integer")), Judged::IllTyped);
        assert_eq!(space(typed("abc", "integer"), "integer"), Some(false));
        let data = |l: Literal| judge(&l);
        assert_ne!(data(typed("1", "integer")), data(typed("2", "int")));
        assert_eq!(data(typed("01", "integer")), data(typed("1", "int")));
        assert_ne!(data(typed("1", "integer")), data(typed("1", "double")));
        // Identity, not IEEE equality (the W3C test "Plus and Minus Zero are Distinct").
        assert_ne!(data(typed("+0.0", "float")), data(typed("-0.0", "float")));
        assert_ne!(data(typed("0", "double")), data(typed("-0", "double")));
        assert_eq!(data(typed("NaN", "double")), data(typed("NaN", "double")));
        assert_eq!(data(typed("1.0", "double")), data(typed("1", "double")));
    }

    /// A work guard of the check's cost (in the spirit of `tests/work_guards.rs`: an exact
    /// count of work, not a time). Spec: dt-not-type binds a literal subject only (OWL 2
    /// Profiles table 8), so a type row whose subject's class holds no literal needs no
    /// datatype: its class is decoded 0 times, with every identity listed and with compact
    /// classes alike. Decoding it for every derived type row doubled the reasoning's
    /// allocations (7.85 M to 15.85 M on the deep hierarchy) for the same closure. A class
    /// with a literal member is still decoded and its clash still found.
    #[test]
    fn a_type_row_without_a_literal_subject_decodes_no_class() {
        use nrese_engine::TermKind;
        use nrese_rdf::BlankNode;
        use std::cell::Cell;
        let id = |kind, n: u64| TermId::kind_range(kind).0.raw() + n;
        let (rdf_type, class) = (id(TermKind::Iri, 1), id(TermKind::Iri, 2));
        let (a, b, c) = (
            id(TermKind::Iri, 3),
            id(TermKind::Iri, 4),
            id(TermKind::BlankNode, 1),
        );
        let text = id(TermKind::String, 1);
        // The class's decodes, and the violations found.
        let run = |facts: &[Triple], classes: Option<&EqualityClasses>| {
            let decodes = Cell::new(0);
            let decode = |term: u64| {
                if term == class {
                    decodes.set(decodes.get() + 1);
                    return Some(NamedNode::new_unchecked(format!("{XSD}integer")).into());
                }
                Some(match TermId::from_raw(term).kind() {
                    TermKind::String => Literal::new_simple_literal("abc").into(),
                    TermKind::BlankNode => BlankNode::new_unchecked("c").into(),
                    _ => NamedNode::new_unchecked(format!("http://example.com/{term}")).into(),
                })
            };
            let memory = crate::violations::unlimited();
            let found = violations(facts, rdf_type, None, classes, &decode, &memory, true);
            let found: Vec<(String, Vec<u64>)> = found
                .iter()
                .map(|(rule, bindings)| (rule.to_owned(), bindings.to_vec()))
                .collect();
            (decodes.get(), found)
        };
        let typed = |s: u64| [s, rdf_type, class];
        let none: Vec<(String, Vec<u64>)> = Vec::new();
        // Every identity's facts listed: an IRI subject, a blank-node subject.
        assert_eq!(run(&[typed(a), typed(c)], None), (0, none.clone()));
        // Compact classes without a literal member: {a, b}, {a blank node, an IRI}; and a
        // subject in no class.
        let mut classes = EqualityClasses::default();
        classes.union(a, b);
        classes.union(c, id(TermKind::Iri, 5));
        let rows = [typed(a), typed(b), typed(c), typed(id(TermKind::Iri, 6))];
        assert_eq!(run(&rows, Some(&classes)), (0, none.clone()));
        // A class with a literal member: decoded, and "abc" is no xsd:integer.
        let mut classes = EqualityClasses::default();
        classes.union(a, text);
        let clash = vec![("dt-not-type".to_owned(), vec![text, class])];
        assert_eq!(run(&[typed(a)], Some(&classes)), (1, clash.clone()));
        // A literal subject, every identity's facts listed (a generalised fact).
        assert_eq!(run(&[typed(text)], None), (1, clash));
    }

    /// A work guard of the value check's cost (an exact count of work, not a time). Spec
    /// (prp-pdw and prp-adp by value: two facts clash only where their properties are declared
    /// disjoint): a fact whose property's partners give its subject no fact is paired with
    /// nothing, so the check never asks whether such a pair was declared before the change.
    /// Many properties each give one subject one integer, each in a spelling of its own, and
    /// each is disjoint only with a property that has no fact: no pair can clash, and none is
    /// weighed.
    #[test]
    fn a_fact_whose_disjoint_partners_have_none_is_paired_with_nothing() {
        use nrese_engine::TermKind;
        use std::cell::Cell;
        let id = |kind, n: u64| TermId::kind_range(kind).0.raw() + n;
        let subject = id(TermKind::Iri, 1);
        let spellings = 64;
        let property = |n: u64| id(TermKind::Iri, 100 + n);
        let unused = |n: u64| id(TermKind::Iri, 200 + n);
        let one = |n: u64| id(TermKind::TypedLiteral, n);
        let facts: Vec<(Triple, bool)> = (1..=spellings)
            .map(|n| ([subject, property(n), one(n)], false))
            .collect();
        let disjoint = DisjointProperties::new(
            (1..=spellings).map(|n| (property(n), unused(n))),
            Vec::new(),
        );
        // "01", "001", …: one integer, a spelling for each property.
        let decode = |term: u64| {
            let n = term - id(TermKind::TypedLiteral, 0);
            Some(typed(&format!("{}1", "0".repeat(n as usize)), "integer").into())
        };
        let asked = Cell::new(0);
        let declared = |_: u64, _: u64| {
            asked.set(asked.get() + 1);
            true
        };
        let memory = Arc::new(Budget::unlimited());
        let found = disjoint_values(facts, &disjoint, &declared, &|s| s, &decode, &memory);
        assert!(found.first().is_none(), "a clash of no declared pair");
        assert_eq!(asked.get(), 0, "pairs weighed that no declaration joins");
        // The partners a subject has no fact of are visited, and each visit counts: one fact
        // of a property disjoint with many properties that have none, under a stop that
        // fires once the check is under way, stops the check.
        let wide = property(0);
        let many = DisjointProperties::new((1..=1 << 17).map(|n| (wide, unused(n))), Vec::new());
        let polls = std::sync::atomic::AtomicUsize::new(0);
        let stop = || polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0;
        let poll = Poller::new(&stop).expect("premise: the stop hasn't fired at the start");
        let fact = [([subject, wide, one(1)], false)];
        let visited =
            disjoint_values_within(fact, &many, &declared, &|s| s, &decode, &memory, &poll);
        assert!(
            matches!(visited, Err(Stopped)),
            "the visits of partners without facts, never polled"
        );
    }
}
