//! The theory against brute force: random constraints over a finite universe (each
//! variable confined to it by an enumeration), decided by trying every assignment, with
//! the membership of a value in a range computed straight from the range's meaning, not
//! through value sets. A clash must hold for exactly the constraints its dependency set
//! names (what backjumping relies on).

use std::collections::HashMap;

use nrese_owl::{
    Axiom, ClassExpr, DataRange, DataTerms, ExprId, Interner, Literal, Ontology, RangeId, Term,
};
use nrese_xsd::owl::{Rational, Value};

use super::{DataVar, DatatypeTheory, Ranges, Verdict};
use crate::tableau::depset::{DepSetId, DepSets};
use crate::tableau::{Answer, Config, consistency};

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

struct Fixture {
    table: Interner<DataRange>,
    data: DataTerms,
    next: Term,
    integer: Term,
    string: Term,
    boolean: Term,
    min: Term,
    max_ex: Term,
    universe: Vec<(Term, Value)>,
}

impl Fixture {
    fn new() -> Self {
        let mut f = Fixture {
            table: Interner::default(),
            data: DataTerms::default(),
            next: 100,
            integer: 1,
            string: 2,
            boolean: 3,
            min: 4,
            max_ex: 5,
            universe: Vec::new(),
        };
        for (t, local) in [
            (1, "integer"),
            (2, "string"),
            (3, "boolean"),
            (4, "minInclusive"),
            (5, "maxExclusive"),
        ] {
            f.data.iris.insert(t, format!("{XSD}{local}"));
        }
        for i in -2..=2 {
            let t = f.literal(&i.to_string(), "integer");
            f.universe
                .push((t, Value::Real(Rational::integer(i).unwrap())));
        }
        for s in ["a", "b"] {
            let t = f.literal(s, "string");
            f.universe.push((t, Value::String(s.into())));
        }
        let t = f.literal("true", "boolean");
        f.universe.push((t, Value::Boolean(true)));
        f
    }

    fn literal(&mut self, lexical: &str, datatype: &str) -> Term {
        self.next += 1;
        self.data.literals.insert(
            self.next,
            Literal {
                lexical: lexical.into(),
                datatype: Some(format!("{XSD}{datatype}")),
                language: None,
            },
        );
        self.next
    }

    fn r(&mut self, range: DataRange) -> RangeId {
        RangeId(self.table.intern(range))
    }

    fn random(&mut self, rng: &mut impl FnMut(u64) -> u64, depth: u32) -> RangeId {
        if depth == 0 || rng(3) == 0 {
            let k = rng(5) as usize;
            let lit = self.universe[k].0;
            return match rng(7) {
                0 => self.r(DataRange::Datatype(self.integer)),
                1 => self.r(DataRange::Datatype(self.string)),
                2 => self.r(DataRange::Datatype(self.boolean)),
                3 => self.r(DataRange::Restriction(self.integer, vec![(self.min, lit)])),
                4 => self.r(DataRange::Restriction(
                    self.integer,
                    vec![(self.max_ex, lit)],
                )),
                5 => {
                    let one = self.universe[rng(self.universe.len() as u64) as usize].0;
                    self.r(DataRange::OneOf(vec![one]))
                }
                _ => self.r(DataRange::Literal),
            };
        }
        let a = self.random(rng, depth - 1);
        match rng(3) {
            0 => self.r(DataRange::Not(a)),
            1 => {
                let b = self.random(rng, depth - 1);
                self.r(DataRange::And(sorted(vec![a, b])))
            }
            _ => {
                let b = self.random(rng, depth - 1);
                self.r(DataRange::Or(sorted(vec![a, b])))
            }
        }
    }

    /// Membership from the range's meaning.
    fn member(&self, r: RangeId, v: &Value) -> bool {
        let integer = |v: &Value| matches!(v, Value::Real(q) if q.is_integer());
        let literal = |t: &Term| self.universe.iter().find(|(u, _)| u == t).map(|(_, x)| x);
        match self.table.get(r.0) {
            DataRange::Literal => true,
            DataRange::Datatype(t) if *t == self.integer => integer(v),
            DataRange::Datatype(t) if *t == self.string => matches!(v, Value::String(_)),
            DataRange::Datatype(_) => matches!(v, Value::Boolean(_)),
            DataRange::Restriction(_, facets) => {
                let (facet, bound) = facets[0];
                let Some(Value::Real(b)) = literal(&bound) else {
                    // A facet value outside the facet space: no member.
                    return false;
                };
                let Value::Real(q) = v else { return false };
                integer(v) && if facet == self.min { q >= b } else { q < b }
            }
            DataRange::OneOf(xs) => xs.iter().any(|t| literal(t) == Some(v)),
            DataRange::Not(x) => !self.member(*x, v),
            DataRange::And(xs) => xs.iter().all(|x| self.member(*x, v)),
            DataRange::Or(xs) => xs.iter().any(|x| self.member(*x, v)),
        }
    }
}

fn sorted(mut v: Vec<RangeId>) -> Vec<RangeId> {
    v.sort();
    v.dedup();
    v
}

/// A theory instance as plain data, for brute force.
struct Case {
    vars: usize,
    /// (var, range, positive, point)
    constraints: Vec<(usize, RangeId, bool, u32)>,
    unequal: Vec<(usize, usize, u32)>,
    merges: Vec<(usize, usize, u32)>,
}

/// Whether the constraints whose points are in `allowed` (all if `None`) are satisfiable.
fn brute_force(f: &Fixture, case: &Case, allowed: Option<&[u32]>) -> bool {
    let ok = |p: u32| allowed.is_none_or(|a| a.contains(&p));
    let values: Vec<&Value> = f.universe.iter().map(|(_, v)| v).collect();
    let mut assignment = vec![0usize; case.vars];
    loop {
        let holds = case
            .constraints
            .iter()
            .filter(|c| ok(c.3))
            .all(|&(v, r, positive, _)| f.member(r, values[assignment[v]]) == positive)
            && case
                .unequal
                .iter()
                .filter(|u| ok(u.2))
                .all(|&(a, b, _)| values[assignment[a]] != values[assignment[b]])
            && case
                .merges
                .iter()
                .filter(|m| ok(m.2))
                .all(|&(a, b, _)| values[assignment[a]] == values[assignment[b]]);
        if holds {
            return true;
        }
        let mut k = 0;
        loop {
            if k == case.vars {
                return false;
            }
            assignment[k] += 1;
            if assignment[k] < values.len() {
                break;
            }
            assignment[k] = 0;
            k += 1;
        }
    }
}

/// The tableau's answer to `case` as an ontology: one individual with a value of a data
/// property of its own per variable, in the variable's ranges; unequal variables' properties
/// are disjoint, merged ones' are below one functional property.
fn tableau_answer(f: &mut Fixture, case: &Case) -> Answer {
    const VALUES: Term = 1_000;
    const MERGED: Term = 2_000;
    const INDIVIDUAL: Term = 3_000;
    let property = |v: usize| VALUES + v as Term;
    let mut o = Ontology::default();
    for v in 0..case.vars {
        let mut ranges = Vec::new();
        for &(of, r, positive, _) in &case.constraints {
            if of == v {
                ranges.push(if positive { r } else { f.r(DataRange::Not(r)) });
            }
        }
        let range = f.r(DataRange::And(sorted(ranges)));
        let some = ExprId(o.classes.intern(ClassExpr::DataSome(property(v), range)));
        o.axioms.push(Axiom::ClassAssertion(some, INDIVIDUAL));
    }
    for &(a, b, _) in &case.unequal {
        let pair = vec![property(a.min(b)), property(a.max(b))];
        o.axioms.push(Axiom::DisjointDataProperties(pair));
    }
    for (i, &(a, b, _)) in case.merges.iter().enumerate() {
        let one = MERGED + i as Term;
        o.axioms.push(Axiom::FunctionalDataProperty(one));
        for v in [a, b] {
            o.axioms.push(Axiom::SubDataPropertyOf(property(v), one));
        }
    }
    o.sources = vec![Vec::new(); o.axioms.len()];
    o.ranges = f.table.clone();
    o.data = f.data.clone();
    let config = Config {
        portfolio: false,
        ..Config::default()
    };
    consistency(&o, &config).answer
}

/// Spec (*Direct Semantics* §2.2, §2.3: data values are elements of one domain, a range a set
/// of them): data values with ranges, some different and some the same, exist exactly where an
/// assignment over the finite universe does; the tableau answers so, merges included. The
/// theory, asked of the values no merge joins, says the same, and its clash's dependencies are
/// a set of constraints without an assignment.
#[test]
fn data_values_agree_with_brute_force_and_the_theorys_clashes_suffice() {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut rng = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let (mut sat, mut clash, mut merged) = (0, 0, [0, 0]);
    for round in 0..3000 {
        let mut f = Fixture::new();
        let all: Vec<Term> = f.universe.iter().map(|(t, _)| *t).collect();
        let universe = f.r(DataRange::OneOf(all));
        let vars = 1 + rng(4) as usize;
        let mut case = Case {
            vars,
            constraints: Vec::new(),
            unequal: Vec::new(),
            merges: Vec::new(),
        };
        let mut point = 0u32;
        for v in 0..vars {
            // Confined to the universe, at no point (always).
            case.constraints.push((v, universe, true, 0));
            for _ in 0..rng(3) {
                point += 1;
                let r = f.random(&mut rng, 2);
                case.constraints.push((v, r, rng(3) != 0, point));
            }
        }
        for _ in 0..rng(5) {
            let (a, b) = (rng(vars as u64) as usize, rng(vars as u64) as usize);
            if a != b {
                point += 1;
                case.unequal.push((a, b, point));
            }
        }
        if rng(4) == 0 && vars > 1 {
            point += 1;
            case.merges.push((0, 1, point));
        }
        let expected = brute_force(&f, &case, None);
        let answer = match expected {
            true => Answer::Consistent,
            false => Answer::Inconsistent,
        };
        assert_eq!(tableau_answer(&mut f, &case), answer, "round {round}");
        if !case.merges.is_empty() {
            merged[usize::from(expected)] += 1;
            continue;
        }
        let mut ranges = Ranges::from_parts(f.table.clone(), f.data.clone(), HashMap::new());
        ranges.finish();
        let mut deps = DepSets::default();
        let mut theory = DatatypeTheory::default();
        let vs: Vec<DataVar> = (0..vars).map(|_| theory.var()).collect();
        let dep = |p: u32, deps: &mut DepSets| {
            if p == 0 {
                DepSetId::EMPTY
            } else {
                deps.single(p)
            }
        };
        for &(v, r, positive, p) in &case.constraints {
            let d = dep(p, &mut deps);
            theory.add_range(vs[v], r, positive, d);
        }
        for &(a, b, p) in &case.unequal {
            let d = dep(p, &mut deps);
            theory.add_not_equal(vs[a], vs[b], d);
        }
        let verdict = theory.check_until(&vs, &ranges, &mut deps, &|| false);
        match verdict {
            Verdict::Sat {
                approximate,
                limited,
            } => {
                assert!(
                    expected,
                    "round {round}: the theory says sat, brute force not"
                );
                assert_eq!((approximate, limited), (None, None), "exact ranges");
                sat += 1;
            }
            Verdict::Stopped => unreachable!("never stopped"),
            Verdict::Clash(d) => {
                assert!(
                    !expected,
                    "round {round}: the theory says clash, brute force not"
                );
                let points = deps.points(d);
                assert!(
                    !brute_force(&f, &case, Some(&points)),
                    "round {round}: the clash's dependencies {points:?} are satisfiable"
                );
                clash += 1;
            }
        }
    }
    assert!(
        sat > 300 && clash > 300 && merged.iter().all(|&n| n > 100),
        "each kind occurs: {sat} sat, {clash} clash, {merged:?} merged"
    );
}

/// The answer doesn't depend on the thread it runs on.
#[test]
fn a_large_component_is_checked() {
    let mut f = Fixture::new();
    let mut theory = DatatypeTheory::default();
    let mut path: Vec<DataVar> = Vec::new();
    for i in 0..2_000 {
        let value = f.literal(&format!("n{i}"), "string");
        let one = f.r(DataRange::OneOf(vec![value]));
        path.push(theory.var());
        theory.add_range(path[i], one, true, DepSetId::EMPTY);
    }
    for ends in path.windows(2) {
        theory.add_not_equal(ends[0], ends[1], DepSetId::EMPTY);
    }
    let mut ranges = Ranges::from_parts(f.table.clone(), f.data.clone(), HashMap::new());
    ranges.finish();
    let verdict = std::thread::scope(|scope| {
        let small = std::thread::Builder::new().stack_size(128 << 10);
        let check = || theory.check_until(&path, &ranges, &mut DepSets::default(), &|| false);
        small.spawn_scoped(scope, check).expect("starts").join()
    });
    let sat = Verdict::Sat {
        approximate: None,
        limited: None,
    };
    assert_eq!(verdict.expect("ends"), sat);
}

/// Unequal values in sets of texts that mention more patterns together than one set holds, by
/// hand:
/// - `x` in `a|…|g` and `y` in `h|…|m` take "a" and "h".
/// - Over seven and six spellings of the one text "a" (`a`, `(a)`, `((a))`, …) they have one value
///   for two: a clash.
#[test]
fn unequal_values_past_the_patterns_of_one_set_are_searched() {
    let mut f = Fixture::new();
    f.data.iris.insert(6, format!("{XSD}pattern"));
    let mut any_of = |patterns: Vec<String>| {
        let each = patterns.iter().map(|pattern| {
            let pattern = f.literal(pattern, "string");
            f.r(DataRange::Restriction(f.string, vec![(6, pattern)]))
        });
        let each = sorted(each.collect());
        f.r(DataRange::Or(each))
    };
    let letters = |of: &str| of.chars().map(String::from).collect();
    let spellings = |depths: std::ops::Range<usize>| {
        let spelt = |n| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        depths.map(spelt).collect()
    };
    let (seven, six) = (any_of(letters("abcdefg")), any_of(letters("hijklm")));
    let (seven_same, six_same) = (any_of(spellings(0..7)), any_of(spellings(7..13)));
    let mut ranges = Ranges::from_parts(f.table.clone(), f.data.clone(), HashMap::new());
    ranges.finish();
    let sat = Verdict::Sat {
        approximate: None,
        limited: None,
    };
    for (of, want) in [
        ([seven, six], &sat),
        ([seven_same, six_same], &Verdict::Clash(DepSetId::EMPTY)),
    ] {
        let mut deps = DepSets::default();
        let mut theory = DatatypeTheory::default();
        let path: Vec<DataVar> = of.iter().map(|_| theory.var()).collect();
        for (&v, &range) in path.iter().zip(&of) {
            theory.add_range(v, range, true, DepSetId::EMPTY);
        }
        for ends in path.windows(2) {
            theory.add_not_equal(ends[0], ends[1], DepSetId::EMPTY);
        }
        let verdict = theory.check_until(&path, &ranges, &mut deps, &|| false);
        assert_eq!(verdict, *want, "{of:?}");
    }
}

/// Spec (OWL 2 Structural Specification, 9.4 and 11.2): a defined datatype has the values of
/// its range, however many definitions share one; of one defined through itself no value is
/// certain and none that its range allows is ruled out.
#[test]
fn a_defined_datatype_has_the_values_of_its_range() {
    let mut f = Fixture::new();
    let integer = f.r(DataRange::Datatype(f.integer));
    let top = f.r(DataRange::Datatype(1000));
    let mut definitions = HashMap::new();
    for i in 0..60 {
        let below = [0, 1].map(|side| f.r(DataRange::Datatype(1002 + 2 * i + side)));
        let both = f.r(DataRange::And(below.to_vec()));
        definitions.extend([(1000 + 2 * i, both), (1001 + 2 * i, both)]);
    }
    definitions.extend([(1120, integer), (1121, integer)]);
    let mut parts: Vec<_> = (2000..4000)
        .map(|name| f.r(DataRange::Datatype(name)))
        .collect();
    let itself = parts[0];
    parts.push(integer);
    let within = f.r(DataRange::And(parts));
    definitions.extend((2000..4000).map(|name| (name, within)));
    let mut ranges = Ranges::from_parts(f.table.clone(), f.data.clone(), definitions);
    ranges.finish();
    let (one, text) = (
        Value::Real(Rational::integer(1).unwrap()),
        Value::String("a".into()),
    );
    let values = ranges.eval(top);
    assert!(values.is_exact() && values.under.contains(&one) && !values.over.contains(&text));
    let values = ranges.eval(itself);
    assert!(!values.is_exact() && !values.under.contains(&one) && values.over.contains(&one));
}

/// Spec (OWL 2 Structural Specification §4.1): a variable takes only values its range holds. `x`
/// in {1, 2}, unequal to `y` in {1} or (the decimals from 0.0 to 0.0 without the integers, which
/// are none) and to `z` in {2}, has no value.
#[test]
fn variables_take_only_values_their_ranges_hold() {
    let mut f = Fixture::new();
    f.data.iris.insert(6, format!("{XSD}decimal"));
    f.data.iris.insert(7, format!("{XSD}maxInclusive"));
    let (zero, one, two) = (
        f.literal("0.0", "decimal"),
        f.literal("1", "integer"),
        f.literal("2", "integer"),
    );
    let integer = f.r(DataRange::Datatype(f.integer));
    let not_integer = f.r(DataRange::Not(integer));
    let decimal_zero = f.r(DataRange::Restriction(6, vec![(f.min, zero), (7, zero)]));
    let none = f.r(DataRange::And(sorted(vec![decimal_zero, not_integer])));
    let only_one = f.r(DataRange::OneOf(vec![one]));
    let y = f.r(DataRange::Or(sorted(vec![only_one, none])));
    let x = f.r(DataRange::OneOf(vec![one, two]));
    let z = f.r(DataRange::OneOf(vec![two]));
    let mut ranges = Ranges::from_parts(f.table.clone(), f.data.clone(), HashMap::new());
    ranges.finish();
    let (mut deps, mut theory) = (DepSets::default(), DatatypeTheory::default());
    let vars = [x, y, z].map(|range| {
        let v = theory.var();
        theory.add_range(v, range, true, DepSetId::EMPTY);
        v
    });
    for other in &vars[1..] {
        theory.add_not_equal(vars[0], *other, DepSetId::EMPTY);
    }
    let verdict = theory.check_until(&vars, &ranges, &mut deps, &|| false);
    assert_eq!(verdict, Verdict::Clash(DepSetId::EMPTY));
}

/// A language range too long for the automaton (32,768 letters) is undecided, as a pattern
/// too large is: the range left out, a superset, never a panic.
#[test]
fn a_language_range_past_the_automaton_is_undecided() {
    let mut f = Fixture::new();
    let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    f.data.iris.insert(7, format!("{rdf}PlainLiteral"));
    f.data.iris.insert(8, format!("{rdf}langRange"));
    let range = f.literal(&"a".repeat(32_768), "string");
    let r = f.r(DataRange::Restriction(7, vec![(8, range)]));
    let mut ranges = Ranges::from_parts(f.table.clone(), f.data.clone(), HashMap::new());
    ranges.finish();
    let (mut deps, mut theory) = (DepSets::default(), DatatypeTheory::default());
    let x = theory.var();
    theory.add_range(x, r, true, DepSetId::EMPTY);
    let verdict = theory.check_until(&[x], &ranges, &mut deps, &|| false);
    assert!(
        matches!(
            verdict,
            Verdict::Sat {
                approximate: Some(_),
                ..
            }
        ),
        "the range left out, a superset: {verdict:?}"
    );
}

/// A length past 64 bits is that length (OWL 2 Structural Specification §4.3): `x` in (the decimals
/// from 0.0 to 0.0 without the integers, which are none) or the strings of 2⁶⁴ characters, unequal
/// to `y` in {""}, has a value.
#[test]
fn strings_of_a_length_past_64_bits_are_values() {
    let mut f = Fixture::new();
    f.data.iris.insert(6, format!("{XSD}decimal"));
    f.data.iris.insert(7, format!("{XSD}maxInclusive"));
    f.data.iris.insert(8, format!("{XSD}length"));
    let zero = f.literal("0.0", "decimal");
    let past = f.literal("18446744073709551616", "nonNegativeInteger");
    let empty = f.literal("", "string");
    let integer = f.r(DataRange::Datatype(f.integer));
    let not_integer = f.r(DataRange::Not(integer));
    let decimal_zero = f.r(DataRange::Restriction(6, vec![(f.min, zero), (7, zero)]));
    let none = f.r(DataRange::And(sorted(vec![decimal_zero, not_integer])));
    let long = f.r(DataRange::Restriction(f.string, vec![(8, past)]));
    let x = f.r(DataRange::Or(sorted(vec![none, long])));
    let y = f.r(DataRange::OneOf(vec![empty]));
    let mut ranges = Ranges::from_parts(f.table.clone(), f.data.clone(), HashMap::new());
    ranges.finish();
    let (mut deps, mut theory) = (DepSets::default(), DatatypeTheory::default());
    let vars = [x, y].map(|range| {
        let v = theory.var();
        theory.add_range(v, range, true, DepSetId::EMPTY);
        v
    });
    theory.add_not_equal(vars[0], vars[1], DepSetId::EMPTY);
    let verdict = theory.check_until(&vars, &ranges, &mut deps, &|| false);
    let exact = Verdict::Sat {
        approximate: None,
        limited: None,
    };
    assert_eq!(verdict, exact);
}

/// NaN is one value (OWL 2 Structural Specification §4.2): `x` in {INF, NaN, true, false}, unequal to
/// `y` in {INF} and to `z` in {NaN}, is a boolean in every model.
#[test]
fn a_model_takes_no_second_nan() {
    for datatype in ["float", "double"] {
        let mut f = Fixture::new();
        let [infinity, nan] = ["INF", "NaN"].map(|lexical| f.literal(lexical, datatype));
        let [yes, no] = ["true", "false"].map(|lexical| f.literal(lexical, "boolean"));
        let of = [vec![infinity, nan, yes, no], vec![infinity], vec![nan]]
            .map(|values| f.r(DataRange::OneOf(values)));
        let mut ranges = Ranges::from_parts(f.table.clone(), f.data.clone(), HashMap::new());
        ranges.finish();
        let mut theory = DatatypeTheory::default();
        let vars = of.map(|range| {
            let v = theory.var();
            theory.add_range(v, range, true, DepSetId::EMPTY);
            v
        });
        for other in &vars[1..] {
            theory.add_not_equal(vars[0], *other, DepSetId::EMPTY);
        }
        let model = theory.assign(&vars, &ranges, &|| false).expect("a model");
        assert!(
            matches!(model[0], Value::Boolean(_)),
            "{datatype}: {model:?}"
        );
    }
}
