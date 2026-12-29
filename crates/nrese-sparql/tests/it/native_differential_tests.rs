//! XC3 gate: the native executor gives the same results as the reference evaluator
//! (`nrese-sparql-reference`, the specification's algebra evaluated without optimisations)
//! on the same snapshot.
//!
//! Random datasets mix every term kind the operators distinguish: IRIs, inline and
//! dictionary numbers, strings with and without language tags, dates, booleans. Random
//! queries combine BGPs (shared, repeated and unbound variables, unknown constants), FILTERs,
//! OPTIONAL (with filters), UNION, MINUS, (NOT) EXISTS, GROUP BY with every supported
//! aggregate, DISTINCT, ORDER BY and LIMIT. Every query must run natively
//! ([`runs_natively`]); results are compared as multisets, and as sequences where ORDER BY
//! covers every projected variable (so ties are identical rows). A third of the
//! default-graph statements are inferred, and every query runs under a random read model
//! (asserted, inferred or both).
//!
//! With `NRESE_ORACLE_DUMP=<dir>`, the random, pushed-filter and computed-value tests also
//! write their datasets and compared queries with the native rows, for a second oracle to
//! answer ([`Dump`]; benches/oracle).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use nrese_engine::{EncodedTriple, Engine, EngineConfig, ReadModel};
use nrese_rdf::vocab::xsd;
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{
    PlannedStep, QueryEvaluationError, QueryOptions, QueryResults, evaluate_query, explain_query,
    plan_query, runs_natively,
};
use nrese_sparql_syntax::SparqlParser;

use crate::depth_tests::largest;

pub(crate) const EX: &str = "http://example.com/";

/// The reference evaluator's answer on what `snapshot` holds in `options.read_model`.
fn reference(
    snapshot: &nrese_engine::Snapshot,
    query: &nrese_sparql_syntax::Query,
    options: &QueryOptions,
) -> Result<QueryResults<'static>, nrese_sparql::QueryEvaluationError> {
    nrese_sparql_reference::evaluate_query(snapshot, query, options)
}

/// Applies `update` to `engine`: natively, or (`reference`) on the reference evaluator's
/// copy of the engine's statements, written back as the engine's asserted statements.
fn update_engine(
    engine: &Engine,
    update: &nrese_sparql_syntax::Update,
    options: &nrese_sparql::UpdateOptions,
    reference: bool,
) {
    if !reference {
        let mut tx = engine.transaction();
        nrese_sparql::apply_update(&mut tx, update, options).unwrap();
        tx.commit().unwrap();
        return;
    }
    // The WHERE reads what a query reads, inferred statements included; the changes go
    // to the engine as the removals and insertions a native update makes.
    let before =
        nrese_sparql_reference::Dataset::from_snapshot(&engine.snapshot(), ReadModel::Materialised);
    let mut dataset = before.clone();
    let query_options = QueryOptions {
        dataset: options.using.clone(),
        union_default_graph: options.union_default_graph,
        ..QueryOptions::default()
    };
    dataset.update(update, &query_options).unwrap();
    let old: HashSet<&Quad> = before.quads().collect();
    let new: HashSet<&Quad> = dataset.quads().collect();
    let mut tx = engine.transaction();
    for quad in old.difference(&new) {
        tx.remove(quad.as_ref());
    }
    for quad in new.difference(&old) {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
}

/// SplitMix64: deterministic test-case generation.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    /// The generator of a test's base seed, varied by `NRESE_FUZZ_SEED` (a number) for bug
    /// hunts over many seeds; without it, the same cases on every run.
    pub(crate) fn seeded(base: u64) -> Self {
        Self(nrese_seed::varied(base))
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    pub(crate) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

/// Whether a random test that has drawn `drawn` cases draws another: every one of the
/// `cases` it plans, then more (up to ten times as many) while it lacks the coverage its last
/// assertion asks for, so that its coverage never depends on the seed's luck. Seed 66810
/// drew 1,333 queries with solutions in 4,000 where more than a third were asked: every
/// answer right, the gate red (12 October 2026). The NI fuzz test's fix, `a901e34`, did so
/// first.
pub(crate) fn draws_on(drawn: usize, cases: usize, covered: bool) -> bool {
    drawn < cases || (!covered && drawn < cases * 10)
}

/// Cases for a second oracle (benches/oracle/README.md): with `NRESE_ORACLE_DUMP=<dir>`, a
/// test writes `<dir>/<test>/d<N>/data.nq` per dataset and `q<M>.rq` with `q<M>.nrese` (a
/// line of the variables, then the native rows, one per line, terms separated by tabs;
/// `q<M>.ordered` if their order counts) per compared query, and `q<M>.nrese-canonical`, the
/// native rows on the dataset's canonical copy (so the oracle can tell a lexical form's
/// difference from another).
struct Dump {
    dir: Option<PathBuf>,
    /// The current dataset's canonical copy, loaded (only when dumping).
    canonical: std::cell::RefCell<Option<Engine>>,
}

impl Dump {
    fn new(test: &str) -> Self {
        Self {
            dir: std::env::var_os("NRESE_ORACLE_DUMP").map(|dir| PathBuf::from(dir).join(test)),
            canonical: std::cell::RefCell::default(),
        }
    }

    fn dir(&self, dataset: usize) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?.join(format!("d{dataset}"));
        std::fs::create_dir_all(&dir).unwrap();
        Some(dir)
    }

    /// Writes the dataset as NRESE loads it (`data.nq`) and with numbers in their canonical
    /// lexical forms (`data.canonical.nq`, for the oracle): NRESE's `STR` of `"07"^^xsd:integer`
    /// is `"7"`, a known deviation (benches/oracle/README.md) that would otherwise hide the
    /// unknown ones.
    fn dataset(&self, dataset: usize, quads: &[Quad]) {
        if let Some(dir) = self.dir(dataset) {
            let text: String = quads.iter().map(|q| format!("{q} .\n")).collect();
            std::fs::write(dir.join("data.nq"), text).unwrap();
            let canonical: Vec<Quad> = quads
                .iter()
                .map(|q| {
                    let object = match &q.object {
                        Term::Literal(l) => Term::Literal(canonical_number(l)),
                        other => other.clone(),
                    };
                    Quad::new(
                        q.subject.clone(),
                        q.predicate.clone(),
                        object,
                        q.graph_name.clone(),
                    )
                })
                .collect();
            let text: String = canonical.iter().map(|q| format!("{q} .\n")).collect();
            std::fs::write(dir.join("data.canonical.nq"), text).unwrap();
            let engine = Engine::new(EngineConfig::default()).unwrap();
            let mut tx = engine.transaction();
            for quad in &canonical {
                tx.insert(quad.as_ref());
            }
            tx.commit().unwrap();
            *self.canonical.borrow_mut() = Some(engine);
        }
    }

    /// `variables` gives the result's variables, `canonical` the native rows on a snapshot
    /// (of the canonical copy); both are evaluated only when dumping.
    #[expect(clippy::too_many_arguments)]
    fn query(
        &self,
        dataset: usize,
        query: usize,
        text: &str,
        ordered: bool,
        rows: &[String],
        variables: impl FnOnce() -> Vec<String>,
        canonical: impl FnOnce(&nrese_engine::Snapshot) -> Vec<String>,
    ) {
        if let Some(dir) = self.dir(dataset) {
            std::fs::write(dir.join(format!("q{query}.rq")), text).unwrap();
            let header = variables().join("\t");
            let lines: String = std::iter::once(&header)
                .chain(rows)
                .map(|r| format!("{r}\n"))
                .collect();
            std::fs::write(dir.join(format!("q{query}.nrese")), lines).unwrap();
            if let Some(engine) = &*self.canonical.borrow() {
                let canonical_rows = canonical(&engine.snapshot());
                let lines: String = std::iter::once(&header)
                    .chain(&canonical_rows)
                    .map(|r| format!("{r}\n"))
                    .collect();
                std::fs::write(dir.join(format!("q{query}.nrese-canonical")), lines).unwrap();
            }
            if ordered {
                std::fs::write(dir.join(format!("q{query}.ordered")), "").unwrap();
            }
        }
    }
}

pub(crate) fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

pub(crate) fn random_object(rng: &mut Rng) -> Term {
    match rng.below(12) {
        // Range pruning edge cases: dates with timezones next to the FILTER bounds, a
        // non-canonical integer (a dictionary typed literal), and integer-derived literals
        // (inline, by value) next to an ill-typed one (in the dictionary).
        9 => Literal::new_typed_literal(
            *rng.pick(&[
                "2001-01-01Z",
                "2000-12-31+14:00",
                "2001-01-02-14:00",
                "2000-01-01+05:30",
            ]),
            xsd::DATE,
        )
        .into(),
        10 => Literal::new_typed_literal(format!("0{}", rng.below(8)), xsd::INTEGER).into(),
        // One draw, as for the other cases, so the rest of the generated data stays put.
        11 => {
            let n = rng.below(40);
            let value = n / 5;
            match n % 5 {
                0 => Literal::new_typed_literal(value.to_string(), xsd::INT),
                1 => Literal::new_typed_literal(format!("-{}", 1 + value % 3), xsd::LONG),
                2 => Literal::new_typed_literal(value.to_string(), xsd::NON_NEGATIVE_INTEGER),
                3 => Literal::new_typed_literal(value.to_string(), xsd::UNSIGNED_BYTE),
                _ => Literal::new_typed_literal("300", xsd::BYTE),
            }
            .into()
        }
        0..=2 => ex(&format!("e{}", rng.below(6))).into(),
        3 => Literal::new_typed_literal(rng.below(8).to_string(), xsd::INTEGER).into(),
        4 => Literal::new_typed_literal(format!("{}.5", rng.below(5)), xsd::DECIMAL).into(),
        5 => Literal::new_typed_literal(format!("{}.25E0", rng.below(8)), xsd::DOUBLE).into(),
        6 => Literal::new_language_tagged_literal_unchecked(
            format!("s{}", rng.below(4)),
            *rng.pick(&["en", "de"]),
        )
        .into(),
        7 => Literal::new_simple_literal(format!("s{}", rng.below(4))).into(),
        _ => Literal::new_typed_literal(
            format!("200{}-01-0{}", rng.below(3), 1 + rng.below(3)),
            xsd::DATE,
        )
        .into(),
    }
}

pub(crate) fn random_dataset(rng: &mut Rng) -> Vec<Quad> {
    (0..10 + rng.below(50))
        .map(|_| {
            Quad::new(
                ex(&format!("e{}", rng.below(6))),
                ex(&format!("p{}", rng.below(4))),
                random_object(rng),
                GraphName::DefaultGraph,
            )
        })
        .collect()
}

const VARS: [&str; 4] = ["?a", "?b", "?c", "?d"];

fn term_or_var(rng: &mut Rng, object: bool) -> String {
    match rng.below(if object { 5 } else { 4 }) {
        0 | 1 => rng.pick(&VARS).to_string(),
        2 => format!("<{EX}e{}>", rng.below(7)), // e6 never occurs: unknown constant
        3 if object => rng.pick(&["3", "\"s1\"@en", "\"s2\"", "2.5"]).to_string(),
        _ => rng.pick(&VARS).to_string(),
    }
}

fn triple(rng: &mut Rng) -> String {
    let predicate = if rng.below(5) == 0 {
        rng.pick(&VARS).to_string()
    } else {
        format!("<{EX}p{}>", rng.below(4))
    };
    format!(
        "{} {} {} .",
        term_or_var(rng, false),
        predicate,
        term_or_var(rng, true)
    )
}

fn bgp(rng: &mut Rng) -> String {
    // Half of the patterns are connected and start from `?a <p> ?b`: each further triple
    // continues from a variable that is already bound, so the join has something to match
    // and the operators above it get rows to work on. The other half is unconstrained
    // (repeated variables, unknown constants, variable predicates) and mostly empty.
    if rng.below(2) == 0 {
        let mut triples = vec![format!("?a <{EX}p{}> ?b .", rng.below(4))];
        for _ in 0..rng.below(3) {
            let subject = *rng.pick(&["?a", "?b"]);
            let object = match rng.below(4) {
                0 => format!("<{EX}e{}>", rng.below(6)),
                _ => rng.pick(&["?c", "?d"]).to_string(),
            };
            triples.push(format!("{subject} <{EX}p{}> {object} .", rng.below(4)));
        }
        return triples.join(" ");
    }
    (0..1 + rng.below(3))
        .map(|_| triple(rng))
        .collect::<Vec<_>>()
        .join(" ")
}

fn filter(rng: &mut Rng) -> String {
    let v = rng.pick(&VARS);
    let w = rng.pick(&VARS);
    match rng.below(25) {
        19 => format!("FILTER(YEAR({v}) = 2001 || MONTH({w}) = 1)"),
        20 => format!("FILTER(ABS({v} - 3) < 2 || ROUND({w}) = 3)"),
        21 => format!("FILTER({v} * 2 > 5 && {v} / 2 != 1)"),
        22 => format!(
            "FILTER(CONCAT(STR({v}), \"x\") = \"s1x\" || STRAFTER(STR({w}), \"e\") = \"2\")"
        ),
        23 => format!("FILTER(-{v} <= -2 && CEIL({v}) >= FLOOR({v}))"),
        24 => format!(
            "FILTER(STRBEFORE({v}, \"1\") = \"s\" || STRLANG(STR({w}), \"en\") = \"s1\"@en)"
        ),
        17 => format!(
            "FILTER({v} >= \"2000-01-02\"^^<http://www.w3.org/2001/XMLSchema#date> && {v} < \"2001-01-02\"^^<http://www.w3.org/2001/XMLSchema#date>)"
        ),
        18 => format!("FILTER({v} > 1 && 5 >= {v} && {w} != 2)"),
        // The compiled (id-level) shapes, alone and combined:
        10 => format!("FILTER(CONTAINS({v}, \"1\") || STRSTARTS(STR({w}), \"http\"))"),
        11 => format!("FILTER(LANGMATCHES(LANG({v}), \"EN\") && !isBlank({w}))"),
        12 => format!("FILTER({v} = <{EX}e1> || {w} != <{EX}e9>)"),
        13 => format!("FILTER(3 < {v} && {v} <= 6)"),
        14 => format!("FILTER(STRENDS({v}, \"2\") || \"de\" = LANG({v}))"),
        15 => format!("FILTER(REGEX({v}, \"S\", \"i\"))"),
        16 => format!("FILTER({v} = 2 || sameTerm({w}, <{EX}e3>))"),
        0 => format!("FILTER({v} > 3)"),
        1 => format!("FILTER({v} <= 2.5 || {w} = <{EX}e1>)"),
        2 => format!("FILTER(isIRI({v}))"),
        3 => format!("FILTER(LANG({v}) = \"en\")"),
        4 => format!("FILTER(CONTAINS(STR({v}), \"1\"))"),
        5 => format!("FILTER({v} != {w})"),
        6 => format!("FILTER(!BOUND({v}) || isLiteral({v}))"),
        7 => format!("FILTER({v} >= \"2001-01-01\"^^<http://www.w3.org/2001/XMLSchema#date>)"),
        8 => format!("FILTER(REGEX(STR({v}), \"^s[12]\", \"i\"))"),
        _ => format!("FILTER({v} IN (1, \"s1\"@en, <{EX}e2>))"),
    }
}

/// Which property paths the random generators draw: the plain lists (the draws every
/// earlier seed made, unchanged), or with the mixed sequences of [`MIXED_PATHS`] too.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathShapes {
    Plain,
    Mixed,
}

/// Sequence paths that mix a plain and a complex step, in every position (one with several
/// inner nodes), a blank-node property list, and a blank-node label used across a path, a
/// `FILTER` or a `BIND`: as written (`S` and `O` their ends, `L` the label, `V` the BIND's
/// variable), and with their inner nodes named (`?K0` to `?K3`, and the label as a variable).
/// The parser splits the written form into triple patterns and paths that share a blank
/// node; the named form is the same patterns sharing a variable (SPARQL 1.1 §18.4: a
/// sequence is a join through a fresh variable).
pub(crate) const MIXED_PATHS: [(&str, &str); 12] = [
    ("S <P0>/<P3>? O .", "S <P0> ?K0 . ?K0 <P3>? O ."),
    ("S <P3>?/<P0> O .", "S <P3>? ?K0 . ?K0 <P0> O ."),
    (
        "S <P0>/<P3>*/<P1> O .",
        "S <P0> ?K0 . ?K0 <P3>* ?K1 . ?K1 <P1> O .",
    ),
    (
        "S <P0>/(<P3>?|<P1>) O .",
        "S <P0> ?K0 . ?K0 (<P3>?|<P1>) O .",
    ),
    ("S ^(<P0>/<P3>*) O .", "O <P0> ?K0 . ?K0 <P3>* S ."),
    ("S <P0>/<P1>+ O .", "S <P0> ?K0 . ?K0 <P1>+ O ."),
    ("S <P0>/!<P1> O .", "S <P0> ?K0 . ?K0 !<P1> O ."),
    ("S <P0> [ <P3>? O ] .", "S <P0> ?K0 . ?K0 <P3>? O ."),
    (
        "S <P0>/<P3>?/<P1>/<P2>?/<P0> O .",
        "S <P0> ?K0 . ?K0 <P3>? ?K1 . ?K1 <P1> ?K2 . ?K2 <P2>? ?K3 . ?K3 <P0> O .",
    ),
    ("S <P0> L . L <P3>? O .", "S <P0> L . L <P3>? O ."),
    (
        "S <P0> L . FILTER(true) L <P1> O .",
        "S <P0> L . FILTER(true) L <P1> O .",
    ),
    (
        "S <P0> L . BIND(1 AS V ) L <P1> O .",
        "S <P0> L . BIND(1 AS V ) L <P1> O .",
    ),
];

/// The tokens of a [`MIXED_PATHS`] template, with the predicates written out.
fn template_tokens(template: &str) -> Vec<String> {
    template
        .split_whitespace()
        .map(|t| t.replace("<P", &format!("<{EX}p")))
        .collect()
}

/// A [`MIXED_PATHS`] shape (its index) from `subject` to `end`, as written; label and
/// variable numbered `n` (`_:t<n>`, `?v<n>`).
fn mixed_path(shape: usize, subject: &str, end: &str, n: u64) -> String {
    template_tokens(MIXED_PATHS[shape].0)
        .into_iter()
        .map(|t| match t.as_str() {
            "S" => subject.to_owned(),
            "O" => end.to_owned(),
            "L" => format!("_:t{n}"),
            "V" => format!("?v{n}"),
            _ => t,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` with every [`MIXED_PATHS`] occurrence in its named form (fresh `?k<n>` for the
/// inner nodes, `?k_<label>` for a label), and the shapes found, in order; `None` if it has
/// none.
pub(crate) fn named_keys(text: &str) -> Option<(String, Vec<usize>)> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let templates: Vec<(Vec<String>, Vec<String>)> = MIXED_PATHS
        .iter()
        .map(|(written, named)| (template_tokens(written), template_tokens(named)))
        .collect();
    let (mut out, mut shapes, mut fresh) = (Vec::new(), Vec::new(), 0);
    let mut at = 0;
    'tokens: while at < tokens.len() {
        for (shape, (written, named)) in templates.iter().enumerate() {
            let Some(window) = tokens.get(at..at + written.len()) else {
                continue;
            };
            // The template's ends, label and variable; each the same token wherever it
            // occurs, the label a blank node and the variable a variable.
            let mut captured: Vec<(&str, &str)> = Vec::new();
            let matches = written.iter().zip(window).all(|(t, &w)| match t.as_str() {
                capture @ ("S" | "O" | "L" | "V") => {
                    let kind_fits = match capture {
                        "L" => w.starts_with("_:"),
                        "V" => w.starts_with('?'),
                        _ => true,
                    };
                    match captured.iter().find(|(c, _)| *c == capture) {
                        Some((_, seen)) => *seen == w,
                        None => {
                            captured.push((capture, w));
                            kind_fits
                        }
                    }
                }
                _ => t == w,
            });
            if !matches {
                continue;
            }
            let get = |name: &str| captured.iter().find(|(c, _)| *c == name).unwrap().1;
            for t in named {
                out.push(match t.as_str() {
                    "S" | "O" | "V" => get(t).to_owned(),
                    "L" => format!("?k_{}", &get("L")[2..]),
                    key if key.starts_with("?K") => {
                        format!("?k{}", fresh + key[2..].parse::<usize>().unwrap())
                    }
                    _ => t.clone(),
                });
            }
            fresh += 4;
            shapes.push(shape);
            at += written.len();
            continue 'tokens;
        }
        out.push(tokens[at].to_owned());
        at += 1;
    }
    (!shapes.is_empty()).then(|| (out.join(" "), shapes))
}

/// A [`MIXED_PATHS`] shape with random ends beside another input (or none), in either
/// order: a union, OPTIONAL, VALUES (on a neighbour's variable or on the path's end),
/// `GRAPH ?gr`, `GRAPH <g0>` or a subquery. Returns the part, the shape and the input's
/// name.
fn mixed_part(rng: &mut Rng) -> (String, usize, &'static str) {
    let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
    let shape = rng.below(MIXED_PATHS.len() as u64) as usize;
    let n = rng.below(1_000_000);
    let subject = match rng.below(4) {
        0 => "?a".to_owned(),
        1 => "?b".to_owned(),
        2 => "?z".to_owned(),
        _ => format!("<{EX}e{}>", rng.below(7)),
    };
    let end = match rng.below(3) {
        0 => "?c".to_owned(),
        1 => "?d".to_owned(),
        _ => format!("<{EX}e{}>", rng.below(7)),
    };
    let path = mixed_path(shape, &subject, &end, n);
    let (name, neighbour) = match rng.below(9) {
        0 => (
            "union",
            format!("{{ ?a {} ?b }} UNION {{ ?a {} ?c }}", p(rng), p(rng)),
        ),
        1 => ("optional", format!("OPTIONAL {{ ?a {} ?c }}", p(rng))),
        2 => (
            "values",
            format!(
                "VALUES ?a {{ <{EX}e{}> <{EX}e{}> <{EX}e6> }}",
                rng.below(6),
                rng.below(6)
            ),
        ),
        3 => (
            "values-on-end",
            format!(
                "VALUES ?c {{ <{EX}e{}> <{EX}e{}> }}",
                rng.below(6),
                rng.below(6)
            ),
        ),
        4 => (
            "graph-variable",
            format!("GRAPH ?gr {{ ?a {} ?b }}", p(rng)),
        ),
        5 => (
            "graph-named",
            format!("GRAPH <{EX}g0> {{ ?a {} ?c }}", p(rng)),
        ),
        6 => (
            "subquery",
            format!("{{ SELECT ?a WHERE {{ ?a {} ?b }} }}", p(rng)),
        ),
        _ => return (path, shape, "none"),
    };
    let part = match rng.below(2) {
        0 => format!("{neighbour} {path}"),
        _ => format!("{path} {neighbour}"),
    };
    (part, shape, name)
}

fn group_pattern(rng: &mut Rng, depth: u32) -> String {
    group_pattern_in(rng, depth, PathShapes::Plain)
}

fn group_pattern_in(rng: &mut Rng, depth: u32, shapes: PathShapes) -> String {
    let mut parts = vec![bgp(rng)];
    for _ in 0..rng.below(3) {
        let part = match rng.below(if depth > 1 { 3 } else { 10 }) {
            // With the mixed shapes, half the paths are one of them beside a union,
            // OPTIONAL or VALUES input: a further draw, so the plain draws stay as they were.
            8 | 9 if shapes == PathShapes::Mixed && rng.below(2) == 0 => mixed_part(rng).0,
            8 | 9 => {
                // A property path, ends variables or constants (e6 is unknown to the store).
                let path = rng.pick(&[
                    "<P0>*",
                    "<P1>+",
                    "(<P0>|<P1>)+",
                    "^<P2>/<P0>",
                    "!(<P0>|<P1>)",
                    "<P3>?",
                    "(<P0>/<P1>)*",
                    "<P2>/<P2>",
                    "(^<P1>)*",
                    "<P0>|<P3>",
                ]);
                let end = |rng: &mut Rng| match rng.below(3) {
                    0 => format!("<{EX}e{}>", rng.below(7)),
                    _ => rng.pick(&VARS).to_string(),
                };
                // A path that matches with length zero may start anywhere: a constant,
                // `?z`, or a variable other patterns bind, to a literal too (SPARQL lets
                // a zero-length path start at any term of the graph).
                let subject = if path.ends_with('*') || path.ends_with('?') {
                    match rng.below(4) {
                        0 => format!("<{EX}e{}>", rng.below(7)),
                        1 => rng.pick(&VARS).to_string(),
                        _ => "?z".to_owned(),
                    }
                } else {
                    end(rng)
                };
                let path = path.replace("<P", &format!("<{EX}p"));
                format!("{subject} {path} {} .", end(rng))
            }
            7 => {
                let v = rng.pick(&VARS);
                let expression = rng.pick(&[
                    "VAR + 1",
                    "VAR * 1.5",
                    "VAR / 4",
                    "YEAR(VAR)",
                    "CONCAT(STR(VAR), \"-\")",
                    "STRDT(STR(VAR), <http://www.w3.org/2001/XMLSchema#integer>)",
                    "FLOOR(VAR)",
                ]);
                format!(
                    "BIND({} AS ?e{})",
                    expression.replace("VAR", v),
                    rng.below(1_000_000)
                )
            }
            0 | 1 => filter(rng),
            2 => bgp(rng),
            3 => format!(
                "OPTIONAL {{ {} }}",
                group_pattern_in(rng, depth + 1, shapes)
            ),
            4 => format!(
                "{{ {} }} UNION {{ {} }}",
                group_pattern_in(rng, depth + 1, shapes),
                group_pattern_in(rng, depth + 1, shapes)
            ),
            5 => format!("MINUS {{ {} }}", bgp(rng)),
            _ => format!(
                "FILTER {}EXISTS {{ {} }}",
                if rng.below(2) == 0 { "NOT " } else { "" },
                bgp(rng)
            ),
        };
        parts.push(part);
    }
    parts.join(" ")
}

pub(crate) fn random_query(rng: &mut Rng) -> (String, bool) {
    random_query_in(rng, PathShapes::Plain)
}

/// [`random_query`] over a pattern of [`group_pattern_in`] with `shapes`.
pub(crate) fn random_query_in(rng: &mut Rng, shapes: PathShapes) -> (String, bool) {
    let pattern = group_pattern_in(rng, 0, shapes);
    if rng.below(8) == 0 {
        // LIMIT over one filtered pattern (the streamed scan); see `limited` below.
        return (
            format!(
                "SELECT * WHERE {{ {} {} }} LIMIT {}",
                triple(rng),
                filter(rng),
                1 + rng.below(4)
            ),
            false,
        );
    }
    match rng.below(4) {
        0 => {
            let key = rng.pick(&VARS);
            let arg = rng.pick(&VARS);
            let aggregate = rng.pick(&[
                "COUNT(*)",
                "COUNT(DISTINCT *)",
                "COUNT(ARG)",
                "SUM(ARG)",
                "AVG(ARG)",
                "MIN(ARG)",
                "MAX(ARG)",
                "COUNT(DISTINCT ARG)",
            ]);
            let aggregate = aggregate.replace("ARG", arg);
            (
                format!("SELECT {key} (({aggregate}) AS ?x) WHERE {{ {pattern} }} GROUP BY {key}"),
                false,
            )
        }
        1 => {
            // ORDER BY every projected variable: a deterministic sequence even with LIMIT.
            let limit = 1 + rng.below(5);
            // One key over the only projected variable (the top-k ranking).
            if rng.below(2) == 0 {
                let direction = rng.pick(&["ASC", "DESC"]);
                return (
                    format!(
                        "SELECT ?a WHERE {{ {pattern} }} ORDER BY {direction}(?a) LIMIT {limit}"
                    ),
                    true,
                );
            }
            (
                format!("SELECT ?a ?b WHERE {{ {pattern} }} ORDER BY DESC(?a) ?b LIMIT {limit}"),
                true,
            )
        }
        2 if rng.below(2) == 0 => (
            format!("SELECT DISTINCT ?a ?c WHERE {{ {pattern} }}"),
            false,
        ),
        // DISTINCT with ORDER BY over every projected variable: a deterministic sequence.
        2 => (
            format!("SELECT DISTINCT ?a ?c WHERE {{ {pattern} }} ORDER BY ?c DESC(?a)"),
            true,
        ),
        _ => (format!("SELECT * WHERE {{ {pattern} }}"), false),
    }
}

/// A numeric literal in the lexical form NRESE's `STR` gives it; other literals unchanged.
fn canonical_number(literal: &Literal) -> Literal {
    use nrese_xsd::{Decimal, Double, Float, Integer};
    use std::str::FromStr;
    let value = literal.value();
    let text = match literal
        .datatype()
        .as_str()
        .strip_prefix("http://www.w3.org/2001/XMLSchema#")
    {
        Some("integer" | "int" | "long" | "short" | "byte") => {
            Integer::from_str(value).ok().map(|v| v.to_string())
        }
        Some("decimal") => Decimal::from_str(value).ok().map(|v| v.to_string()),
        Some("double") => Double::from_str(value).ok().map(|v| v.to_string()),
        Some("float") => Float::from_str(value).ok().map(|v| v.to_string()),
        _ => None,
    };
    match text {
        Some(text) => literal.with_value(text),
        None => literal.clone(),
    }
}

/// The columns of every `(SAMPLE(…) AS ?v)` in a result with `variables`: each picks any
/// value of its group, independently of the others (seed 1814 of the fuzz campaign: two
/// `SAMPLE(?d)` of one group, the second compared, `<e3>` and `"-1"` both in it).
fn sample_columns(text: &str, variables: &[String]) -> Vec<usize> {
    text.match_indices("(SAMPLE(")
        .filter_map(|(at, _)| {
            let after = &text[at..];
            let alias = after[after.find(" AS ?")? + 5..]
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .next()?;
            variables.iter().position(|v| v == alias)
        })
        .collect()
}

/// Rows with the parts of every simple literal that holds `separator` sorted (as
/// `GROUP_CONCAT` gives them in an open order), the rows sorted.
fn concatenations_sorted(rows: &[String], separator: char) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|row| {
            row.split('\t')
                .map(
                    |cell| match cell.strip_prefix('"').and_then(|t| t.split_once('"')) {
                        Some((value, rest)) if value.contains(separator) => {
                            let mut parts: Vec<&str> = value.split(separator).collect();
                            parts.sort_unstable();
                            let joined = parts.join(&separator.to_string());
                            format!("\"{joined}\"{rest}")
                        }
                        _ => cell.to_owned(),
                    },
                )
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect();
    out.sort();
    out
}

/// Rows of tab-separated cells without cell `column`, sorted.
/// Every `SAMPLE` column is left out of a comparison, not only the first: the queries of
/// fuzz seeds 1814 and 1908, two `SAMPLE(?d)` of one group, the second compared.
#[test]
fn every_sample_column_is_left_out() {
    let variables = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let seed_1814 = "SELECT ?b (SAMPLE(?d) AS ?x0) (SAMPLE(?d) AS ?x1) (MAX(STR(?e)) AS ?x2) WHERE { ?a <http://example.com/p0> ?b } GROUP BY ?b";
    assert_eq!(
        sample_columns(seed_1814, &variables(&["b", "x0", "x1", "x2"])),
        [1, 2]
    );
    let seed_1908 = "SELECT ?b (SAMPLE(?d) AS ?x0) (SAMPLE(?d) AS ?x1) WHERE { ?a <http://example.com/p1> ?b } GROUP BY ?b";
    let rows = ["<e2>\t\"300\"\t<e1>".to_owned()];
    let columns = sample_columns(seed_1908, &variables(&["b", "x0", "x1"]));
    assert_eq!(without_columns(&rows, &columns), ["<e2>"]);
}

fn without_columns(rows: &[String], columns: &[usize]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|row| {
            row.split('\t')
                .enumerate()
                .filter(|(i, _)| !columns.contains(i))
                .map(|(_, cell)| cell)
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect();
    out.sort();
    out
}

/// The variables of a query's result (`ASK` for an ASK), as a dump's header: a SELECT's
/// projection, read from the query, which evaluates nothing (the native evaluation
/// projects in that order). A SELECT without one is evaluated within [`BUDGET_MIB`].
fn variables(snapshot: &nrese_engine::Snapshot, query: &nrese_sparql_syntax::Query) -> Vec<String> {
    use nrese_sparql_syntax::algebra::GraphPattern;
    let nrese_sparql_syntax::Query::Select { pattern, .. } = query else {
        return vec!["ASK".to_owned()];
    };
    let mut pattern: &GraphPattern = pattern;
    loop {
        match pattern {
            GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::OrderBy { inner, .. } => pattern = inner.as_ref(),
            GraphPattern::Project { variables, .. } => {
                return variables.iter().map(|v| v.as_str().to_owned()).collect();
            }
            _ => break,
        }
    }
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(BUDGET_MIB << 20), None),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    match evaluate_query(snapshot, query, &options).unwrap() {
        QueryResults::Solutions(solutions) => solutions
            .variables()
            .iter()
            .map(|v| v.as_str().to_owned())
            .collect(),
        _ => vec!["ASK".to_owned()],
    }
}

/// The rows of a SELECT, as strings; an ASK is one row, `true` or `false`.
fn rows(results: QueryResults<'_>, ordered: bool) -> Vec<String> {
    rows_with(results, ordered, false)
}

/// [`rows`], with integer literals by value where SPARQL leaves open which of equal values
/// comes out: `ORDER BY` puts `"02"` and `"2"` in either order (and a `LIMIT` may cut
/// between them), and `MIN`/`MAX` may give either as the extreme (`open` for those).
pub(crate) fn rows_up_to_equal_values(
    results: QueryResults<'_>,
    ordered: bool,
    open: bool,
) -> Vec<String> {
    rows_with(results, ordered, ordered || open)
}

/// [`rows`] and [`rows_up_to_equal_values`] (unordered) of one evaluation.
fn rows_both_ways(results: QueryResults<'_>, open: bool) -> (Vec<String>, Vec<String>) {
    let QueryResults::Solutions(solutions) = results else {
        let rows = rows_with(results, false, false);
        return (rows.clone(), rows);
    };
    let variables: Vec<_> = solutions.variables().to_vec();
    let cells: Vec<Vec<Option<Term>>> = solutions
        .map(|solution| {
            let solution = solution.expect("no evaluation error");
            variables.iter().map(|v| solution.get(v).cloned()).collect()
        })
        .collect();
    let format = |by_values: bool| {
        let mut out: Vec<String> = cells
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| {
                        cell.as_ref().map_or("UNDEF".to_owned(), |t| {
                            if by_values { by_value(t) } else { t.clone() }.to_string()
                        })
                    })
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect();
        out.sort();
        out
    };
    (format(false), format(open))
}

fn rows_with(results: QueryResults<'_>, ordered: bool, by_values: bool) -> Vec<String> {
    try_rows_with(results, ordered, by_values).expect("no evaluation error")
}

/// [`rows_with`], or the first solution's error.
fn try_rows_with(
    results: QueryResults<'_>,
    ordered: bool,
    by_values: bool,
) -> Result<Vec<String>, QueryEvaluationError> {
    let solutions = match results {
        QueryResults::Solutions(solutions) => solutions,
        QueryResults::Boolean(answer) => return Ok(vec![answer.to_string()]),
        QueryResults::Graph(_) => panic!("SELECT and ASK give no graph"),
    };
    let variables: Vec<_> = solutions.variables().to_vec();
    let mut out: Vec<String> = solutions
        .map(|solution| {
            let solution = solution?;
            Ok(variables
                .iter()
                .map(|v| {
                    solution.get(v).map_or("UNDEF".to_owned(), |t| {
                        if by_values { by_value(t) } else { t.clone() }.to_string()
                    })
                })
                .collect::<Vec<_>>()
                .join("\t"))
        })
        .collect::<Result<_, QueryEvaluationError>>()?;
    if !ordered {
        out.sort();
    }
    Ok(out)
}

/// An integer literal (of `xsd:integer` or a datatype derived from it) as its value's
/// canonical `xsd:integer`; other terms unchanged.
fn by_value(term: &Term) -> Term {
    const INTEGERS: [&str; 13] = [
        "http://www.w3.org/2001/XMLSchema#integer",
        "http://www.w3.org/2001/XMLSchema#int",
        "http://www.w3.org/2001/XMLSchema#long",
        "http://www.w3.org/2001/XMLSchema#short",
        "http://www.w3.org/2001/XMLSchema#byte",
        "http://www.w3.org/2001/XMLSchema#nonNegativeInteger",
        "http://www.w3.org/2001/XMLSchema#nonPositiveInteger",
        "http://www.w3.org/2001/XMLSchema#negativeInteger",
        "http://www.w3.org/2001/XMLSchema#positiveInteger",
        "http://www.w3.org/2001/XMLSchema#unsignedLong",
        "http://www.w3.org/2001/XMLSchema#unsignedInt",
        "http://www.w3.org/2001/XMLSchema#unsignedShort",
        "http://www.w3.org/2001/XMLSchema#unsignedByte",
    ];
    match term {
        Term::Literal(l) if INTEGERS.contains(&l.datatype().as_str()) => {
            match l.value().parse::<i64>() {
                Ok(v) => Literal::new_typed_literal(v.to_string(), xsd::INTEGER).into(),
                Err(_) => term.clone(),
            }
        }
        _ => term.clone(),
    }
}

/// [`by_value`] for a cell of [`rows`] (an integer literal in N-Triples syntax).
fn cell_by_value(cell: &str) -> String {
    let Some((lexical, datatype)) = cell
        .strip_prefix('"')
        .and_then(|rest| rest.split_once("\"^^<"))
    else {
        return cell.to_owned();
    };
    let datatype = datatype.trim_end_matches('>');
    by_value(
        &Literal::new_typed_literal(
            lexical,
            nrese_rdf::Datatype::new(NamedNode::new_unchecked(datatype)).unwrap(),
        )
        .into(),
    )
    .to_string()
}

/// Whether a query's results hold a `MIN` or `MAX`, whose extreme may be any of equal values.
pub(crate) fn has_extremes(text: &str) -> bool {
    text.contains("MIN(") || text.contains("MAX(")
}

/// The LIMIT of a generated `SELECT * … LIMIT n` query without ORDER BY.
pub(crate) fn limited(text: &str) -> Option<usize> {
    (!text.contains("ORDER BY"))
        .then(|| text.rsplit_once(" LIMIT ")?.1.parse().ok())
        .flatten()
}

/// The logical plan of `query`'s pattern lowers to that pattern again (step 1 of the query
/// plan: until a rewrite changes it, the plan is the algebra).
fn plan_round_trips(query: &nrese_sparql_syntax::Query) {
    use nrese_sparql_syntax::Query;
    let (Query::Select { pattern, .. }
    | Query::Construct { pattern, .. }
    | Query::Describe { pattern, .. }
    | Query::Ask { pattern, .. }) = query;
    assert_eq!(&nrese_sparql::plan::Plan::of(pattern).lower(), pattern);
}

#[test]
fn seeded_native_results_equal_the_reference_on_random_queries() {
    let mut rng = Rng::seeded(20_260_927);
    let (mut checked, mut fallbacks) = (0, Vec::new());
    let mut with_solutions = 0;
    let dump = Dump::new("random");
    let covered = |checked: usize, with_solutions: usize, fallbacks: usize| {
        with_solutions * 6 > checked && fallbacks * 20 < checked
    };
    for dataset_case in 0.. {
        if !draws_on(
            dataset_case,
            150,
            covered(checked, with_solutions, fallbacks.len()),
        ) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let quads = random_dataset(&mut rng);
        dump.dataset(dataset_case, &quads);
        for quad in quads {
            if quad.graph_name.is_default_graph() && rng.below(3) == 0 {
                let triple = EncodedTriple::new(
                    tx.intern(quad.subject.as_ref().into()),
                    tx.intern(quad.predicate.as_ref().into()),
                    tx.intern(quad.object.as_ref()),
                );
                tx.insert_inferred(triple);
            } else {
                tx.insert(quad.as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..50 {
            let model = *rng.pick(&[
                ReadModel::Materialised,
                ReadModel::Asserted,
                ReadModel::Inferred,
            ]);
            let native_options = QueryOptions {
                read_model: model,
                ..QueryOptions::default()
            };
            let oracle = QueryOptions {
                read_model: model,
                ..QueryOptions::default()
            };
            let (text, ordered) = random_query(&mut rng);
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            if !runs_natively(&query) {
                fallbacks.push(text);
                continue;
            }
            plan_round_trips(&query);
            // Every query that runs has a plan with estimates.
            plan_query(&snapshot, &query, &native_options)
                .unwrap_or_else(|e| panic!("plan of {text}: {e}"));
            let native = rows_up_to_equal_values(
                evaluate_query(&snapshot, &query, &native_options).unwrap(),
                ordered,
                has_extremes(&text),
            );
            if let Some(limit) = limited(&text) {
                // LIMIT without ORDER BY may return any `limit` solutions: the native rows
                // must be that many, and all of them solutions of the unlimited query.
                let unlimited = text[..text.rfind(" LIMIT ").unwrap()].to_owned();
                let query = SparqlParser::new().parse_query(&unlimited).unwrap();
                let mut all = rows_up_to_equal_values(
                    reference(&snapshot, &query, &oracle).unwrap(),
                    false,
                    has_extremes(&text),
                );
                assert_eq!(native.len(), all.len().min(limit), "{text}");
                for row in &native {
                    let position = all.iter().position(|r| r == row);
                    assert!(position.is_some(), "{row} is not a solution: {text}");
                    all.remove(position.unwrap());
                }
                checked += 1;
                continue;
            }
            let expected = rows_up_to_equal_values(
                reference(&snapshot, &query, &oracle).unwrap(),
                ordered,
                has_extremes(&text),
            );
            assert_eq!(
                native, expected,
                "dataset {dataset_case}, query {query_case}, {model:?}: {text}"
            );
            if model == ReadModel::Materialised {
                dump.query(
                    dataset_case,
                    query_case,
                    &text,
                    ordered,
                    &native,
                    || variables(&snapshot, &query),
                    |canonical| {
                        rows_up_to_equal_values(
                            evaluate_query(canonical, &query, &native_options).unwrap(),
                            ordered,
                            has_extremes(&text),
                        )
                    },
                );
            }
            checked += 1;
            with_solutions += usize::from(!expected.is_empty());
        }
    }
    // Agreement on empty results proves little: a fair share of the queries must have
    // solutions. It is a fifth (a tenth before the generator got its connected patterns);
    // the tests with their own generators below reach a quarter to three quarters. And the
    // generator's shapes must be almost all native (the executor refuses the rest).
    assert!(
        covered(checked, with_solutions, fallbacks.len()),
        "{checked} checked, {with_solutions} with solutions, {} not native, e.g. {:#?}",
        fallbacks.len(),
        &fallbacks[..fallbacks.len().min(3)]
    );
}

/// A group for the filter pushdown test: `?a <p0> ?b`, then parts that bind `?c` and `?d`
/// in some solutions, in all, or not at all (OPTIONAL, a path, UNION, MINUS, BIND,
/// subqueries), then filters over the four variables. Unlike [`group_pattern`], the parts
/// share variables in ways that match, so most queries have solutions to filter. `?f` is
/// what a BIND binds.
fn filtered_group(rng: &mut Rng) -> String {
    let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
    let mut parts = vec![format!("?a <{EX}p0> ?b .")];
    let mut bind = false;
    for _ in 0..1 + rng.below(3) {
        let (from, to) = (*rng.pick(&["?a", "?b"]), *rng.pick(&["?c", "?d"]));
        let (p1, p2) = (p(rng), p(rng));
        // BIND needs a variable the group hasn't used: `?f`, once.
        let choice = match rng.below(13) {
            7 | 8 if bind => 0,
            choice => choice,
        };
        bind |= matches!(choice, 7 | 8);
        parts.push(match choice {
            0 => format!("OPTIONAL {{ {from} {p1} {to} }}"),
            1 => format!("OPTIONAL {{ {from} {p1} {to} FILTER(isIRI({to})) }}"),
            // A zero-length path from `?a` (an IRI) and from `?b` (a literal too): the
            // filter compares values (`"04"^^xsd:integer` = `"4"^^xsd:int`).
            2 => format!("OPTIONAL {{ {from} {p1} {to} . ?a {p2}* ?e FILTER({to} != ?b) }}"),
            12 => format!("OPTIONAL {{ {from} {p1} {to} . ?b {p2}* ?e FILTER({to} != ?e) }}"),
            3 => format!("{from} {p1}+ {to} ."),
            4 => format!("{from} ({p1}|{p2}) {to} ."),
            5 => format!("{{ {from} {p1} ?c }} UNION {{ {from} {p2} ?d }}"),
            6 => format!("MINUS {{ {from} {p1} {to} }}"),
            7 => format!("BIND(STR({from}) AS ?f)"),
            // Fails, and leaves its variable unbound, for everything but numbers.
            8 => match rng.below(3) {
                0 => "BIND(?b + 1 AS ?f)".to_owned(),
                // An IRI the store knows or one it doesn't, or a tagged string.
                1 => format!(
                    "BIND(IRI(CONCAT(STR({from}), \"{}\")) AS ?f)",
                    rng.pick(&["", "x"])
                ),
                _ => format!("BIND(STRLANG(STR({from}), \"en\") AS ?f)"),
            },
            9 => format!("{{ SELECT ?a {to} WHERE {{ ?a {p1} {to} . ?a {p2} ?b }} }}"),
            10 => format!(
                "{{ SELECT DISTINCT ?a {to} WHERE {{ ?a {p1} {to} }} ORDER BY DESC(?a) {to} LIMIT {} }}",
                1 + rng.below(8)
            ),
            _ => format!("{{ SELECT ?a (COUNT(*) AS {to}) WHERE {{ ?a {p1} ?b }} GROUP BY ?a }}"),
        });
    }
    for _ in 0..1 + rng.below(2) {
        let variables = ["?a", "?b", "?c", "?d", "?f"];
        let (v, w) = (*rng.pick(&variables), *rng.pick(&variables));
        parts.push(match rng.below(18) {
            // The compiled (id-level) shapes, which must leave computed values (`?f`) to
            // the general evaluator:
            10 => format!("FILTER(CONTAINS(STR({v}), \"e1\") || isBlank({w}))"),
            11 => format!("FILTER(STRSTARTS({v}, \"http\") || STRENDS(STR({w}), \"2\"))"),
            12 => format!("FILTER(REGEX(STR({v}), \"E[0-3]\", \"i\"))"),
            13 => format!("FILTER(LANG({v}) = \"en\" || LANGMATCHES(LANG({w}), \"DE\"))"),
            14 => format!("FILTER({v} = <{EX}e2> || {w} = <{EX}e2x>)"),
            15 => format!("FILTER({v} >= 2 && {v} < 6)"),
            16 => format!("FILTER(isLiteral({v}) && !isIRI({w}))"),
            17 => format!("FILTER(LANG({v}) = \"\")"),
            0 => format!("FILTER(isIRI({v}))"),
            1 => format!("FILTER(!BOUND({v}))"),
            2 => format!("FILTER(BOUND({v}) && {v} != {w})"),
            3 => format!("FILTER({v} != <{EX}e1>)"),
            4 => format!("FILTER(!BOUND({v}) || isLiteral({v}))"),
            5 => format!("FILTER(STR({v}) > \"http://example.com/e1\" && isIRI({w}))"),
            6 => format!("FILTER({v} > 2)"),
            7 => format!("FILTER(COALESCE({v}, 0) != 1)"),
            8 => format!("FILTER({v} = {w} || isLiteral({w}))"),
            _ => format!("FILTER(sameTerm({v}, {w}) || {v} != {w})"),
        });
    }
    parts.join(" ")
}

/// Filter pushdown (`native/pushdown.rs`): filters written at the end of a group give
/// the reference evaluator's results wherever the executor moves them: below joins, OPTIONALs, UNIONs,
/// MINUS and BINDs, and into subqueries. Each rule of the pushdown was mutation-checked
/// against this test.
#[test]
fn seeded_pushed_filters_equal_the_reference() {
    let mut rng = Rng::seeded(20_260_930);
    let (mut checked, mut with_solutions, mut fallbacks) = (0, 0, 0);
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    let dump = Dump::new("pushed-filters");
    let covered = |checked: usize, with_solutions: usize, fallbacks: usize| {
        fallbacks * 5 < checked && with_solutions * 5 > checked
    };
    for dataset_case in 0.. {
        if !draws_on(
            dataset_case,
            60,
            covered(checked, with_solutions, fallbacks),
        ) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let quads = random_dataset(&mut rng);
        dump.dataset(dataset_case, &quads);
        for quad in quads {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..60 {
            let text = format!("SELECT * WHERE {{ {} }}", filtered_group(&mut rng));
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            if !runs_natively(&query) {
                fallbacks += 1;
                continue;
            }
            plan_round_trips(&query);
            plan_query(&snapshot, &query, &QueryOptions::default())
                .unwrap_or_else(|e| panic!("plan of {text}: {e}"));
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            // A LIMIT in a subquery may cut between equal values ORDER BY leaves in either
            // order: compared by value there (`assert_same_rows`).
            assert_same_rows(
                &native,
                &expected,
                &format!("dataset {dataset_case}, query {query_case}: {text}"),
            );
            dump.query(
                dataset_case,
                query_case,
                &text,
                false,
                &native,
                || variables(&snapshot, &query),
                |canonical| {
                    rows(
                        evaluate_query(canonical, &query, &QueryOptions::default()).unwrap(),
                        false,
                    )
                },
            );
            checked += 1;
            with_solutions += usize::from(!expected.is_empty());
        }
    }
    // A filter that drops everything proves little: enough queries must keep solutions.
    assert!(
        covered(checked, with_solutions, fallbacks),
        "{checked} checked, {with_solutions} with solutions, {fallbacks} not native"
    );
}

/// The rows of two evaluations, or a panic that shows the rows only one of them has. For a
/// query (in `context`) with `MIN`, `MAX` or `ORDER BY`, integer literals may differ where
/// they are equal values: which of them comes out, or first, is open (see
/// [`rows_up_to_equal_values`]).
fn assert_same_rows(native: &[String], expected: &[String], context: &str) {
    if rows_agree(native, expected, context) {
        return;
    }
    let only = |rows: &[String], other: &[String]| -> Vec<String> {
        let mut other = other.to_vec();
        rows.iter()
            .filter(|row| match other.iter().position(|r| r == *row) {
                Some(at) => {
                    other.swap_remove(at);
                    false
                }
                None => true,
            })
            .take(5)
            .cloned()
            .collect()
    };
    panic!(
        "{context}
{} native and {} reference rows
only native: {:#?}
only reference: {:#?}",
        native.len(),
        expected.len(),
        only(native, expected),
        only(expected, native)
    );
}

/// Whether two evaluations' rows agree: equal, or (when `context`, the query, has `MIN`,
/// `MAX` or `ORDER BY`) equal with integers by value, as a multiset.
fn rows_agree(native: &[String], expected: &[String], context: &str) -> bool {
    if native == expected {
        return true;
    }
    if has_extremes(context) || context.contains("ORDER BY") {
        let by_values = |rows: &[String]| -> Vec<String> {
            let mut out: Vec<String> = rows
                .iter()
                .map(|row| {
                    row.split('\t')
                        .map(cell_by_value)
                        .collect::<Vec<_>>()
                        .join("\t")
                })
                .collect();
            out.sort();
            out
        };
        return by_values(native) == by_values(expected);
    }
    false
}

/// A property path joined to a pattern that binds one of its ends is followed from those
/// values only (`Context::path_from`): the same rows, with their multiplicities, as the
/// open path joined afterwards. Every path form, from either end, both ends, the same
/// variable at both ends, under OPTIONAL, with a filter of its own, from values the store
/// doesn't know, and over the merge of all graphs. Mutation-checked.
#[test]
fn seeded_paths_from_bound_values_equal_the_reference() {
    const PATHS: [&str; 14] = [
        "<P0>*",
        "<P1>+",
        "(<P0>|<P1>)+",
        "^<P2>/<P0>",
        "!(<P0>|<P1>)",
        "<P3>?",
        "(<P0>/<P1>)*",
        "<P2>/<P2>",
        "(^<P1>)*",
        "<P0>|<P3>",
        "(<P0>|^<P0>)*",
        "^<P1>",
        "<P0>/<P1>/^<P0>",
        "(<P2>|<P2>)/<P0>?",
    ];
    let mut rng = Rng::seeded(20_261_001);
    let (mut checked, mut with_solutions) = (0, 0);
    let covered = |checked: usize, with_solutions: usize| with_solutions * 2 > checked;
    for dataset_case in 0.. {
        if !draws_on(dataset_case, 50, covered(checked, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let quads = random_dataset(&mut rng);
        // Half of the cases spread the statements over graphs and read their merge.
        let merged = dataset_case % 2 == 1;
        for (i, quad) in quads.iter().enumerate() {
            let graph: GraphName = match (merged, i % 3) {
                (true, 1) => ex("g1").into(),
                (true, 2) => ex("g2").into(),
                _ => GraphName::DefaultGraph,
            };
            let quad = Quad::new(
                quad.subject.clone(),
                quad.predicate.clone(),
                quad.object.clone(),
                graph,
            );
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let native_options = QueryOptions {
            union_default_graph: merged,
            ..QueryOptions::default()
        };
        let oracle = QueryOptions {
            union_default_graph: merged,
            ..QueryOptions::default()
        };
        for query_case in 0..60 {
            let path = |rng: &mut Rng| rng.pick(&PATHS).replace("<P", &format!("<{EX}p"));
            let (p, q) = (path(&mut rng), path(&mut rng));
            // A closure: each pair once.
            let closure = rng
                .pick(&[PATHS[0], PATHS[1], PATHS[2], PATHS[6], PATHS[8], PATHS[10]])
                .replace("<P", &format!("<{EX}p"));
            let first = format!("?a <{EX}p{}> ?b .", rng.below(4));
            let group = match rng.below(13) {
                0 => format!("{first} ?b {p} ?c"),
                1 => format!("{first} ?c {p} ?b"),
                // Both ends bound: a closure (each pair once), or any path, where a pair
                // two ways connect counts twice (two statements behind `!(…)`, two ways
                // through a sequence), as SPARQL counts it.
                2 => format!("{first} ?a {closure} ?b"),
                12 => format!("{first} ?a {p} ?b"),
                3 => format!("{first} ?b {p} ?b"),
                4 => format!("{first} OPTIONAL {{ ?b {p} ?c }}"),
                5 => format!("{first} OPTIONAL {{ ?c {p} ?a FILTER(isIRI(?c) && ?c != ?a) }}"),
                6 => format!("?c {p} ?b . {first}"),
                7 => format!("{first} ?b {p} ?c FILTER(isIRI(?c))"),
                8 => format!("{first} ?b {p} ?c . ?c {q} ?d"),
                // Values the store may not know (e6 never occurs), and a literal.
                9 => format!("VALUES ?b {{ <{EX}e1> <{EX}e6> 3 \"s1\" }} ?b {p} ?c"),
                10 => format!("{first} BIND(IRI(CONCAT(STR(?a), \"\")) AS ?f) ?f {p} ?c"),
                _ => format!("{first} {{ ?b {p} ?c }} UNION {{ ?c {q} ?a }}"),
            };
            let text = format!("SELECT * WHERE {{ {group} }}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let native = rows(
                evaluate_query(&snapshot, &query, &native_options).unwrap(),
                false,
            );
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            assert_same_rows(
                &native,
                &expected,
                &format!("dataset {dataset_case} (merged: {merged}), query {query_case}: {text}"),
            );
            checked += 1;
            with_solutions += usize::from(!expected.is_empty());
        }
    }
    assert!(
        covered(checked, with_solutions),
        "only {with_solutions} of {checked} queries have solutions"
    );
}

/// With many bound values a closure walks an adjacency built from one scan of its step,
/// from those values, forwards or backwards.
#[test]
fn closures_from_many_bound_values_equal_the_reference() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    // 6,000 members of 1,500 chains of four, some of them closed into a cycle.
    for i in 0..6_000u32 {
        let node = ex(&format!("n{i}"));
        let member = Quad::new(node.clone(), ex("in"), ex("set"), GraphName::DefaultGraph);
        tx.insert(member.as_ref());
        let next = match (i % 4, i % 28) {
            (3, 27) => Some(i - 3),
            (3, _) => None,
            _ => Some(i + 1),
        };
        if let Some(next) = next {
            let quad = Quad::new(
                node,
                ex("next"),
                ex(&format!("n{next}")),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    for group in [
        format!("?a <{EX}in> ?s . ?a <{EX}next>+ ?b"),
        format!("?a <{EX}in> ?s . ?b <{EX}next>+ ?a"),
        format!("?a <{EX}in> ?s . ?a <{EX}next>* ?b"),
        format!("?a <{EX}in> ?s . ?b <{EX}next>* ?a"),
        format!("?a <{EX}in> ?s . ?a <{EX}next>+ ?a"),
        // Literals and the class are bound too: not nodes of any `next` edge.
        format!("?x ?p ?a . ?a <{EX}next>* ?b"),
        // The predicates are bound as well, and they are no nodes: a zero-length path
        // doesn't start from them.
        format!("{{ ?a <{EX}in> ?s }} UNION {{ ?x ?a ?y }} ?a <{EX}next>* ?b"),
        format!("{{ ?a <{EX}in> ?s }} UNION {{ ?x ?a ?y }} ?b <{EX}next>* ?a"),
    ] {
        let text = format!("SELECT ?a ?b WHERE {{ {group} }}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        assert!(runs_natively(&query), "{text}");
        let native = rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
        assert!(expected.len() > 100, "{text}");
        assert_same_rows(&native, &expected, &text);
    }
}

/// Patterns without variables have solutions too (one empty row, or none): a UNION or
/// filter of them must keep the rows, as SHACL-SPARQL's pre-bound queries rely on.
#[test]
fn patterns_without_variables_keep_their_rows() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let quad = Quad::new(ex("a"), ex("p"), ex("b"), GraphName::DefaultGraph);
    tx.insert(quad.as_ref());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for (text, count) in [
        (
            "SELECT * WHERE { { FILTER(false) } UNION { FILTER(true) } }",
            1,
        ),
        (
            "SELECT * WHERE { { FILTER(true) } UNION { FILTER(true) } }",
            2,
        ),
        (
            "SELECT * WHERE { { FILTER(false) } UNION { FILTER(false) } }",
            0,
        ),
        (
            "SELECT * WHERE { { <http://example.com/a> <http://example.com/p> <http://example.com/b> } UNION { FILTER(true) } }",
            2,
        ),
        (
            "ASK { { FILTER(false) } UNION { FILTER(<http://example.com/a> = <http://example.com/a>) } }",
            1,
        ),
    ] {
        let query = SparqlParser::new().parse_query(text).unwrap();
        let options = QueryOptions::default();
        let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
        let expected = rows(reference(&snapshot, &query, &options).unwrap(), false);
        assert_eq!(native.len(), count, "{text}");
        assert_same_rows(&native, &expected, text);
    }
}

/// Whether `part` holds rows of `whole`, none more often than `whole` does.
fn is_part(part: &[String], whole: &[String]) -> bool {
    let mut left: HashMap<&String, usize> = HashMap::new();
    for row in whole {
        *left.entry(row).or_default() += 1;
    }
    part.iter().all(|row| match left.get_mut(row) {
        Some(n) if *n > 0 => {
            *n -= 1;
            true
        }
        _ => false,
    })
}

/// LIMIT without ORDER BY may return any rows of the result, and the native evaluator stops
/// joining once it has enough (morsels of the first pattern; the left side of an OPTIONAL):
/// it must return exactly min(limit, all) rows, each a row of the full result, with
/// filters applied inside the joins, after them, OPTIONALs and expressions, at limits around
/// the morsel size. Over one run, whose parts are read by column, and over two with deletions among
/// the first pattern's rows, read row by row.
#[test]
fn limits_stop_early_with_rows_of_the_full_result() {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        compaction: nrese_engine::CompactionPolicy {
            fanout: 0,
            ..nrese_engine::CompactionPolicy::default()
        },
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    for i in 0..30_000u32 {
        let s = ex(&format!("s{i}"));
        let quads = [
            Quad::new(
                s.clone(),
                ex("type"),
                ex(&format!("C{}", i % 3)),
                GraphName::DefaultGraph,
            ),
            Quad::new(
                s.clone(),
                ex("value"),
                Literal::new_typed_literal(format!("{}", i % 1000), xsd::INTEGER),
                GraphName::DefaultGraph,
            ),
            Quad::new(
                s.clone(),
                ex("link"),
                ex(&format!("s{}", (i * 7) % 30_000)),
                GraphName::DefaultGraph,
            ),
        ];
        for quad in &quads {
            tx.insert(quad.as_ref());
        }
        // Of the first 9,000 only the last 1,000 have a partner in the larger pattern, and in
        // another only three: one among the first rows, two at the end.
        let few = i == 3 || i >= 8_998;
        for (p, held) in [("early", i < 9_000), ("late", i >= 8_000), ("few", few)] {
            if held {
                let quad = Quad::new(s.clone(), ex(p), ex("x"), GraphName::DefaultGraph);
                tx.insert(quad.as_ref());
            }
        }
        if i % 4 == 0 {
            let quad = Quad::new(s, ex("extra"), ex("x"), GraphName::DefaultGraph);
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let one_run = engine.snapshot();
    let mut tx = engine.transaction();
    for i in (0..30_000u32).step_by(700) {
        let (s, new) = (ex(&format!("s{i}")), ex(&format!("s{}", 30_000 + i)));
        for (p, held) in [("value", true), ("early", i < 9_000)] {
            if held {
                let value = match p {
                    "value" => {
                        Literal::new_typed_literal(format!("{}", i % 1000), xsd::INTEGER).into()
                    }
                    _ => Term::from(ex("x")),
                };
                let gone = Quad::new(s.clone(), ex(p), value.clone(), GraphName::DefaultGraph);
                assert!(tx.remove(gone.as_ref()));
                tx.insert(Quad::new(new.clone(), ex(p), value, GraphName::DefaultGraph).as_ref());
            }
        }
        tx.insert(Quad::new(new, ex("link"), s, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let two_runs = engine.snapshot();
    let options = QueryOptions::default();
    // As over larger patterns, where a LIMIT reads the first rows of the first alone.
    let probing = QueryOptions {
        index_joins: Some(true),
        ..QueryOptions::default()
    };
    for body in [
        format!("?s <{EX}type> <{EX}C1> ; <{EX}value> ?v ; <{EX}link> ?t"),
        format!("?s <{EX}type> ?c ; <{EX}link> ?t . ?t <{EX}value> ?v FILTER(?v > 500)"),
        format!("?s <{EX}value> ?v ; <{EX}link> ?t FILTER(?v < 3)"),
        format!("?s <{EX}early> ?a . ?s <{EX}late> ?b"),
        format!("?s <{EX}early> ?a . ?s <{EX}few> ?b"),
        format!("?s <{EX}early> ?a . ?s <{EX}late> ?b FILTER(STR(?s) > \"{EX}s85\")"),
        format!("?s <{EX}type> ?c ; <{EX}value> ?v OPTIONAL {{ ?s <{EX}extra> ?t }}"),
        format!(
            "?s <{EX}type> ?c ; <{EX}value> ?v OPTIONAL {{ ?s <{EX}extra> ?t }} FILTER(BOUND(?t))"
        ),
        format!("?s <{EX}type> ?c ; <{EX}value> ?v FILTER NOT EXISTS {{ ?s <{EX}extra> ?t }}"),
        format!("?s <{EX}value> ?v OPTIONAL {{ ?s <{EX}extra> ?t }}"),
        format!("?s <{EX}value> ?v BIND(?v + 1 AS ?w) BIND(STR(?w) AS ?t)"),
        format!("{{ ?s <{EX}value> ?v }} UNION {{ ?s <{EX}link> ?t }}"),
        format!("{{ ?s <{EX}none> ?v }} UNION {{ ?s <{EX}value> ?v }}"),
        format!(
            "{{ ?s <{EX}link> ?s }} UNION {{ ?s <{EX}extra> ?t }} OPTIONAL {{ ?s <{EX}type> ?t }}"
        ),
        format!("?s <{EX}type> ?c ; <{EX}link> ?t BIND(?t + 1 AS ?v)"),
    ] {
        let full_text = format!("SELECT * WHERE {{ {body} }}");
        let full_query = SparqlParser::new().parse_query(&full_text).unwrap();
        for snapshot in [&one_run, &two_runs] {
            let full = rows(
                evaluate_query(snapshot, &full_query, &options).unwrap(),
                false,
            );
            for limit in [1, 10, 1023, 1024, 1025, 4097, 9000, 20_000, 100_000] {
                let text = format!("SELECT * WHERE {{ {body} }} LIMIT {limit}");
                let query = SparqlParser::new().parse_query(&text).unwrap();
                for options in [&options, &probing] {
                    let limited = rows(evaluate_query(snapshot, &query, options).unwrap(), false);
                    assert_eq!(limited.len(), limit.min(full.len()), "{text}");
                    assert!(
                        is_part(&limited, &full),
                        "{text}: not rows of the full result"
                    );
                }
            }
        }
    }
}

/// Spec: the pages of a join, read one by one with OFFSET and LIMIT from one snapshot, hold each row
/// once, though no ORDER BY says which rows a page has: clients page so. Always where the joins keep
/// the first pattern's order (two patterns, and a star), and else in the first 1,024 rows: a chain,
/// and a merge of graphs, whose first pattern isn't read by the variable it is joined on.
///
/// - Input: 9,000 statements a predicate; in the chain the third pattern's terms fall as the first
///   one's rise, so that joining on them turns the rows round.
/// - Expected: pages of 10 to row 200, and of 100 to row 3,000 or 1,000, are together the rows of one
///   LIMIT so long, each once.
#[test]
fn pages_of_a_join_hold_each_row_once() {
    const ROWS: usize = 9_000;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    // Terms rise with their number.
    for name in ["a", "b", "c", "d"] {
        for i in 0..ROWS {
            tx.intern(ex(&format!("{name}{i}")).as_ref().into());
        }
    }
    for i in 0..ROWS {
        let falling = ROWS - 1 - i;
        for (s, p, o) in [
            (format!("a{i}"), "p", format!("b{i}")),
            (format!("b{i}"), "q", format!("c{falling}")),
            (format!("c{i}"), "r", format!("d{i}")),
            (format!("a{i}"), "x", format!("c{falling}")),
            (format!("a{i}"), "y", format!("d{i}")),
            (format!("a{}", i / 3), "three", format!("b{falling}")),
        ] {
            for graph in [GraphName::DefaultGraph, ex("g").into()] {
                tx.insert(Quad::new(ex(&s), ex(p), ex(&o), graph).as_ref());
            }
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for (body, union_default_graph, end) in [
        ("?a e:p ?b . ?b e:q ?c", false, 3_000),
        ("?a e:p ?b . ?a e:x ?c . ?a e:y ?d", false, 3_000),
        ("?a e:three ?b . ?a e:x ?c . ?a e:y ?d", false, 3_000),
        ("?a e:p ?b . ?b e:q ?c . ?c e:r ?d", false, 1_000),
        ("?a e:y ?d . ?a e:x ?c . ?c e:r ?e", false, 1_000),
        ("?a e:p ?b . ?a e:x ?c", true, 1_000),
    ] {
        // Probing, as over larger patterns.
        let options = QueryOptions {
            index_joins: Some(true),
            union_default_graph,
            ..QueryOptions::default()
        };
        for (limit, end) in [(10, 200), (100, end)] {
            assert_pages(&snapshot, &options, body, limit, end);
        }
    }
}

/// Asserts that the pages of `limit` rows of `body` up to row `end`, put together, are the rows of
/// one LIMIT `end`, each once.
fn assert_pages(
    snapshot: &nrese_engine::Snapshot,
    options: &QueryOptions,
    body: &str,
    limit: usize,
    end: usize,
) {
    let read = |limit: usize, offset: usize| {
        let text =
            format!("PREFIX e: <{EX}> SELECT * WHERE {{ {body} }} LIMIT {limit} OFFSET {offset}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        rows(evaluate_query(snapshot, &query, options).unwrap(), true)
    };
    let whole = read(end, 0);
    assert_eq!(whole.len(), end, "{body}");
    let once: std::collections::HashSet<_> = whole.iter().collect();
    assert_eq!(once.len(), end, "{body}: a row twice");
    for offset in (0..end).step_by(limit) {
        let page = read(limit, offset);
        assert_eq!(
            page,
            whole[offset..offset + limit],
            "{body}: {offset}, by {limit}"
        );
    }
}

/// Spec: as [`pages_of_a_join_hold_each_row_once`], where nothing makes the joins probe: whether they
/// do must not depend on the page. A star's third pattern meets the rows of the second join, whose
/// number grows with the page.
///
/// - Input: 99,000 statements a predicate, 500 fewer in the first pattern; for each of the first 80
///   subjects 42 partners in the second pattern and 45 in the third, whose terms fall as the
///   subjects rise, and there an inferred one too, of a smaller id than the asserted ones.
/// - Expected: pages of 10 to row 200 are together the rows of `LIMIT 200`, over one graph, where a
///   scan has a subject's asserted and inferred statements in one order and a probe one kind first;
///   and over a merge of graphs, where a scan comes by its object.
#[test]
fn pages_of_a_star_hold_each_row_once_however_many_rows_its_joins_make() {
    const ROWS: usize = 99_000;
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    let mut terms = |name: &str| -> Vec<nrese_engine::TermId> {
        (0..ROWS)
            .map(|i| tx.intern(ex(&format!("{name}{i}")).as_ref().into()))
            .collect()
    };
    let [a, s, b, c, d] = ["a", "s", "b", "c", "d"].map(&mut terms);
    let [p, q, r] = ["p", "q", "r"].map(|name| tx.intern(ex(name).as_ref().into()));
    let triple = nrese_engine::EncodedTriple::new;
    for i in 0..ROWS {
        // Behind the 80 subjects, others than those of the first pattern.
        let subject = |partners: usize| match i < 80 * partners {
            true => s[i / partners],
            false => a[i],
        };
        if i < ROWS - 500 {
            assert!(tx.insert_encoded(triple(a[i], p, s[i]).in_default_graph()));
        }
        for one in [
            triple(subject(42), q, b[i]),
            triple(subject(45), r, d[ROWS - 1 - i]),
        ] {
            assert!(tx.insert_encoded(one.in_default_graph()));
        }
        if i < 80 {
            assert!(tx.insert_inferred(triple(s[i], r, c[i])));
        }
    }
    tx.commit().unwrap();
    engine.compact();
    for union_default_graph in [false, true] {
        let options = QueryOptions {
            union_default_graph,
            ..QueryOptions::default()
        };
        let body = "?a e:p ?s . ?s e:q ?b . ?s e:r ?c";
        assert_pages(&engine.snapshot(), &options, body, 10, 200);
    }
}

/// Spec: a page of a star needs no more memory than where its third pattern was scanned, however many
/// partners the second one gives a subject: a probe holds no room for rows it doesn't make.
///
/// - Input: 2,048 subjects, the first of them with 102,000 partners in the second pattern, 150 or
///   1,000 each; 40,000 statements in the third, of which the last ten of those subjects have one
///   each. Over one graph and over a merge of graphs, where the second pattern is joined first.
/// - Expected: the page is answered under each limit from the least that sufficed for the scan, by
///   measurement, to half as much again, in steps of a fortieth.
#[test]
fn a_page_of_a_star_needs_no_more_memory_than_a_scan() {
    const ROWS: usize = 40_000;
    for (partners, one, merged) in [
        (150, 152usize << 10, 5_473usize << 10),
        (1_000, 683 << 10, 6_005 << 10),
    ] {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let terms = |name: &str, count: usize| -> Vec<nrese_engine::TermId> {
            (0..count)
                .map(|i| tx.intern(ex(&format!("{name}{i}")).as_ref().into()))
                .collect()
        };
        let [a, s, o] = ["a", "s", "o"].map(|name| terms(name, ROWS));
        let b = terms("b", 102_000);
        let [p, q, r] = ["p", "q", "r"].map(|name| tx.intern(ex(name).as_ref().into()));
        let triple = nrese_engine::EncodedTriple::new;
        let subjects = b.len() / partners;
        for i in 0..ROWS {
            let last = i < subjects && i + 10 >= subjects;
            tx.insert_encoded(triple(if last { s[i] } else { o[i] }, r, a[i]).in_default_graph());
            if i < 2_048 {
                tx.insert_encoded(triple(a[i], p, s[i]).in_default_graph());
            }
        }
        for (i, &b) in b.iter().enumerate() {
            tx.insert_encoded(triple(s[i / partners], q, b).in_default_graph());
        }
        tx.commit().unwrap();
        engine.compact();
        let snapshot = engine.snapshot();
        let text = format!(
            "PREFIX e: <{EX}> SELECT * WHERE {{ ?a e:p ?s . ?s e:q ?b . ?s e:r ?c }} LIMIT 10"
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        for (union_default_graph, least) in [(false, one), (true, merged)] {
            let refused: Vec<usize> = (0..=20)
                .map(|step| least + least * step / 40)
                .filter(|&limit| {
                    let options = QueryOptions {
                        union_default_graph,
                        resources: nrese_sparql::Resources {
                            memory: nrese_exec::Envelope::new(Some(limit), None),
                            ..Default::default()
                        },
                        ..QueryOptions::default()
                    };
                    match evaluate_query(&snapshot, &query, &options) {
                        Ok(found) => {
                            assert_eq!(rows(found, true).len(), 10);
                            false
                        }
                        Err(nrese_sparql::QueryEvaluationError::MemoryLimit(_)) => true,
                        Err(other) => panic!("{other}"),
                    }
                })
                .collect();
            assert!(
                refused.is_empty(),
                "{partners} partners, merged {union_default_graph}: refused at {refused:?}"
            );
        }
    }
}

/// Spec: SPARQL 1.1 §18.5: a UNION holds the solutions of both arms, each as often as the arms
/// do. A LIMIT that the first arm seems to fill, by the statements it may match, and doesn't, is
/// filled from the next: of four statements one is a loop, once in each arm.
#[test]
fn a_limit_goes_on_in_the_next_arm_of_a_union_and_keeps_copies() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (s, o) in [("a", "a"), ("a", "b"), ("b", "c"), ("c", "a")] {
        tx.insert(Quad::new(ex(s), ex("p"), ex(o), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let arm = format!("{{ ?x <{EX}p> ?x }}");
    let snapshot = engine.snapshot();
    let given = |end: &str| {
        let text = format!("SELECT * WHERE {{ {arm} UNION {arm} }} {end}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        )
    };
    let twice = vec![format!("<{EX}a>"); 2];
    assert_eq!(given(""), twice);
    assert_eq!(given("LIMIT 2"), twice);
    assert_eq!(given("LIMIT 1"), twice[..1]);
    assert_eq!(given("LIMIT 1 OFFSET 1"), twice[..1]);
}

/// String tests on a pattern's object (`CONTAINS`, `STRSTARTS`, `STRENDS`, on `?v` or
/// `STR(?v)`) narrow its scan to the terms the dictionary says can pass: the same answers as
/// the reference, over values of every kind (IRIs, simple, typed and language-tagged
/// strings with and without direction, numbers, dates, blank nodes).
#[test]
fn dictionary_first_string_tests_equal_the_reference() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let values: Vec<Term> = vec![
        Literal::new_simple_literal("Semantic Web").into(),
        Literal::new_simple_literal("the semantic web").into(),
        Literal::new_language_tagged_literal_unchecked("Semantic Web", "en").into(),
        Literal::new_language_tagged_literal_unchecked("Web sémantique", "fr").into(),
        Literal::new_language_tagged_literal_unchecked("Semantic", "semantic").into(),
        Literal::new_typed_literal("Semantic", xsd::STRING).into(),
        Literal::new_typed_literal(
            "Semantic",
            nrese_rdf::Datatype::new(ex("Semantic")).unwrap(),
        )
        .into(),
        Literal::new_typed_literal("1879", xsd::INTEGER).into(),
        Literal::new_typed_literal("18790", xsd::INTEGER).into(),
        Literal::new_typed_literal("1879-03-14", xsd::DATE).into(),
        ex("SemanticThing").into(),
        ex("other").into(),
        nrese_rdf::BlankNode::new_unchecked("Semantic").into(),
        Literal::new_simple_literal("Saint Petersburg").into(),
        Literal::new_simple_literal("windsurf").into(),
        Literal::new_language_tagged_literal_unchecked("windsurf", "en").into(),
        // For LCASE: other ASCII cases, and characters whose lower case holds an ASCII
        // letter without being one (İ to i and a combining dot, the Kelvin sign to k).
        Literal::new_simple_literal("SEMANTIC TOOLS").into(),
        Literal::new_language_tagged_literal_unchecked("SemAnTiC web", "en").into(),
        Literal::new_simple_literal("MİCHAEL").into(),
        Literal::new_simple_literal("300 \u{212A}").into(),
    ];
    // Filler: the pattern is large against the few terms that pass, so the dictionary
    // pass runs (checked below by EXPLAIN).
    let values: Vec<Term> = values
        .into_iter()
        .chain((0..200).map(|i| Literal::new_simple_literal(format!("filler {i}")).into()))
        // Enough language-tagged terms that a language test passes over a thousand of
        // them: matched by a scan against a bitmap rather than a seek each.
        .chain((0..3000).map(|i| {
            let language = if i % 3 == 0 { "de" } else { "en" };
            Literal::new_language_tagged_literal_unchecked(format!("filler {i}"), language).into()
        }))
        .collect();
    for (i, value) in values.iter().enumerate() {
        for p in ["label", "other"] {
            let quad = Quad::new(
                ex(&format!("s{i}")),
                ex(p),
                value.clone(),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for filter in [
        "CONTAINS(?l, \"Semantic\")",
        "CONTAINS(STR(?l), \"Semantic\")",
        "STRSTARTS(?l, \"wind\")",
        "STRSTARTS(STR(?l), \"1879\")",
        "STRENDS(?l, \"Web\")",
        "STRENDS(STR(?l), \"Thing\")",
        "CONTAINS(?l, \"Semantic\") && LANG(?l) = \"en\"",
        "CONTAINS(?l, \"nope\")",
        "CONTAINS(?l, \"Semantic\"@en)",
        "LANG(?l) = \"en\"",
        "\"de\" = LANG(?l)",
        "LANG(?l) = \"en\" && STRSTARTS(?l, \"filler 1\")",
        "LANG(?l) = \"fr\" && CONTAINS(STR(?l), \"Web\")",
        "CONTAINS(LCASE(?l), \"semantic\")",
        "STRSTARTS(LCASE(STR(?l)), \"semantic\")",
        "STRENDS(LCASE(?l), \"web\")",
        "CONTAINS(LCASE(?l), \"mi\")",
        "CONTAINS(LCASE(?l), \"k\")",
        "CONTAINS(LCASE(STR(?l)), \"semanticthing\")",
    ] {
        for pattern in [
            format!("?s <{EX}label> ?l"),
            format!("?s <{EX}label> ?l ; <{EX}other> ?l"),
        ] {
            let text = format!("SELECT ?s ?l WHERE {{ {pattern} FILTER({filter}) }}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let options = QueryOptions::default();
            let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
            let expected = rows(reference(&snapshot, &query, &options).unwrap(), false);
            assert_same_rows(&native, &expected, &text);
            if !filter.contains("nope") && !filter.contains("@en") {
                let explanation = explain_query(&snapshot, &query, &options).unwrap();
                let operators: Vec<&str> = explanation
                    .steps
                    .iter()
                    .map(|s| s.operator.as_str())
                    .collect();
                assert!(
                    operators.contains(&"dictionary string test"),
                    "{text}: {operators:?}"
                );
            }
        }
    }
}

/// Bounds on `YEAR(?d)` narrow the scan of `?d` to id ranges (inline dates and dateTimes of
/// those years, plus all dictionary typed literals): the same answers as the reference, on
/// dates with timezones at the year's edges, non-canonical forms, g-types and non-dates.
#[test]
fn year_bounds_equal_the_reference() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let values: Vec<Literal> = [
        ("1879-03-14", xsd::DATE),
        ("1879-01-01+14:00", xsd::DATE),
        ("1878-12-31-14:00", xsd::DATE),
        ("1880-01-01", xsd::DATE),
        ("1879-12-31T23:59:59Z", xsd::DATE_TIME),
        ("1880-01-01T00:30:00+01:00", xsd::DATE_TIME),
        ("1879-06-01T12:00:00.500", xsd::DATE_TIME),
        ("1879-06-01T24:00:00", xsd::DATE_TIME),
        ("01879-06-01", xsd::DATE),
        ("12000-01-01", xsd::DATE),
        ("1879", xsd::G_YEAR),
        ("1879-05", xsd::G_YEAR_MONTH),
        ("1879", xsd::INTEGER),
        ("not a date", xsd::DATE),
    ]
    .into_iter()
    .map(|(lexical, datatype)| Literal::new_typed_literal(lexical, datatype))
    .chain([Literal::new_simple_literal("1879-03-14")])
    .collect();
    for (i, value) in values.iter().enumerate() {
        let person = ex(&format!("p{i}"));
        for quad in [
            Quad::new(
                person.clone(),
                ex("born"),
                value.clone(),
                GraphName::DefaultGraph,
            ),
            Quad::new(person, ex("type"), ex("Person"), GraphName::DefaultGraph),
        ] {
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for filter in [
        "YEAR(?d) = 1879",
        "1879 = YEAR(?d)",
        "YEAR(?d) >= 1879 && YEAR(?d) < 1881",
        "YEAR(?d) > 1878 && YEAR(?d) <= 1879",
        "YEAR(?d) < 1879",
        "YEAR(?d) > 9999",
        "YEAR(?d) = 1879 && ?d > \"1879-06-01\"^^<http://www.w3.org/2001/XMLSchema#date>",
    ] {
        for pattern in [
            format!("?p <{EX}born> ?d"),
            format!("?p <{EX}type> <{EX}Person> ; <{EX}born> ?d"),
        ] {
            let text = format!("SELECT ?p ?d WHERE {{ {pattern} FILTER({filter}) }}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let options = QueryOptions::default();
            let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
            let expected = rows(reference(&snapshot, &query, &options).unwrap(), false);
            assert_same_rows(&native, &expected, &text);
        }
    }
}

/// Open closures (`?a p+ ?b`, `?a p* ?b`) and their counts, which the native evaluator
/// computes from the closure's size per node without building pairs, on random graphs with
/// cycles and self-loops, in the default graph, a named graph and the merge of graphs; the
/// counts also with one end unnamed, which is no part of a solution. And between two known
/// ends: as many solutions as the open path's bag holds the pair, and for `p*` the reference's
/// own answer from a term to itself, which the graph may not have.
#[test]
fn seeded_open_closures_and_their_counts_equal_the_reference() {
    let mut rng = Rng::seeded(20_261_001);
    // The ends' own draws: the graphs stay as they were.
    let mut ends = Rng::seeded(20_261_222);
    let (mut joined, mut apart) = (0, 0);
    for round in 0..12 {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let nodes = 5 + rng.below(40);
        for _ in 0..rng.below(3 * nodes) {
            let (a, b) = (rng.below(nodes), rng.below(nodes));
            let graph = if rng.below(3) == 0 {
                GraphName::NamedNode(ex("g"))
            } else {
                GraphName::DefaultGraph
            };
            let p = if rng.below(4) == 0 { "other" } else { "next" };
            let quad = Quad::new(ex(&format!("n{a}")), ex(p), ex(&format!("n{b}")), graph);
            tx.insert(quad.as_ref());
        }
        // Nodes that only a literal or a type touches: zero-length paths start there too.
        for i in 0..rng.below(5) {
            let quad = Quad::new(
                ex(&format!("lone{i}")),
                ex("label"),
                Literal::new_simple_literal(format!("l{i}")),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for path in [
            format!("<{EX}next>+"),
            format!("<{EX}next>*"),
            format!("(<{EX}next>|^<{EX}other>)+"),
            format!("(<{EX}next>/<{EX}next>)*"),
            format!("^<{EX}next>*"),
            format!("^(<{EX}next>+)"),
            format!("!<{EX}other>+"),
            format!("<{EX}other>/<{EX}next>+"),
            format!("<{EX}next>|<{EX}next>+"),
        ] {
            for (dataset, group, union) in [
                (String::new(), format!("?a {path} ?b"), false),
                (
                    String::new(),
                    format!("GRAPH <{EX}g> {{ ?a {path} ?b }}"),
                    false,
                ),
                (String::new(), format!("GRAPH ?g {{ ?a {path} ?b }}"), false),
                (format!("FROM <{EX}g>"), format!("?a {path} ?b"), false),
                (String::new(), format!("?a {path} ?b"), true),
            ] {
                let options = QueryOptions {
                    union_default_graph: union,
                    ..QueryOptions::default()
                };
                let unnamed = group.replace("?b", "[]");
                for (select, group) in [
                    ("?a ?b", &group),
                    ("(COUNT(*) AS ?n)", &group),
                    ("(COUNT(DISTINCT *) AS ?n)", &group),
                    ("(COUNT(*) AS ?n)", &unnamed),
                    ("(COUNT(DISTINCT *) AS ?n)", &unnamed),
                ] {
                    let text = format!("SELECT {select} {dataset} WHERE {{ {group} }}");
                    let query = SparqlParser::new()
                        .parse_query(&text)
                        .unwrap_or_else(|e| panic!("{e}: {text}"));
                    assert!(runs_natively(&query), "{text}");
                    let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
                    let expected = rows(reference(&snapshot, &query, &options).unwrap(), false);
                    let context = format!("round {round}, union {union}: {text}");
                    assert_same_rows(&native, &expected, &context);
                }
                let count = |select: &str, group: &str, oracle: bool| {
                    let text = format!("SELECT {select} {dataset} WHERE {{ {group} }}");
                    let query = SparqlParser::new().parse_query(&text).unwrap();
                    let results = match oracle {
                        true => reference(&snapshot, &query, &options),
                        false => evaluate_query(&snapshot, &query, &options),
                    };
                    rows(results.unwrap(), false)
                };
                let pairs = count("?a ?b", &group, true);
                for _ in 0..16 {
                    let mut end = || match ends.below(8) {
                        0 => format!("<{EX}lone{}>", ends.below(5)),
                        1 => format!("<{EX}nowhere>"),
                        _ => format!("<{EX}n{}>", ends.below(nodes)),
                    };
                    let (mut a, mut b) = (end(), end());
                    if ends.below(4) == 0 {
                        b = a.clone();
                    }
                    // A third from the pairs the path connects (a literal is no subject): the
                    // connected ones don't hang on the seed's luck.
                    if !pairs.is_empty()
                        && ends.below(3) == 0
                        && let Some((from, to)) = ends.pick(&pairs).split_once('\t')
                        && from.starts_with('<')
                    {
                        (a, b) = (from.to_owned(), to.to_owned());
                    }
                    let pair = format!("{a}\t{b}");
                    let held = pairs.iter().filter(|&row| *row == pair).count();
                    let between = group.replace("?a", &a).replace("?b", &b);
                    let itself = match a == b && path.ends_with('*') {
                        true => count("*", &between, true).len(),
                        false => 0,
                    };
                    assert_eq!(
                        count("*", &between, false).len(),
                        held.max(itself),
                        "round {round}, union {union}, {dataset}: {between}"
                    );
                    joined += usize::from(held > 0 && a != b);
                    apart += usize::from(held.max(itself) == 0);
                }
            }
        }
    }
    assert!(
        joined > 200 && apart > 200,
        "{joined} pairs of two ends connected, {apart} not"
    );
}

/// A path over the merge of graphs answers as it does over one graph that holds their
/// statements once. SPARQL 1.1 §13.1 makes the default graph of several `FROM` their RDF
/// merge, and §18.4 evaluates paths on that graph.
///
/// The test puts the same statements in two stores:
/// - in the first, all of them in the store's default graph;
/// - in the second, spread over two named graphs, with some in both.
///
/// It then compares the rows over the second store's merge, through several `FROM` and
/// through the union default graph, with the rows over the first store's default graph.
/// The two are read by separate probes (the arms of the evaluator's index probe). The
/// paths cover a bound start, a reverse search from a bound end, both ends bound, a
/// sequence, an alternative with an inverse, a negated set, and an open closure with its
/// zero-length pairs.
#[test]
fn seeded_paths_over_a_merge_of_graphs_answer_as_over_one_graph() {
    let answer = |snapshot: &nrese_engine::Snapshot, text: &str, union: bool| {
        let query = SparqlParser::new()
            .parse_query(text)
            .unwrap_or_else(|e| panic!("{e}: {text}"));
        assert!(runs_natively(&query), "{text}");
        let options = QueryOptions {
            union_default_graph: union,
            ..QueryOptions::default()
        };
        rows(evaluate_query(snapshot, &query, &options).unwrap(), false)
    };
    let mut rng = Rng::seeded(20_261_113);
    for round in 0..8 {
        let nodes = 5 + rng.below(25);
        let (one, split) = (
            Engine::new(EngineConfig::default()).unwrap(),
            Engine::new(EngineConfig::default()).unwrap(),
        );
        let (mut into_one, mut into_split) = (one.transaction(), split.transaction());
        for _ in 0..nodes + rng.below(3 * nodes) {
            let (a, b) = (rng.below(nodes), rng.below(nodes));
            let p = if rng.below(4) == 0 { "other" } else { "next" };
            let quad = |graph: GraphName| {
                Quad::new(ex(&format!("n{a}")), ex(p), ex(&format!("n{b}")), graph)
            };
            into_one.insert(quad(GraphName::DefaultGraph).as_ref());
            // In g1, in g2, or in both: the merge has it once.
            let graphs: &[&str] = match rng.below(3) {
                0 => &["g1"],
                1 => &["g2"],
                _ => &["g1", "g2"],
            };
            for graph in graphs {
                into_split.insert(quad(GraphName::NamedNode(ex(graph))).as_ref());
            }
        }
        into_one.commit().unwrap();
        into_split.commit().unwrap();
        let (one_graph, merged) = (one.snapshot(), split.snapshot());
        let start = format!("<{EX}n{}>", rng.below(nodes));
        let end = format!("<{EX}n{}>", rng.below(nodes));
        for pattern in [
            format!("{start} <{EX}next>* ?b"),
            format!("?a <{EX}next>* {end}"),
            format!("{start} <{EX}next>+ {end}"),
            format!("{start} <{EX}next>/<{EX}next> ?b"),
            format!("{start} (<{EX}next>|^<{EX}other>)+ ?b"),
            format!("?a !(<{EX}other>) ?b"),
            format!("?a <{EX}next>* ?b"),
        ] {
            let in_default = format!("SELECT * WHERE {{ {pattern} }}");
            let expected = answer(&one_graph, &in_default, false);
            for (text, union) in [
                (
                    format!("SELECT * FROM <{EX}g1> FROM <{EX}g2> WHERE {{ {pattern} }}"),
                    false,
                ),
                (in_default.clone(), true),
            ] {
                let context = format!("round {round}, union {union}: {text}");
                assert_same_rows(&answer(&merged, &text, union), &expected, &context);
            }
        }
    }
}

/// A query over values the query computes itself: grouping, aggregating, ordering,
/// deduplicating, joining and filtering on the results of `BIND` and `SELECT` expressions
/// and of aggregates in subqueries. The patterns are single statements and joins on `?a`,
/// so nearly every query has solutions. Returns the query and whether its rows are ordered.
pub(crate) fn computed_query(rng: &mut Rng) -> (String, bool) {
    let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
    let base = match rng.below(3) {
        0 => format!("?a {} ?b", p(rng)),
        1 => format!("?a {} ?b . ?a {} ?c", p(rng), p(rng)),
        _ => format!("?a {} ?b OPTIONAL {{ ?a {} ?c }}", p(rng), p(rng)),
    };
    let expression = rng
        .pick(&[
            "STR(?b)",
            "isIRI(?b)",
            "?b + 1",
            "?b * 1.5",
            "LANG(?b)",
            "YEAR(?b)",
            "STRLEN(STR(?b))",
            "UCASE(STR(?b))",
            "IF(isLiteral(?b), \"lit\", \"iri\")",
            "COALESCE(?b + 0, STRLEN(STR(?b)))",
            "CONCAT(STR(?a), \"/\", STR(?b))",
            "IRI(STR(?b))",
            "SUBSTR(STR(?b), 2, 3)",
            "?b = 3 || isIRI(?b)",
            "ABS(?b - 4)",
            "STRDT(STR(?b), <http://www.w3.org/2001/XMLSchema#integer>)",
            // Derived integer types keep their datatype.
            "DATATYPE(?b)",
        ])
        .to_string();
    let bound = format!("{base} BIND({expression} AS ?k)");
    match rng.below(14) {
        0 => {
            let aggregate = rng
                .pick(&[
                    "COUNT(?b)",
                    "SUM(?b)",
                    "AVG(?b)",
                    "MIN(?b)",
                    "MAX(?b)",
                    "COUNT(DISTINCT ?b)",
                    "COUNT(*)",
                ])
                .to_string();
            (
                format!("SELECT ?a (({aggregate}) AS ?x) WHERE {{ {base} }} GROUP BY ?a"),
                false,
            )
        }
        // Grouping by a computed key, and aggregates of computed values.
        1 => (
            format!(
                "SELECT ?k (COUNT(*) AS ?n) (COUNT(DISTINCT ?a) AS ?d) WHERE {{ {bound} }} GROUP BY ?k"
            ),
            false,
        ),
        2 => (
            format!(
                "SELECT ?a (SUM(?k) AS ?s) (MIN(?k) AS ?lo) (MAX(?k) AS ?hi) (COUNT(?k) AS ?n) (COUNT(DISTINCT ?k) AS ?d) (AVG(?k) AS ?m) WHERE {{ {bound} }} GROUP BY ?a"
            ),
            false,
        ),
        3 => (
            format!(
                "SELECT ?a (COUNT(?b) AS ?n) WHERE {{ {base} }} GROUP BY ?a HAVING (COUNT(?b) > 1 && MAX(?b) != MIN(?b))"
            ),
            false,
        ),
        // A total order over computed values: every variable is a sort key.
        4 => (
            format!("SELECT ?k ?a ?b WHERE {{ {bound} }} ORDER BY ?k ?a ?b"),
            true,
        ),
        5 => (
            format!(
                "SELECT ?k ?a ?b WHERE {{ {bound} }} ORDER BY DESC(?k) DESC(?b) ?a LIMIT {} OFFSET {}",
                1 + rng.below(9),
                rng.below(3)
            ),
            true,
        ),
        6 => (format!("SELECT DISTINCT ?k WHERE {{ {bound} }}"), false),
        // Joining on a computed value, which may or may not be a term of the store.
        7 => (
            format!("SELECT * WHERE {{ {{ {bound} }} ?k {} ?d }}", p(rng)),
            false,
        ),
        8 => (
            format!("SELECT * WHERE {{ {{ {bound} }} {{ ?e {} ?k }} }}", p(rng)),
            false,
        ),
        // Filters over computed values, beyond the compiled shapes.
        9 => {
            let filter = rng
                .pick(&[
                    "?k IN (1, 2, \"s1\", \"lit\", true)",
                    "IF(BOUND(?k), ?k != ?b, true)",
                    "COALESCE(?k, 0) != 1",
                    "?k = ?b || !BOUND(?k)",
                    "STR(?k) < \"m\"",
                    "?k > 2 || isIRI(?k)",
                    "sameTerm(?k, ?b)",
                    "BOUND(?k) && DATATYPE(?k) = <http://www.w3.org/2001/XMLSchema#integer>",
                ])
                .to_string();
            (
                format!("SELECT * WHERE {{ {bound} FILTER({filter}) }}"),
                false,
            )
        }
        // An aggregate of a subquery, joined and filtered outside.
        10 => (
            format!(
                "SELECT * WHERE {{ {{ SELECT ?a (COUNT(*) AS ?n) (MAX(?b) AS ?top) WHERE {{ {base} }} GROUP BY ?a }} ?a {} ?d FILTER(?n >= {}) }}",
                p(rng),
                1 + rng.below(3)
            ),
            false,
        ),
        11 => (
            format!(
                "SELECT ?a ?b (STRLEN(STR(?b)) AS ?l) (IF(isLiteral(?b), ?b, ?a) AS ?f) (?l + 1 AS ?m) WHERE {{ {base} }}"
            ),
            false,
        ),
        12 => (
            format!(
                "SELECT ?a ?k WHERE {{ {bound} VALUES ?a {{ <{EX}e0> <{EX}e1> <{EX}e2> <{EX}e6> }} MINUS {{ ?a {} ?k }} }}",
                p(rng)
            ),
            false,
        ),
        _ => (
            format!(
                "SELECT ?k (COUNT(*) AS ?n) WHERE {{ {{ {base} BIND(\"left\" AS ?k) }} UNION {{ ?a {} ?b BIND(STR(?b) AS ?k) }} }} GROUP BY ?k",
                p(rng)
            ),
            false,
        ),
    }
}

/// Queries over computed values give the reference evaluator's results: see [`computed_query`].
#[test]
fn seeded_computed_values_equal_the_reference() {
    let mut rng = Rng::seeded(20_261_002);
    let (mut checked, mut with_solutions, mut fallbacks) = (0, 0, 0);
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    let dump = Dump::new("computed-values");
    let covered = |checked: usize, with_solutions: usize, fallbacks: usize| {
        fallbacks * 5 < checked && with_solutions * 4 > checked * 3
    };
    for dataset_case in 0.. {
        if !draws_on(
            dataset_case,
            60,
            covered(checked, with_solutions, fallbacks),
        ) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let quads = random_dataset(&mut rng);
        dump.dataset(dataset_case, &quads);
        for quad in quads {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..60 {
            let (text, ordered) = computed_query(&mut rng);
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            if !runs_natively(&query) {
                fallbacks += 1;
                continue;
            }
            plan_round_trips(&query);
            let open = has_extremes(&text);
            let native = rows_up_to_equal_values(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                ordered,
                open,
            );
            let expected = rows_up_to_equal_values(
                reference(&snapshot, &query, &oracle).unwrap(),
                ordered,
                open,
            );
            assert_same_rows(
                &native,
                &expected,
                &format!("dataset {dataset_case}, query {query_case}: {text}"),
            );
            dump.query(
                dataset_case,
                query_case,
                &text,
                ordered,
                &native,
                || variables(&snapshot, &query),
                |canonical| {
                    rows_up_to_equal_values(
                        evaluate_query(canonical, &query, &QueryOptions::default()).unwrap(),
                        ordered,
                        open,
                    )
                },
            );
            checked += 1;
            with_solutions += usize::from(!expected.is_empty());
        }
    }
    assert!(
        covered(checked, with_solutions, fallbacks),
        "{checked} checked, {with_solutions} with solutions, {fallbacks} not native"
    );
}

/// A grouped query whose `HAVING` reads its `SELECT` aliases ([`nrese_sparql::compat`]),
/// as written (`text`) and as the standard reads it (`written`: each alias the `HAVING`
/// reads written out as the expression it names, each alias that one reads written out in
/// it); whether the reference evaluates that (`compared`: not with a `SERVICE` beside the
/// group, nor where the native evaluator refuses it); with the projected aliases whose
/// values are drawn (`drawn`, without their `?`).
pub(crate) struct AliasQuery {
    pub(crate) text: String,
    pub(crate) written: String,
    pub(crate) compared: bool,
    pub(crate) drawn: Vec<String>,
}

/// An alias of an [`alias_query`]: its name, its expression in the `SELECT`, the expression
/// written out, and whether its value is drawn.
struct Alias {
    name: String,
    text: String,
    written: String,
    draws: bool,
}

/// An [`AliasQuery`]: aggregates, plain expressions and drawing calls (`RAND`, `UUID`,
/// `STRUUID`, `BNODE` with no argument and with a label), aliases built on aliases, an
/// aggregate named as a variable of the pattern, and conditions that mention an alias once
/// or more, beside the same calls written in the `HAVING`. The conditions on drawn values
/// are those the standard decides: their kind, and which mentions are equal within a row.
/// Beside the group: a `VALUES` on the key, an `EXISTS` inside the pattern, a `SERVICE
/// SILENT` without an endpoint, a vector search; around it: an `EXISTS` that passes the key
/// in, as a filter or counted in an aggregate; each alone or mixed.
pub(crate) fn alias_query(rng: &mut Rng) -> AliasQuery {
    alias_query_padded(rng, None)
}

/// Where [`alias_query_padded`] pads a query, by a sum of `terms` zeros, as `at` modulo four
/// gives it: a condition of its own on an alias, after the `HAVING`'s, a condition on the
/// key and the `HAVING`'s twice more; an alias of its own that a condition reads; a
/// condition on no alias; or a `BIND` in the pattern.
#[derive(Clone, Copy)]
struct Pad {
    at: usize,
    terms: usize,
}

/// [`alias_query`], padded by `pad` if given. It draws the same from `rng` either way, so a
/// padded query is the unpadded one with the pad.
fn alias_query_padded(rng: &mut Rng, pad: Option<Pad>) -> AliasQuery {
    use nrese_engine::vector::{DATATYPE, lexical};
    let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
    let mut pattern = format!("?a {} ?b", p(rng));
    if rng.below(3) == 0 {
        pattern.push_str(&format!(" . ?a {} ?c", p(rng)));
    }
    if rng.below(4) == 0 {
        pattern.push_str(&format!(" FILTER EXISTS {{ ?a {} ?d }}", p(rng)));
    }
    let mut referenced = true;
    match rng.below(6) {
        0 => {
            pattern.push_str(&format!(" SERVICE SILENT ?endpoint {{ ?a {} ?e }}", p(rng)));
            referenced = false;
        }
        1 => {
            let near = [rng.below(5) as f32, rng.below(5) as f32];
            pattern.push_str(&format!(
                " . ?a <{EX}embedding> ?v . SERVICE <urn:nrese:vector:search> {{ ?v <urn:nrese:vector:near> \"{}\"^^<{}> ; <urn:nrese:vector:k> {} }}",
                lexical(&near),
                DATATYPE,
                1 + rng.below(4)
            ));
            referenced = false;
        }
        _ => {}
    }
    let mut aliases: Vec<Alias> = Vec::new();
    for i in 0..1 + rng.below(4) {
        let earlier = match aliases.len() {
            0 => None,
            n => Some(rng.below(n as u64) as usize),
        };
        let kind = rng.below(if earlier.is_some() { 15 } else { 10 });
        let (form, draws) = match kind {
            0 => ("COUNT(?b)", false),
            1 => ("COUNT(*)", false),
            2 => ("MAX(?b)", false),
            3 => ("COUNT(DISTINCT ?b)", false),
            4 => ("STR(?a)", false),
            5 => ("UUID()", true),
            6 => ("STRUUID()", true),
            7 => ("BNODE()", true),
            8 => (*rng.pick(&["BNODE(\"x\")", "BNODE(STR(?a))"]), true),
            9 => ("RAND()", true),
            // On an earlier alias, `{0}`.
            10 => ("isIRI({0})", false),
            11 => ("COALESCE({0}, 0)", false),
            12 => ("sameTerm({0}, {0})", false),
            13 => ("STRLEN(STR({0})) > 0", false),
            _ => ("IF(isBlank({0}), {0}, 1)", false),
        };
        // An aggregate may take the name of a variable of the pattern.
        let name = match kind {
            0..=3 if i == 0 && rng.below(4) == 0 => "?b".to_owned(),
            _ => format!("?x{i}"),
        };
        let alias = match earlier {
            Some(j) if kind >= 10 => Alias {
                name,
                text: form.replace("{0}", &aliases[j].name),
                written: form.replace("{0}", &format!("({})", aliases[j].written)),
                draws: aliases[j].draws,
            },
            _ => Alias {
                name,
                text: form.to_owned(),
                written: form.to_owned(),
                draws,
            },
        };
        aliases.push(alias);
    }
    // A condition on one alias or two, mentioned once or more, as written and written out.
    let condition = |rng: &mut Rng| {
        let n = aliases.len() as u64;
        let a = &aliases[rng.below(n) as usize];
        let b = &aliases[rng.below(n) as usize];
        let form = *rng.pick(&[
            "sameTerm({0}, {0})",
            "{0} = {0}",
            "{0} != {0}",
            "sameTerm({0}, {1})",
            "isIRI({0})",
            "isBlank({0})",
            "isLiteral({0}) && STRLEN(STR({0})) > 0",
            "COALESCE({0}, 1) != 2",
            "{0} > 1",
            "{0} < 1",
            "BOUND({0})",
            "sameTerm({0}, BNODE(\"x\"))",
            "COUNT(*) > 1 || isIRI({1})",
        ]);
        let text = form.replace("{0}", &a.name).replace("{1}", &b.name);
        // `BOUND` asks about the alias itself, which the HAVING doesn't bind.
        let written = match form {
            "BOUND({0})" => text.clone(),
            _ => form
                .replace("{0}", &format!("({})", a.written))
                .replace("{1}", &format!("({})", b.written)),
        };
        (text, written)
    };
    let conditions: Vec<(String, String)> = (0..1 + rng.below(3)).map(|_| condition(rng)).collect();
    let join = *rng.pick(&[" && ", " || "]);
    let having = |side: fn(&(String, String)) -> &String| {
        conditions
            .iter()
            .map(side)
            .cloned()
            .collect::<Vec<_>>()
            .join(join)
    };
    let mut select: String = aliases
        .iter()
        .map(|a| format!(" ({} AS {})", a.text, a.name))
        .collect();
    let values = match rng.below(4) {
        0 => format!(" VALUES ?a {{ <{EX}e0> <{EX}e1> <{EX}e3> }}"),
        _ => String::new(),
    };
    // The pad's conditions after the HAVING's, as written and written out.
    let (mut after, mut after_standard) = (String::new(), String::new());
    if let Some(Pad { at, terms }) = pad {
        let sum = vec!["0"; terms].join(" + ");
        match at % 4 {
            0 => {
                let first = &aliases[0];
                let more = |having: String| format!(" (BOUND(?a)) ({having}) ({having})");
                after = more(having(|c| &c.0)) + &format!(" (COALESCE({sum}, {}) = 0)", first.name);
                after_standard = more(having(|c| &c.1))
                    + &format!(" (COALESCE({sum}, ({})) = 0)", first.written);
            }
            1 => {
                select.push_str(&format!(" ({sum} AS ?xp)"));
                after = " (?xp = 0)".to_owned();
                after_standard = format!(" ({sum} = 0)");
            }
            2 => {
                after = format!(" ({sum} = 0)");
                after_standard = after.clone();
            }
            _ => pattern.push_str(&format!(" BIND({sum} AS ?xp)")),
        }
    }
    let grouped = |having: String, after: &str| {
        format!(
            "SELECT ?a{select} WHERE {{ {pattern} }} GROUP BY ?a HAVING ({having}){after}{values}"
        )
    };
    let (text, written) = (
        grouped(having(|c| &c.0), &after),
        grouped(having(|c| &c.1), &after_standard),
    );
    // Around the group: an EXISTS that passes the key in, as a filter or counted in an
    // aggregate, or the group alone. In an aggregate the rewrite leaves it as the parser read
    // it and the native evaluator refuses it (an aggregate's EXISTS): it is read, not
    // compared.
    let (text, written, compared, projected) = match rng.below(4) {
        0 if rng.below(2) == 0 => {
            let text = format!(
                "SELECT ?a (SUM(IF(EXISTS {{ {text} }}, 1, 0)) AS ?z) WHERE {{ ?a <{EX}p0> ?w }} GROUP BY ?a"
            );
            (text.clone(), text, false, false)
        }
        0 => {
            let outer = |inner: &str| {
                format!("SELECT ?a ?z WHERE {{ ?a <{EX}p0> ?z FILTER EXISTS {{ {inner} }} }}")
            };
            (outer(&text), outer(&written), referenced, false)
        }
        _ => (text, written, referenced, true),
    };
    AliasQuery {
        text,
        written,
        compared,
        drawn: aliases
            .iter()
            .filter(|a| projected && a.draws)
            .map(|a| a.name.trim_start_matches('?').to_owned())
            .collect(),
    }
}

/// The rows of `results` as [`rows_up_to_equal_values`] gives them (an error as one row),
/// with drawn values by what the standard makes them agree on within a row: each blank
/// node, each UUID, and each number of a `drawn` column named by where it first appears in
/// its row, so that mentions equal within the row stay equal and the others apart.
fn rows_with_drawn_values(
    results: Result<QueryResults<'_>, nrese_sparql::QueryEvaluationError>,
    drawn: &[String],
    open: bool,
) -> Vec<String> {
    let solutions = match results {
        Ok(QueryResults::Solutions(solutions)) => solutions,
        Ok(results) => return rows(results, false),
        Err(_) => return vec!["error".to_owned()],
    };
    let uuid = regex::Regex::new(
        "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}",
    )
    .unwrap();
    let variables: Vec<_> = solutions.variables().to_vec();
    let mut out = Vec::new();
    for solution in solutions {
        let Ok(solution) = solution else {
            out.push("error".to_owned());
            continue;
        };
        let mut seen: Vec<String> = Vec::new();
        let mut name = |value: &str, kind: &str| {
            let at = seen.iter().position(|s| s == value).unwrap_or_else(|| {
                seen.push(value.to_owned());
                seen.len() - 1
            });
            format!("{kind}{at}")
        };
        let cells: Vec<String> = variables
            .iter()
            .map(|v| {
                let Some(term) = solution.get(v) else {
                    return "UNDEF".to_owned();
                };
                let cell = if open { by_value(term) } else { term.clone() }.to_string();
                let number = matches!(term, Term::Literal(l) if l.datatype().as_str() == xsd::DOUBLE.as_str());
                if matches!(term, Term::BlankNode(_)) {
                    name(&cell, "_:b")
                } else if number && drawn.iter().any(|d| d == v.as_str()) {
                    name(&cell, "n")
                } else {
                    uuid.replace_all(&cell, |found: &regex::Captures<'_>| name(&found[0], "u"))
                        .into_owned()
                }
            })
            .collect();
        out.push(cells.join("\t"));
    }
    out.sort();
    out
}

/// The [`AliasQuery`]s at the edges [`alias_query`] doesn't reach: a group keyed by a sum
/// nested up to the parser's limit and past it, beside a drawing alias and a plain one that
/// the `HAVING` reads; the same with a condition on the key beside them, and with a
/// subquery whose own `HAVING` reads a drawing alias around the sum; a `HAVING` whose
/// conditions on the key, a drawing alias and a plain one stand beside a last one at the
/// parser's limit, and one past it; chains of aliases, each naming the one before, from
/// a drawing call, read at their end; and chains of aliases, each the one before plus one,
/// read at their end, of lengths around the longest that written out nests within the
/// limit.
fn alias_queries_at_the_edges() -> Vec<AliasQuery> {
    let limit = nrese_sparql_syntax::DEFAULT_MAX_NESTING;
    let parser = SparqlParser::new();
    let at_limit =
        |query: &dyn Fn(usize) -> String| largest(|n| parser.parse_query(&query(n)).is_ok());
    let ones = |n: usize| vec!["1"; n].join(" + ");
    let select = "SELECT ?g (BNODE() AS ?b) (1 AS ?n) WHERE";
    let mut cases = Vec::new();
    let mut edge = |query: &dyn Fn(&[&str]) -> String| {
        cases.push(AliasQuery {
            text: query(&["?b", "?n", "?ib"]),
            written: query(&["BNODE()", "1", "BNODE()"]),
            compared: true,
            drawn: vec!["b".to_owned()],
        });
    };
    let keyed = |n: usize, a: &[&str]| {
        format!(
            "{select} {{ BIND({} AS ?g) }} GROUP BY ?g HAVING (?g > 0) (isBlank({})) ({} = 1)",
            ones(n),
            a[0],
            a[1]
        )
    };
    let n = at_limit(&|n: usize| keyed(n, &["?b", "?n"]));
    for n in [n, n + 1] {
        edge(&|a: &[&str]| keyed(n, a));
    }
    let nested = |n: usize, a: &[&str]| {
        format!(
            "{select} {{ {{ SELECT ?g (BNODE() AS ?ib) WHERE {{ BIND({} AS ?g) }} GROUP BY ?g HAVING (isBlank({})) }} }} GROUP BY ?g HAVING (?g > 0) (isBlank({})) ({} = 1)",
            ones(n),
            a[2],
            a[0],
            a[1]
        )
    };
    let n = at_limit(&|n: usize| nested(n, &["?b", "?n", "?ib"]));
    for n in [n - 1, n, n + 1] {
        edge(&|a: &[&str]| nested(n, a));
    }
    let last = |n: usize, a: &[&str]| {
        format!(
            "{select} {{ BIND(1 AS ?g) }} GROUP BY ?g HAVING (?g = 1) (isBlank({})) ({plain} = 1) ({plain} = 1) ({plain}{} = 1)",
            a[0],
            " + 0".repeat(n),
            plain = a[1]
        )
    };
    let n = at_limit(&|n: usize| last(n, &["?b", "?n"]));
    for n in [n, n + 1] {
        edge(&|a: &[&str]| last(n, a));
    }
    for terms in limit - 28..=limit + 1 {
        let sum = vec!["1"; terms].join(" + ");
        let query = |having: &str| {
            format!(
                "SELECT ?g (BNODE() AS ?b) (1 AS ?n) WHERE {{ BIND({sum} AS ?g) }} GROUP BY ?g HAVING ({having})"
            )
        };
        cases.push(AliasQuery {
            text: query("isBlank(?b) && ?n = 1"),
            written: query("isBlank(BNODE()) && 1 = 1"),
            compared: true,
            drawn: vec!["b".to_owned()],
        });
    }
    for length in [1, 2, 8, 64] {
        let chain: String = (1..=length)
            .map(|i| format!(" (?y{} AS ?y{i})", i - 1))
            .collect();
        let query = |having: &str| {
            format!(
                "SELECT ?a (STRUUID() AS ?y0){chain} WHERE {{ ?a <{EX}p0> ?b }} GROUP BY ?a HAVING ({having})"
            )
        };
        cases.push(AliasQuery {
            text: query(&format!("STRLEN(?y{length}) > 0")),
            written: query("STRLEN(STRUUID()) > 0"),
            compared: true,
            drawn: (0..=length).map(|i| format!("y{i}")).collect(),
        });
    }
    let plus = |length: usize| {
        let chain: String = (1..=length)
            .map(|i| format!(" (?y{} + 1 AS ?y{i})", i - 1))
            .collect();
        let query = |having: &str| {
            format!(
                "SELECT ?a (STRLEN(STR(?a)) AS ?y0){chain} WHERE {{ ?a <{EX}p0> ?b }} GROUP BY ?a HAVING ({having})"
            )
        };
        AliasQuery {
            text: query(&format!("?y{length} > 0")),
            written: query(&format!("STRLEN(STR(?a)){} > 0", " + 1".repeat(length))),
            compared: true,
            drawn: Vec::new(),
        }
    };
    let longest = largest(|length| written_within_the_limit(&plus(length).written));
    for length in longest - 2..=longest + 2 {
        cases.push(plus(length));
    }
    cases
}

/// Whether `written` (an [`AliasQuery`]'s) nests within the parser's limit as its algebra
/// stands: what the rewrite builds of the aliases it writes out.
fn written_within_the_limit(written: &str) -> bool {
    use nrese_sparql_syntax::Query;
    let unlimited = SparqlParser::new().with_max_nesting(usize::MAX);
    unlimited.parse_query(written).is_ok_and(|query| {
        let (Query::Select { pattern, .. }
        | Query::Construct { pattern, .. }
        | Query::Describe { pattern, .. }
        | Query::Ask { pattern, .. }) = &query;
        pattern.depth() <= nrese_sparql_syntax::DEFAULT_MAX_NESTING
    })
}

/// A case's answers ([`rows_with_drawn_values`]): the native one, the reference's for its
/// written form if it is compared, whether it runs natively, and whether its written form
/// nests within the parser's limit ([`written_within_the_limit`]). A query is read if that
/// one is, and refused, answering as one row, "error", if not; the reference answers so
/// too. If `strict`, a query read or refused otherwise is the generator's fault.
fn alias_answers(
    snapshot: &nrese_engine::Snapshot,
    case: &AliasQuery,
    strict: bool,
) -> (Vec<String>, Option<Vec<String>>, bool, bool) {
    let fits = written_within_the_limit(&case.written);
    let open = has_extremes(&case.text);
    let (native, natively) = match nrese_sparql::compat::parse_query(&case.text, None) {
        Ok(query) => {
            assert!(!strict || fits, "read past the limit: {}", case.text);
            let answer = evaluate_query(snapshot, &query, &QueryOptions::default());
            let rows = rows_with_drawn_values(answer, &case.drawn, open);
            (rows, runs_natively(&query))
        }
        Err(error) => {
            assert!(!strict || !fits, "{error}: {}", case.text);
            (vec!["error".to_owned()], true)
        }
    };
    let unlimited = SparqlParser::new().with_max_nesting(usize::MAX);
    let expected = case.compared.then(|| match fits {
        true => {
            let query = unlimited.parse_query(&case.written).expect("parsed");
            let answer = reference(snapshot, &query, &QueryOptions::default());
            rows_with_drawn_values(answer, &case.drawn, open)
        }
        false => vec!["error".to_owned()],
    });
    (native, expected, natively, fits)
}

/// Writes a case to an alias dump: its line and whether its written form nests within the
/// limit, then its native rows and its reference rows.
fn dump_alias_case(
    written: &mut String,
    id: &str,
    case: &AliasQuery,
    fits: bool,
    native: &[String],
    expected: Option<&[String]>,
) {
    written.push_str(&format!("case {id}\t{}\n", case.text));
    let within = if fits { "within" } else { "past" };
    written.push_str(&format!("written\t{within}\n"));
    for row in native {
        written.push_str(&format!("native\t{row}\n"));
    }
    for row in expected.into_iter().flatten() {
        written.push_str(&format!("reference\t{row}\n"));
    }
}

/// Spec: a `HAVING` that reads `SELECT` aliases answers as the standard answers the query
/// with each alias written out as the expression it names ([`alias_query`]); drawn values
/// agree in what the standard decides for them. Queries the reference can't evaluate (a
/// `SERVICE` beside the group) are answered all the same, and those the native evaluator
/// refuses (the group counted in an aggregate's `EXISTS`) are read. A query is read exactly
/// where its aliases written out nest within the parser's limit, and refused where they nest
/// past it ([`alias_answers`]). Each query is also padded ([`Pad`]) to exactly the parser's
/// limit, where it is answered as the reference answers it if written out it nests within
/// the limit, and refused if not, and one past it, where it is refused. Then the edges
/// ([`alias_queries_at_the_edges`]), the same way.
/// With `NRESE_ALIAS_DUMP=<file>`, each query's answers, and the reference's, are written
/// there instead of compared, for a comparison with another build's. The queries run on a
/// thread as large as the long chains' test gives them: what the server's stack holds is
/// the depth tests' to show.
#[test]
fn seeded_grouped_queries_with_aliases_answer_as_the_reference() {
    let stack = if cfg!(debug_assertions) {
        16 << 20
    } else {
        2 << 20
    };
    let rng = Rng::seeded(20_261_206);
    let run = std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || grouped_queries_with_aliases(rng))
        .expect("a thread")
        .join();
    if let Err(panic) = run {
        std::panic::resume_unwind(panic);
    }
}

/// [`seeded_grouped_queries_with_aliases_answer_as_the_reference`], on its thread.
fn grouped_queries_with_aliases(mut rng: Rng) {
    use nrese_engine::vector::{DATATYPE, lexical};
    let parser = SparqlParser::new();
    let dump = std::env::var_os("NRESE_ALIAS_DUMP").map(PathBuf::from);
    let mut written = String::new();
    let (mut answered, mut compared, mut drawing, mut with_solutions, mut fallbacks) =
        (0, 0, 0, 0, 0);
    let covered = |compared: usize, drawing: usize, with_solutions: usize, fallbacks: usize| {
        with_solutions * 4 > compared && drawing * 4 > compared && fallbacks * 5 < compared
    };
    let datasets = cases(40, 400);
    for dataset_case in 0.. {
        if !draws_on(
            dataset_case,
            datasets,
            covered(compared, drawing, with_solutions, fallbacks),
        ) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        for item in 0..6 {
            let vector = [rng.below(5) as f32, rng.below(5) as f32];
            tx.insert(
                Quad::new(
                    ex(&format!("e{item}")),
                    ex("embedding"),
                    Literal::new_typed_literal(
                        lexical(&vector),
                        nrese_rdf::Datatype::new(NamedNode::new_unchecked(DATATYPE)).unwrap(),
                    ),
                    GraphName::DefaultGraph,
                )
                .as_ref(),
            );
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..25 {
            let drawn_from = rng.0;
            let case = alias_query(&mut rng);
            let (native, expected, natively, fits) = alias_answers(&snapshot, &case, true);
            answered += 1;
            let id = format!("{dataset_case}.{query_case}");
            if dump.is_some() {
                dump_alias_case(&mut written, &id, &case, fits, &native, expected.as_deref());
            } else if let Some(expected) = &expected {
                let context = format!("dataset {dataset_case}, query {query_case}: {}", case.text);
                assert_same_rows(&native, expected, &context);
            }
            // The same query padded to the parser's limit, and one past it.
            let padded = |terms: usize| {
                let pad = Pad {
                    at: query_case,
                    terms,
                };
                alias_query_padded(&mut Rng(drawn_from), Some(pad))
            };
            let terms = largest(|terms| parser.parse_query(&padded(terms).text).is_ok());
            assert!(terms > 0, "no pad fits: {}", padded(1).text);
            let at_limit = padded(terms);
            let past = AliasQuery {
                compared: false,
                ..padded(terms + 1)
            };
            // Read or refused otherwise at the limit: the test fails, or the dump shows it.
            let strict = dump.is_none();
            let (native, expected, _, fits) = alias_answers(&snapshot, &at_limit, strict);
            let (refused, _, _, past_fits) = alias_answers(&snapshot, &past, false);
            answered += 2;
            if dump.is_some() {
                let limit = format!("{id}.limit");
                dump_alias_case(
                    &mut written,
                    &limit,
                    &at_limit,
                    fits,
                    &native,
                    expected.as_deref(),
                );
                let past_id = format!("{id}.past");
                dump_alias_case(&mut written, &past_id, &past, past_fits, &refused, None);
            } else {
                if let Some(expected) = &expected {
                    let context = format!("query {id} at the limit: {}", at_limit.text);
                    assert_same_rows(&native, expected, &context);
                }
                assert_eq!(
                    refused,
                    ["error"],
                    "query {id} past the limit: {}",
                    past.text
                );
            }
            if let Some(expected) = expected {
                compared += 1;
                fallbacks += usize::from(!natively);
                let draws = ["UUID()", "BNODE(", "RAND()"];
                drawing += usize::from(draws.iter().any(|call| case.text.contains(call)));
                with_solutions += usize::from(!expected.is_empty() && expected[0] != "error");
            }
        }
    }
    // The edges the generator doesn't reach, on a dataset of their own.
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (s, o) in [("e0", "e1"), ("e1", "e2"), ("e0", "e2")] {
        tx.insert(Quad::new(ex(s), ex("p0"), ex(o), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for (edge, case) in alias_queries_at_the_edges().iter().enumerate() {
        let (native, expected, _, fits) = alias_answers(&snapshot, case, false);
        let expected = expected.expect("compared");
        answered += 1;
        if dump.is_some() {
            dump_alias_case(
                &mut written,
                &format!("edge.{edge}"),
                case,
                fits,
                &native,
                Some(&expected),
            );
        } else {
            assert_same_rows(&native, &expected, &format!("edge {edge}: {}", case.text));
        }
    }
    if let Some(dump) = dump {
        std::fs::write(&dump, written).unwrap();
    }
    println!(
        "{answered} answered, {compared} compared with the reference, {drawing} of them drawing"
    );
    assert!(
        covered(compared, drawing, with_solutions, fallbacks),
        "{answered} answered, {compared} compared, {drawing} drawing, {with_solutions} with solutions, {fallbacks} not native"
    );
}

/// A query whose consumer ignores duplicate rows (`SELECT DISTINCT`, or a group of
/// `DISTINCT`, `MIN`, `MAX` and `SAMPLE` aggregates) over `?a <p> ?b` and OPTIONALs that
/// are independent of each other, depend on each other, carry conditions, paths and
/// BINDs. Some queries mix in an aggregate that does count duplicates, which switches the
/// set evaluation off. Returns the query and whether its results depend on the order of
/// the rows (`GROUP_CONCAT`, `SAMPLE`).
pub(crate) fn set_query(rng: &mut Rng) -> (String, bool) {
    set_query_in(rng, PathShapes::Plain)
}

/// [`set_query`]; with the mixed shapes, a part may also be one of [`MIXED_PATHS`] beside a
/// union, OPTIONAL or VALUES input (a further draw: the plain draws stay as they were).
pub(crate) fn set_query_in(rng: &mut Rng, shapes: PathShapes) -> (String, bool) {
    let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
    let mut pattern = format!("?a {} ?b .", p(rng));
    for _ in 0..1 + rng.below(3) {
        let (p1, p2) = (p(rng), p(rng));
        if shapes == PathShapes::Mixed && rng.below(2) == 0 {
            pattern.push(' ');
            pattern.push_str(&mixed_part(rng).0);
            continue;
        }
        pattern.push_str(&match rng.below(9) {
            0 | 1 => format!(" OPTIONAL {{ ?a {p1} ?c }}"),
            2 => format!(" OPTIONAL {{ ?a {p1} ?d }}"),
            3 => format!(" OPTIONAL {{ ?a {p1} ?d FILTER(?d != ?b) }}"),
            4 => format!(" OPTIONAL {{ ?b {p1} ?e }}"),
            // Depends on an earlier OPTIONAL's variable, if there is one.
            5 => format!(" OPTIONAL {{ ?a {p1} ?c . ?a {p2} ?g }}"),
            6 => format!(" OPTIONAL {{ ?a ({p1}|{p2})+ ?e }}"),
            7 => format!(" OPTIONAL {{ ?a {p1} ?d BIND(STR(?d) AS ?h) }}"),
            _ => format!(" ?a {p1} ?g ."),
        });
    }
    // A filter that must stay above the OPTIONALs, on variables nothing else may need.
    match rng.below(6) {
        0 => pattern.push_str(" FILTER(!BOUND(?c) || ?c != ?b)"),
        1 => pattern.push_str(" FILTER(!BOUND(?d) || isLiteral(?d))"),
        _ => {}
    }
    if rng.below(4) == 0 {
        pattern.push_str(" BIND(STRLEN(STR(?b)) AS ?len)");
    }
    if rng.below(4) == 0 {
        return (
            format!(
                "SELECT DISTINCT {} WHERE {{ {pattern} }}",
                rng.pick(&["?a ?c", "?a ?d ?e", "?b", "?a ?len", "?c ?d", "?a ?h ?g"])
            ),
            false,
        );
    }
    let keys = *rng.pick(&["?a", "?a ?b", "?b", "?a ?c", "?len ?a"]);
    let mut ordered = false;
    let aggregates: Vec<String> = (0..1 + rng.below(3))
        .map(|i| {
            let aggregate = match rng.below(17) {
                0 | 1 => "COUNT(DISTINCT ?c)",
                2 | 3 => "COUNT(DISTINCT ?d)",
                4 => "COUNT(DISTINCT ?e)",
                5 => "MIN(?c)",
                6 => "MAX(?d)",
                7 => "MAX(STR(?e))",
                8 => "COUNT(DISTINCT ?g)",
                // DISTINCT is over terms ("03" and "3" are two), the sum over values.
                9 => "SUM(DISTINCT ?d)",
                // Over two OPTIONALs at once, with the argument free of errors, and
                // failing in every row where a side is unbound (errors are dropped, so a
                // group of only errors counts 0).
                10 => {
                    "COUNT(DISTINCT CONCAT(COALESCE(STR(?c), \"-\"), \"/\", COALESCE(STR(?d), \"-\")))"
                }
                16 => "COUNT(DISTINCT CONCAT(STR(?c), \"/\", STR(?d)))",
                11 => "MIN(?h)",
                12 => {
                    ordered = true;
                    "GROUP_CONCAT(DISTINCT STR(?c); separator=\"|\")"
                }
                13 => {
                    ordered = true;
                    "SAMPLE(?d)"
                }
                // These count duplicates: the whole group is evaluated as written.
                14 => "COUNT(?c)",
                _ => "COUNT(*)",
            };
            format!("({aggregate} AS ?x{i})")
        })
        .collect();
    let having = match rng.below(5) {
        0 => " HAVING (COUNT(DISTINCT ?c) > 1)",
        1 => " HAVING (MIN(?c) != MAX(?c) || COUNT(DISTINCT ?d) = 0)",
        _ => "",
    };
    (
        format!(
            "SELECT {keys} {} WHERE {{ {pattern} }} GROUP BY {keys}{having}",
            aggregates.join(" ")
        ),
        ordered,
    )
}

/// A fixture's size: `default`, or the line's `full` one with `NRESE_CHECK_TIER=nightly`.
fn size(default: usize, full: usize) -> usize {
    if crate::support::nightly() {
        full
    } else {
        default
    }
}

/// A random test's count: `default` for pinned witnesses, or `full` for a full draw.
fn cases(default: usize, full: usize) -> usize {
    if pinned_cases() { default } else { full }
}

/// Replay pinned witnesses when the tier is unset or `landing`, with no seed or count
/// (`NRESE_FUZZ_SEED` and `NRESE_FUZZ_CASES`).
fn pinned_cases() -> bool {
    !crate::support::nightly()
        && std::env::var_os("NRESE_FUZZ_CASES").is_none()
        && !nrese_seed::is_given()
}

/// Set evaluation (`native/sets.rs`): queries whose consumers ignore duplicates give the
/// results of the same queries evaluated as written, and the reference evaluator's. Order-dependent
/// results (`GROUP_CONCAT`, `SAMPLE`) are compared with the as-written evaluation only:
/// `SAMPLE`'s column left out, `GROUP_CONCAT`'s parts sorted (the planner may join in
/// another order than as written, and SPARQL leaves the order of concatenation open; seed
/// 2051 of the fuzz campaign). Mutation-checked.
#[test]
fn seeded_duplicate_insensitive_queries_equal_both_evaluations() {
    let mut rng = Rng::seeded(20_261_003);
    let (mut checked, mut with_solutions) = (0, 0);
    let as_written = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    let covered = |checked: usize, with_solutions: usize| with_solutions * 4 > checked * 3;
    for dataset_case in 0.. {
        if !draws_on(dataset_case, 60, covered(checked, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..60 {
            let (text, order_dependent) = set_query(&mut rng);
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let context = format!("dataset {dataset_case}, query {query_case}: {text}");
            // One native evaluation, compared both ways: with the as-written one, and up
            // to equal values with the reference.
            let open = has_extremes(&text);
            let (native, native_by_value) = rows_both_ways(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                open,
            );
            let plain = rows(
                evaluate_query(&snapshot, &query, &as_written).unwrap(),
                false,
            );
            // SAMPLE may pick any value of its group, and two plans may visit the rows in
            // another order: its columns are left out of the comparison.
            let samples = sample_columns(&text, &variables(&snapshot, &query));
            let (native_rows, plain_rows) = (
                without_columns(&native, &samples),
                without_columns(&plain, &samples),
            );
            let (native_rows, plain_rows) = match text.contains("GROUP_CONCAT") {
                true => (
                    concatenations_sorted(&native_rows, '|'),
                    concatenations_sorted(&plain_rows, '|'),
                ),
                false => (native_rows, plain_rows),
            };
            assert_same_rows(
                &native_rows,
                &plain_rows,
                &format!("against as written: {context}"),
            );
            if !order_dependent {
                let expected = rows_up_to_equal_values(
                    reference(&snapshot, &query, &oracle).unwrap(),
                    false,
                    open,
                );
                assert_same_rows(&native_by_value, &expected, &context);
            }
            checked += 1;
            with_solutions += usize::from(!native.is_empty());
        }
    }
    assert!(
        covered(checked, with_solutions),
        "only {with_solutions} of {checked} queries have solutions"
    );
}

/// A query of [`seeded_mixed_sequence_paths_equal_three_evaluations`] and how its rows compare.
#[derive(Clone)]
struct Drawn {
    text: String,
    /// The generator; for [`mixed_query`], with its shape, neighbour and consumer.
    source: String,
    /// ORDER BY covers every projected variable: the rows compare as sequences.
    ordered: bool,
    /// `GROUP_CONCAT` or `SAMPLE`: compared with the as-written evaluation only.
    order_dependent: bool,
    /// `REDUCED`: any count of each row between one and all, so compared as sets.
    reduced: bool,
}

/// A group of [`mixed_part`] (after `?a <p> ?b` in half the cases, nested in a quarter)
/// under one consumer: `DISTINCT` (projected, with the path's end, and `*`), `REDUCED`,
/// `ORDER BY`, `GROUP BY` without aggregates and with `COUNT(DISTINCT)`, `MIN` or
/// `COUNT(*)`, `ASK`, `MINUS`, `FILTER (NOT) EXISTS` sharing `?a` with the outer row, a
/// subquery (plain, `DISTINCT`, grouped), an `OPTIONAL` under `DISTINCT`, a query-level
/// `VALUES`, `GRAPH ?gr` (around the group, or a `DISTINCT` subquery), `GRAPH <g0>` around
/// a `DISTINCT` subquery, `FROM <g0>`, or none.
fn mixed_query(rng: &mut Rng) -> Drawn {
    let p = format!("<{EX}p{}>", rng.below(4));
    let (part, shape, neighbour) = mixed_part(rng);
    let group = match rng.below(2) {
        0 => format!("?a {p} ?b . {part}"),
        _ => part,
    };
    // A nested group: `{ { … } }` as the whole pattern.
    let nested = rng.below(4) == 0;
    let group = match nested {
        true => format!("{{ {{ {group} }} }}"),
        false => group,
    };
    let q = format!("<{EX}p{}>", rng.below(4));
    let (consumer, text) = match rng.below(25) {
        0 => (
            "distinct",
            format!("SELECT DISTINCT ?a WHERE {{ {group} }}"),
        ),
        1 => (
            "distinct-star",
            format!("SELECT DISTINCT * WHERE {{ {group} }}"),
        ),
        2 => ("reduced", format!("SELECT REDUCED ?a WHERE {{ {group} }}")),
        3 => (
            "order-by",
            format!("SELECT ?a ?c WHERE {{ {group} }} ORDER BY ?a ?c"),
        ),
        4 => (
            "distinct-order-by",
            format!("SELECT DISTINCT ?a ?c WHERE {{ {group} }} ORDER BY ?c DESC(?a)"),
        ),
        5 => (
            "group-by",
            format!("SELECT ?a WHERE {{ {group} }} GROUP BY ?a"),
        ),
        6 => (
            "count-distinct",
            format!("SELECT ?a (COUNT(DISTINCT ?c) AS ?n) WHERE {{ {group} }} GROUP BY ?a"),
        ),
        7 => (
            "min",
            format!("SELECT ?a (MIN(?c) AS ?n) WHERE {{ {group} }} GROUP BY ?a"),
        ),
        8 => (
            "count-distinct-one-group",
            format!("SELECT (COUNT(DISTINCT ?a) AS ?n) WHERE {{ {group} }}"),
        ),
        9 => (
            "count-star",
            format!("SELECT ?a (COUNT(*) AS ?n) WHERE {{ {group} }} GROUP BY ?a"),
        ),
        10 => ("ask", format!("ASK {{ {group} }}")),
        11 => (
            "minus",
            format!("SELECT * WHERE {{ ?a {q} ?b MINUS {{ {group} }} }}"),
        ),
        12 => (
            "exists",
            format!("SELECT * WHERE {{ ?a {q} ?b FILTER EXISTS {{ {group} }} }}"),
        ),
        13 => (
            "not-exists",
            format!("SELECT * WHERE {{ ?a {q} ?b FILTER NOT EXISTS {{ {group} }} }}"),
        ),
        14 => (
            "subquery-distinct",
            format!("SELECT * WHERE {{ ?a {q} ?b {{ SELECT DISTINCT ?a WHERE {{ {group} }} }} }}"),
        ),
        15 => (
            "subquery",
            format!("SELECT * WHERE {{ ?a {q} ?b {{ SELECT ?a WHERE {{ {group} }} }} }}"),
        ),
        16 => (
            "optional-under-distinct",
            format!("SELECT DISTINCT ?a ?c WHERE {{ ?a {q} ?b OPTIONAL {{ {group} }} }}"),
        ),
        17 => (
            "distinct-with-end",
            format!("SELECT DISTINCT ?a ?c WHERE {{ {group} }}"),
        ),
        18 => (
            "query-values",
            format!(
                "SELECT DISTINCT ?a WHERE {{ {group} }} VALUES ?a {{ <{EX}e{}> <{EX}e{}> }}",
                rng.below(6),
                rng.below(6)
            ),
        ),
        19 => (
            "graph-variable",
            format!("SELECT DISTINCT ?gr ?a WHERE {{ GRAPH ?gr {{ {group} }} }}"),
        ),
        20 => (
            "graph-variable-subquery-distinct",
            format!(
                "SELECT ?gr ?a WHERE {{ GRAPH ?gr {{ SELECT DISTINCT ?a WHERE {{ {group} }} }} }}"
            ),
        ),
        21 => (
            "graph-named-subquery-distinct",
            format!(
                "SELECT ?a WHERE {{ GRAPH <{EX}g0> {{ SELECT DISTINCT ?a WHERE {{ {group} }} }} }}"
            ),
        ),
        22 => (
            "from-distinct",
            format!("SELECT DISTINCT ?a FROM <{EX}g0> WHERE {{ {group} }}"),
        ),
        23 => (
            "subquery-grouped",
            format!(
                "SELECT * WHERE {{ ?a {q} ?b {{ SELECT ?a WHERE {{ {group} }} GROUP BY ?a }} }}"
            ),
        ),
        _ => ("plain", format!("SELECT * WHERE {{ {group} }}")),
    };
    Drawn {
        text,
        source: format!(
            "mixed_query | {} | {neighbour}{} | {consumer}",
            MIXED_PATHS[shape].0,
            if nested { " (nested)" } else { "" }
        ),
        ordered: consumer.ends_with("order-by"),
        order_dependent: false,
        reduced: consumer == "reduced",
    }
}

/// `?a <q> ?b OPTIONAL { … }` around a group of [`mixed_part`] (after `?a <p> ?c` in half
/// the cases), under `DISTINCT`, `REDUCED`, `GROUP BY` without aggregates and with
/// `COUNT(DISTINCT)` or `MIN`, `COUNT(DISTINCT)` over one group, `ASK`, `FILTER EXISTS`
/// sharing `?a` with the outer row, a `DISTINCT` subquery, or a plain subquery.
fn optional_query(rng: &mut Rng) -> Drawn {
    let p = format!("<{EX}p{}>", rng.below(4));
    let q = format!("<{EX}p{}>", rng.below(4));
    let (part, shape, neighbour) = mixed_part(rng);
    let inner = match rng.below(2) {
        0 => format!("?a {p} ?c . {part}"),
        _ => part,
    };
    let group = format!("?a {q} ?b OPTIONAL {{ {inner} }}");
    let r = format!("<{EX}p{}>", rng.below(4));
    let (consumer, text) = match rng.below(10) {
        0 => (
            "distinct",
            format!("SELECT DISTINCT ?a ?c WHERE {{ {group} }}"),
        ),
        1 => (
            "reduced",
            format!("SELECT REDUCED ?a ?c WHERE {{ {group} }}"),
        ),
        2 => (
            "group-by",
            format!("SELECT ?a WHERE {{ {group} }} GROUP BY ?a"),
        ),
        3 => (
            "count-distinct",
            format!("SELECT ?a (COUNT(DISTINCT ?c) AS ?n) WHERE {{ {group} }} GROUP BY ?a"),
        ),
        4 => (
            "min",
            format!("SELECT ?a (MIN(?c) AS ?n) WHERE {{ {group} }} GROUP BY ?a"),
        ),
        5 => (
            "count-distinct-one-group",
            format!("SELECT (COUNT(DISTINCT ?c) AS ?n) WHERE {{ {group} }}"),
        ),
        6 => ("ask", format!("ASK {{ {group} }}")),
        7 => (
            "exists",
            format!("SELECT * WHERE {{ ?a {r} ?d FILTER EXISTS {{ {group} }} }}"),
        ),
        8 => (
            "subquery-distinct",
            format!(
                "SELECT * WHERE {{ ?a {r} ?d {{ SELECT DISTINCT ?a ?c WHERE {{ {group} }} }} }}"
            ),
        ),
        _ => (
            "subquery",
            format!("SELECT * WHERE {{ ?a {r} ?d {{ SELECT ?a ?c WHERE {{ {group} }} }} }}"),
        ),
    };
    Drawn {
        text,
        source: format!(
            "optional_query | {} | {neighbour} | {consumer}",
            MIXED_PATHS[shape].0
        ),
        ordered: false,
        order_dependent: false,
        reduced: consumer == "reduced",
    }
}

/// One evaluation's rows, or its error (a failed evaluation, a failed row, or a panic).
type Rows = Result<Vec<String>, String>;

/// Whether two evaluations agree: [`rows_agree`], or both fail.
fn answers_agree(a: &Rows, b: &Rows, text: &str) -> bool {
    match (a, b) {
        (Ok(a), Ok(b)) => rows_agree(a, b, text),
        (Err(_), Err(_)) => true,
        _ => false,
    }
}

/// The rows of one query evaluated natively, as written, and by the reference evaluator.
struct Answers {
    native: Rows,
    /// Native's error is [`QueryEvaluationError::MemoryLimit`] (at evaluation or while its
    /// rows are read): its type, never its text.
    native_refused_for_memory: bool,
    as_written: Rows,
    /// `None` for order-dependent results.
    reference: Option<Rows>,
}

impl Answers {
    fn agree(&self, text: &str) -> bool {
        answers_agree(&self.native, &self.as_written, text)
            && self.reference.as_ref().is_none_or(|reference| {
                answers_agree(&self.native, reference, text)
                    && answers_agree(&self.as_written, reference, text)
            })
    }

    /// As written answered, and the reference, where it judges, agrees with it.
    fn others_agree(&self, text: &str) -> bool {
        self.as_written.is_ok()
            && (self.reference.as_ref()).is_none_or(|r| answers_agree(&self.as_written, r, text))
    }

    /// Every evaluation failed.
    fn all_fail(&self) -> bool {
        self.native.is_err()
            && self.as_written.is_err()
            && self.reference.as_ref().is_none_or(Result::is_err)
    }

    /// The evaluation whose rows differ from the two others' (which agree).
    fn odd(&self, text: &str) -> &'static str {
        let Some(reference) = &self.reference else {
            return "native or as-written";
        };
        match (
            answers_agree(&self.native, &self.as_written, text),
            answers_agree(&self.native, reference, text),
            answers_agree(&self.as_written, reference, text),
        ) {
            (false, false, true) => "native",
            (false, true, false) => "as-written",
            (true, false, false) => "reference",
            (true, true, true) => "none",
            _ => "all three",
        }
    }
}

/// `f`'s rows, with a panic as its error.
fn caught(f: impl FnOnce() -> Rows) -> Rows {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|panic| {
        Err(panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default())
    })
}

/// `drawn`'s three answers under `setting`, each evaluation on its own (one's error doesn't
/// hide the others') and within `budget_mib` of memory.
fn three_answers(
    snapshot: &nrese_engine::Snapshot,
    query: &nrese_sparql_syntax::Query,
    drawn: &Drawn,
    setting: Setting,
    budget_mib: usize,
) -> Answers {
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(budget_mib << 20), None),
            ..Default::default()
        },
        ..setting.options()
    };
    let as_written = QueryOptions {
        as_written: true,
        ..options.clone()
    };
    let open = has_extremes(&drawn.text);
    // With `NRESE_DIFF_TRACE`, each evaluation is named before it starts (to find one that
    // doesn't end).
    let trace = |what: &str| {
        if std::env::var_os("NRESE_DIFF_TRACE").is_some() {
            eprintln!("EVAL {what}: {}", drawn.text);
        }
    };
    let shaped = |rows: Rows| -> Rows {
        let mut rows = rows?;
        if drawn.order_dependent {
            let samples = sample_columns(&drawn.text, &variables(snapshot, query));
            rows = concatenations_sorted(&without_columns(&rows, &samples), '|');
        }
        if drawn.reduced {
            // Unordered rows are sorted: equal rows are neighbours.
            rows.dedup();
        }
        Ok(rows)
    };
    trace("native");
    let mut native_refused_for_memory = false;
    let native = shaped(caught(|| {
        evaluate_query(snapshot, query, &options)
            .and_then(|results| try_rows_with(results, drawn.ordered, drawn.ordered || open))
            .map_err(|e| {
                native_refused_for_memory = matches!(e, QueryEvaluationError::MemoryLimit(_));
                e.to_string()
            })
    }));
    trace("as written");
    let plain = shaped(caught(|| {
        let results = evaluate_query(snapshot, query, &as_written).map_err(|e| e.to_string())?;
        Ok(rows_up_to_equal_values(results, drawn.ordered, open))
    }));
    let expected = (!drawn.order_dependent && setting.reference_judges()).then(|| {
        trace("reference");
        shaped(caught(|| {
            let results = reference(snapshot, query, &options).map_err(|e| e.to_string())?;
            Ok(rows_up_to_equal_values(results, drawn.ordered, open))
        }))
    });
    Answers {
        native,
        native_refused_for_memory,
        as_written: plain,
        reference: expected,
    }
}

/// The variables and rows native gives for `text`, a drawn query with a LIMIT, within
/// [`BUDGET_MIB`], or why it gives none.
fn limited_part(
    snapshot: &nrese_engine::Snapshot,
    text: &str,
    setting: Setting,
) -> Result<(Vec<String>, Vec<String>), String> {
    let query = SparqlParser::new()
        .parse_query(text)
        .map_err(|e| e.to_string())?;
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(BUDGET_MIB << 20), None),
            ..Default::default()
        },
        ..setting.options()
    };
    let mut names = Vec::new();
    let rows = caught(|| {
        let results = evaluate_query(snapshot, &query, &options).map_err(|e| e.to_string())?;
        if let QueryResults::Solutions(solutions) = &results {
            names = (solutions.variables().iter())
                .map(|v| v.as_str().to_owned())
                .collect();
        }
        try_rows_with(results, false, false).map_err(|e| e.to_string())
    })?;
    Ok((names, rows))
}

/// The memory each evaluation of [`mixed_differential`] may hold.
const BUDGET_MIB: usize = 512;

/// At most this many cases of one run of [`mixed_differential`] may be the planner's known
/// fault ([`Verdict::Known`]): the most of one run measured over seeds 710001 to 710200 and
/// 1 to 217, 10 Dec 2026: at most 1 over seeds 710001 to 710200 and 1 to 60, 2 at one seed
/// over seeds 1 to 217.
const KNOWN_PER_RUN: usize = 2;

/// One case's verdict in [`mixed_differential`].
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Agree,
    /// The planner's known fault: native was refused for memory, the other two answered alike,
    /// and native's plan joins a group's triple patterns as one cross product that the
    /// group's paths link, where the planner leaves the group merged ([`chain_cross_product`];
    /// the shape, as text). Native has no rows here, so none is excused.
    Known(String),
    Disagree,
}

/// `answers`' verdict; `plan` (native's) is read only where native was refused for memory
/// and the other two answered alike.
fn verdict(
    answers: &Answers,
    plan: impl FnOnce() -> Option<Vec<PlannedStep>>,
    text: &str,
) -> Verdict {
    if answers.agree(text) {
        return Verdict::Agree;
    }
    if answers.native_refused_for_memory
        && answers.native.is_err()
        && answers.others_agree(text)
        && let Some(shape) = plan().as_deref().and_then(chain_cross_product)
    {
        return Verdict::Known(shape);
    }
    Verdict::Disagree
}

/// A known fault's case evaluated once more within a larger budget
/// (`NRESE_KNOWN_RECHECK_MIB`), in [`mixed_differential`].
#[derive(Debug, PartialEq, Eq)]
enum Recheck {
    /// Native was refused for memory again; as written answered and the reference, where it
    /// judges, agrees with it.
    RefusedAgain,
    /// Native answered, and all three agree.
    AnsweredAlike,
    /// Anything else, which fails the test: what went wrong.
    Fails(String),
}

/// `again`'s outcome: the recheck's three answers.
fn recheck_outcome(again: &Answers, text: &str) -> Recheck {
    if again.native_refused_for_memory && again.native.is_err() && again.others_agree(text) {
        Recheck::RefusedAgain
    } else if again.native.is_ok() && again.agree(text) {
        Recheck::AnsweredAlike
    } else if again.all_fail() {
        Recheck::Fails("all three failed".to_owned())
    } else {
        Recheck::Fails(format!("rows differ: {}", again.odd(text)))
    }
}

/// The first `bgp` in `steps` whose triple patterns fall in two or more groups sharing no
/// name (`?x`, `_:x`), two of which a `path` beside it (under its parent, or under the
/// filter's parent where the parent is its filter) links: as text. Only a `bgp` the planner
/// leaves merged counts: under `GRAPH ?var`, with a triple term, or in a join with an
/// `ORDER BY` inside.
fn chain_cross_product(steps: &[PlannedStep]) -> Option<String> {
    let parent = |i: usize| (0..i).rev().find(|&p| steps[p].depth < steps[i].depth);
    let children = |i: Option<usize>| i.map_or(vec![], |i| plan_children(steps, i));
    let below =
        |p: usize| (p + 1..steps.len()).take_while(move |&s| steps[s].depth > steps[p].depth);
    let merged = |i: usize| {
        let mut ancestors = std::iter::successors(parent(i), |&p| parent(p));
        let join = ancestors.clone().find(|&p| steps[p].operator == "join");
        ancestors.any(|p| steps[p].operator == "graph" && steps[p].detail.starts_with('?'))
            || below(i).any(|s| steps[s].detail.contains("<<"))
            || join.is_some_and(|j| below(j).any(|s| steps[s].operator == "order"))
    };
    for i in (0..steps.len()).filter(|&i| steps[i].operator == "bgp" && merged(i)) {
        let scans: Vec<BTreeSet<&str>> = (plan_children(steps, i).iter())
            .map(|&s| plan_names(&steps[s].detail))
            .collect();
        let group = components(&scans);
        let of = |name: Option<&&str>| {
            let name = *name?;
            Some(group[scans.iter().position(|s| s.contains(name))?])
        };
        let mut beside = children(parent(i));
        if let Some(p) = parent(i).filter(|&p| steps[p].operator == "filter") {
            beside.extend(children(parent(p)));
        }
        for c in beside.into_iter().filter(|&c| steps[c].operator == "path") {
            let words: Vec<&str> = steps[c].detail.split_whitespace().collect();
            if let (Some(a), Some(b)) = (of(words.first()), of(words.last()))
                && a != b
            {
                let (bgp, path) = (&steps[i].detail, &steps[c].detail);
                let groups = BTreeSet::from_iter(&group).len();
                return Some(format!(
                    "{bgp} in {groups} groups, two linked by the path {path}"
                ));
            }
        }
    }
    None
}

/// For each of `scans`, the least index of the scans it shares a name with, directly or
/// through others.
fn components(scans: &[BTreeSet<&str>]) -> Vec<usize> {
    let mut group: Vec<usize> = (0..scans.len()).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for a in 0..scans.len() {
            for b in a + 1..scans.len() {
                if group[a] != group[b] && !scans[a].is_disjoint(&scans[b]) {
                    let (from, to) = (group[a].max(group[b]), group[a].min(group[b]));
                    group
                        .iter_mut()
                        .filter(|g| **g == from)
                        .for_each(|g| *g = to);
                    changed = true;
                }
            }
        }
    }
    group
}

/// The variables and blank nodes a plan step's detail names.
fn plan_names(detail: &str) -> BTreeSet<&str> {
    (detail.split_whitespace())
        .filter(|w| w.starts_with('?') || w.starts_with("_:"))
        .collect()
}

/// The steps one level below step `i`, in order.
fn plan_children(steps: &[PlannedStep], i: usize) -> Vec<usize> {
    let depth = steps[i].depth;
    (i + 1..steps.len())
        .take_while(|&c| steps[c].depth > depth)
        .filter(|&c| steps[c].depth == depth + 1)
        .collect()
}

/// [`listed`], or the error.
fn listed_or_error(label: &str, rows: &Rows) -> String {
    match rows {
        Ok(rows) => listed(label, rows),
        Err(e) => format!("{label} (error): {}\n", e.replace('\n', " ")),
    }
}

/// Up to 40 rows, one per line, after their count.
fn listed(label: &str, rows: &[String]) -> String {
    let mut out = format!("{label} ({} rows):\n", rows.len());
    for row in rows.iter().take(40) {
        out.push_str(&format!("  {row}\n"));
    }
    out
}

const GEO: &str = "http://www.opengis.net/ont/geosparql#";

/// What a dataset of [`mixed_differential`] holds and is read with, besides its random
/// statements.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Setting {
    /// The defaults.
    Plain,
    /// The default graph is the merge of all graphs (`union_default_graph`).
    MergedDefaultGraph,
    /// `<p0>` and `<p1>` are GeoSPARQL's `sfWithin` and `sfContains`, in the data and in the
    /// queries, and six subjects have geometries (polygons and points): the relations are
    /// the stated ones and, by default, those computed from the geometries. The reference
    /// evaluator reads the stated ones only, so the native evaluation is compared with the
    /// as-written one.
    Spatial,
    /// [`Setting::Spatial`] with `geosparql_stated_only`: all three compared.
    SpatialStatedOnly,
    /// Two identity classes, the data closed under `owl:sameAs` (every fact replicated over
    /// each class, the `sameAs` relation complete), read with `equality_closed`.
    SameAs,
}

impl Setting {
    fn options(self) -> QueryOptions {
        let mut options = QueryOptions::default();
        match self {
            Setting::MergedDefaultGraph => options.union_default_graph = true,
            Setting::SpatialStatedOnly => options.geosparql_stated_only = true,
            Setting::SameAs => options.equality_closed = true,
            Setting::Plain | Setting::Spatial => {}
        }
        options
    }

    fn reference_judges(self) -> bool {
        self != Setting::Spatial
    }

    /// `text` as this setting's queries write it.
    fn text(self, text: &str) -> String {
        match self {
            Setting::Spatial | Setting::SpatialStatedOnly => text
                .replace(&format!("<{EX}p0>"), &format!("<{GEO}sfWithin>"))
                .replace(&format!("<{EX}p1>"), &format!("<{GEO}sfContains>")),
            _ => text.to_owned(),
        }
    }

    /// `quads` with what this setting adds to them.
    fn data(self, quads: Vec<Quad>, rng: &mut Rng) -> Vec<Quad> {
        let local = |subject: &nrese_rdf::NamedOrBlankNode| match subject {
            nrese_rdf::NamedOrBlankNode::NamedNode(n) => {
                n.as_str().strip_prefix(EX).map(str::to_owned)
            }
            _ => None,
        };
        match self {
            Setting::Plain | Setting::MergedDefaultGraph => quads,
            Setting::Spatial | Setting::SpatialStatedOnly => {
                let geo = |name: &str| NamedNode::new_unchecked(format!("{GEO}{name}"));
                let mut out: Vec<Quad> = quads
                    .into_iter()
                    .map(|q| {
                        let predicate = match q.predicate.as_str().strip_prefix(EX) {
                            Some("p0") => geo("sfWithin"),
                            Some("p1") => geo("sfContains"),
                            _ => q.predicate,
                        };
                        Quad::new(q.subject, predicate, q.object, q.graph_name)
                    })
                    .collect();
                // `e0` and `e1` polygons (squares of side 1 to 3), `e2` to `e5` points.
                for e in 0..6 {
                    let (x, y) = (rng.below(4), rng.below(4));
                    let wkt = match e {
                        0 | 1 => {
                            let s = 1 + rng.below(3);
                            let (x1, y1) = (x + s, y + s);
                            format!("POLYGON(({x} {y}, {x1} {y}, {x1} {y1}, {x} {y1}, {x} {y}))")
                        }
                        _ => format!("POINT({x}.5 {y}.5)"),
                    };
                    out.push(Quad::new(
                        ex(&format!("e{e}")),
                        geo("asWKT"),
                        Literal::new_typed_literal(wkt, nrese_rdf::vocab::geosparql::WKT_LITERAL),
                        GraphName::DefaultGraph,
                    ));
                }
                out
            }
            Setting::SameAs => {
                const CLASSES: [&[&str]; 2] = [&["e0", "e1"], &["e2", "e3"]];
                let class = |name: Option<String>| -> Option<&'static [&'static str]> {
                    let name = name?;
                    CLASSES.iter().copied().find(|c| c.contains(&name.as_str()))
                };
                let mut out: Vec<Quad> = Vec::new();
                for q in quads {
                    let subjects: Vec<nrese_rdf::NamedOrBlankNode> = match class(local(&q.subject))
                    {
                        Some(c) => c.iter().map(|n| ex(n).into()).collect(),
                        None => vec![q.subject.clone()],
                    };
                    let object_name = match &q.object {
                        Term::NamedNode(n) => n.as_str().strip_prefix(EX).map(str::to_owned),
                        _ => None,
                    };
                    let objects: Vec<Term> = match class(object_name) {
                        Some(c) => c.iter().map(|n| ex(n).into()).collect(),
                        None => vec![q.object.clone()],
                    };
                    for s in &subjects {
                        for o in &objects {
                            out.push(Quad::new(
                                s.clone(),
                                q.predicate.clone(),
                                o.clone(),
                                q.graph_name.clone(),
                            ));
                        }
                    }
                }
                let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
                for c in CLASSES {
                    for a in c {
                        for b in c {
                            out.push(Quad::new(
                                ex(a),
                                same_as.clone(),
                                ex(b),
                                GraphName::DefaultGraph,
                            ));
                        }
                    }
                }
                out
            }
        }
    }
}

/// [`MIXED_PATHS`] (sequences mixing a plain and a complex step, blank-node property lists,
/// labels across a path, `FILTER` or `BIND`; constant and variable ends) beside the inputs
/// of [`mixed_part`] and under every consumer of [`mixed_query`], over data spread across
/// the default graph and two named graphs: the native evaluation, the as-written one and the
/// reference evaluator's give the same rows, or all three fail, or the case is the planner's
/// known fault, at most [`KNOWN_PER_RUN`] a run ([`mixed_differential`]). Queries come from
/// [`random_query_in`] and [`set_query_in`] with the mixed shapes, from [`mixed_query`], and
/// from [`optional_query`] (the group under OPTIONAL).
#[test]
fn seeded_mixed_sequence_paths_equal_three_evaluations() {
    mixed_differential(20_261_208, &[Setting::Plain]);
}

/// [`seeded_mixed_sequence_paths_equal_three_evaluations`] over data and options that change how a
/// pattern is answered ([`Setting`]): GeoSPARQL relations computed from geometries (twice as
/// often as the others) and stated only, the merged default graph, and data closed under
/// `owl:sameAs`.
#[test]
fn seeded_mixed_sequence_paths_under_store_settings_equal_as_written() {
    mixed_differential(
        20_261_209,
        &[
            Setting::Spatial,
            Setting::MergedDefaultGraph,
            Setting::Spatial,
            Setting::SameAs,
            Setting::SpatialStatedOnly,
        ],
    );
}

/// The mixed differential from `base` (varied by `NRESE_FUZZ_SEED`), its datasets taking
/// `settings` in turn, each evaluation within [`BUDGET_MIB`]. Every disagreement is
/// collected before the test fails. With `NRESE_DIFF_COLLECT=<dir>`, each is written to
/// `<dir>/seed<S>.txt` with the three answers, and the three answers of the same query with
/// the paths' inner nodes named ([`named_keys`]); its dataset to `<dir>/seed<S>-d<N>.nq`.
///
/// The planner's known fault ([`Verdict::Known`]) is the one disagreement counted apart:
/// each case is printed as `KNOWN FAULT`, added to `<dir>/known-seed<S>.txt`, and more than
/// [`KNOWN_PER_RUN`] of them fail the test. With `NRESE_KNOWN_RECHECK_MIB=<n>`, each is
/// evaluated once more within `n` MiB, and any outcome but [`Recheck::RefusedAgain`] or
/// [`Recheck::AnsweredAlike`] ([`recheck_outcome`]) fails the test.
fn mixed_differential(base: u64, settings: &[Setting]) {
    let mut rng = Rng::seeded(base);
    let collect = std::env::var_os("NRESE_DIFF_COLLECT").map(PathBuf::from);
    let seed = nrese_seed::seed().map_or_else(String::new, |seed| seed.to_string());
    let recheck: Option<usize> = std::env::var("NRESE_KNOWN_RECHECK_MIB").ok().map(|mib| {
        mib.trim()
            .parse()
            .expect("NRESE_KNOWN_RECHECK_MIB is a number of MiB")
    });
    let (mut checked, mut with_solutions, mut fallbacks, mut all_fail) = (0, 0, 0, 0);
    let mut failures: Vec<String> = Vec::new();
    let (mut known, mut rechecked): (Vec<String>, usize) = (Vec::new(), 0);
    let mut records = String::new();
    for dataset_case in 0..cases(20, 60) {
        let setting = settings[dataset_case % settings.len()];
        // Half the statements in the default graph, a quarter in each of `<g0>` and `<g1>`.
        let quads: Vec<Quad> = random_dataset(&mut rng)
            .into_iter()
            .map(|q| match rng.below(4) {
                0 | 1 => q,
                g => Quad::new(
                    q.subject,
                    q.predicate,
                    q.object,
                    GraphName::NamedNode(ex(&format!("g{}", g - 2))),
                ),
            })
            .collect();
        let quads = setting.data(quads, &mut rng);
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in &quads {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let mut dataset_written = false;
        if std::env::var_os("NRESE_DIFF_TRACE").is_some() {
            eprintln!("DATASET {dataset_case}");
            for quad in &quads {
                eprintln!("  {quad} .");
            }
        }
        for query_case in 0..60 {
            let drawn = match rng.below(6) {
                0 => {
                    let (text, ordered) = random_query_in(&mut rng, PathShapes::Mixed);
                    Drawn {
                        text,
                        source: "random_query".to_owned(),
                        ordered,
                        order_dependent: false,
                        reduced: false,
                    }
                }
                1 => {
                    let (text, order_dependent) = set_query_in(&mut rng, PathShapes::Mixed);
                    Drawn {
                        text,
                        source: "set_query".to_owned(),
                        ordered: false,
                        order_dependent,
                        reduced: false,
                    }
                }
                2 | 3 => mixed_query(&mut rng),
                _ => optional_query(&mut rng),
            };
            // The named form is found in the generator's words, then both are put in the
            // setting's.
            let named = named_keys(&drawn.text);
            let drawn = Drawn {
                text: setting.text(&drawn.text),
                ..drawn
            };
            // LIMIT without ORDER BY may give any of the rows (one filtered triple, no
            // path): the random test checks those.
            if limited(&drawn.text).is_some() {
                continue;
            }
            let query = match SparqlParser::new().parse_query(&drawn.text) {
                Ok(query) => query,
                Err(e) => {
                    eprintln!("PARSE FAILURE seed {seed}: {e}: {}", drawn.text);
                    failures.push(format!("does not parse ({e}): {}", drawn.text));
                    continue;
                }
            };
            if !runs_natively(&query) {
                fallbacks += 1;
                continue;
            }
            checked += 1;
            let started = std::time::Instant::now();
            let answers = three_answers(&snapshot, &query, &drawn, setting, BUDGET_MIB);
            let seconds = started.elapsed().as_secs_f64();
            with_solutions += usize::from(answers.native.as_ref().is_ok_and(|r| !r.is_empty()));
            let context = format!("seed {seed}, dataset {dataset_case}, query {query_case}");
            let plan = || {
                Some(
                    plan_query(&snapshot, &query, &setting.options())
                        .ok()?
                        .steps,
                )
            };
            let mut failing = drawn.text.clone();
            match verdict(&answers, plan, &drawn.text) {
                Verdict::Agree => {
                    all_fail += usize::from(answers.all_fail());
                    let Ok(whole) = &answers.native else {
                        continue;
                    };
                    if drawn.ordered
                        || drawn.order_dependent
                        || drawn.reduced
                        || has_extremes(&drawn.text)
                        || variables(&snapshot, &query) == ["ASK"]
                    {
                        continue;
                    }
                    // Of an unordered answer a LIMIT may give any rows, as many as it says. It
                    // is written before a VALUES that ends the query.
                    let (limit, offset) = (1 + query_case % 5, query_case % 3);
                    let slice = format!(" LIMIT {limit} OFFSET {offset}");
                    let end = match drawn.source.ends_with("| query-values") {
                        true => drawn.text.rfind(" VALUES ").unwrap(),
                        false => drawn.text.len(),
                    };
                    failing.insert_str(end, &slice);
                    let given = limit.min(whole.len().saturating_sub(offset));
                    let part = limited_part(&snapshot, &failing, setting);
                    if part.is_ok_and(|(names, rows)| {
                        names == variables(&snapshot, &query)
                            && rows.len() == given
                            && is_part(&rows, whole)
                    }) {
                        continue;
                    }
                }
                Verdict::Known(shape) => {
                    let judged = match answers.reference {
                        Some(_) => "as written and the reference agree",
                        None => "as written answers; the reference does not judge this setting",
                    };
                    let mut line = format!(
                        "KNOWN FAULT {context} ({setting:?}): native refused within {BUDGET_MIB} MiB \
                         (the three evaluations {seconds:.1} s), {judged}: {shape}: {}",
                        drawn.text
                    );
                    if let Some(mib) = recheck {
                        // Native once more within `mib`: where it answers, its rows are compared.
                        let again = three_answers(&snapshot, &query, &drawn, setting, mib);
                        match recheck_outcome(&again, &drawn.text) {
                            Recheck::RefusedAgain => {
                                line.push_str(&format!("; recheck: refused within {mib} MiB too"))
                            }
                            Recheck::AnsweredAlike => {
                                rechecked += 1;
                                line.push_str(&format!(
                                    "; recheck: answered alike within {mib} MiB"
                                ));
                            }
                            Recheck::Fails(what) => {
                                line.push_str(&format!("; recheck within {mib} MiB: {what}"));
                                failures.push(format!(
                                    "{context}, recheck within {mib} MiB: {what}: {}",
                                    drawn.text
                                ));
                            }
                        }
                    }
                    eprintln!("{line}");
                    known.push(line);
                    continue;
                }
                Verdict::Disagree => {}
            }
            failures.push(format!("{context}: {failing}"));
            let Some(dir) = &collect else {
                continue;
            };
            if !dataset_written {
                let text: String = quads.iter().map(|q| format!("{q} .\n")).collect();
                std::fs::create_dir_all(dir).unwrap();
                std::fs::write(dir.join(format!("seed{seed}-d{dataset_case}.nq")), text).unwrap();
                dataset_written = true;
            }
            let (named, shapes, verdict) = match named {
                None => (String::new(), Vec::new(), "no mixed path".to_owned()),
                Some((named, shapes)) => {
                    let named = setting.text(&named);
                    let verdict = match SparqlParser::new().parse_query(&named) {
                        Err(e) => format!("does not parse: {e}"),
                        Ok(query) if !runs_natively(&query) => "not native".to_owned(),
                        Ok(query) => {
                            let renamed = Drawn {
                                text: named.clone(),
                                ..drawn.clone()
                            };
                            let a = three_answers(&snapshot, &query, &renamed, setting, BUDGET_MIB);
                            match a.agree(&named) {
                                true => "agree".to_owned(),
                                false => format!("disagree, {} differs", a.odd(&named)),
                            }
                        }
                    };
                    (named, shapes, verdict)
                }
            };
            let shapes: Vec<&str> = shapes.iter().map(|&s| MIXED_PATHS[s].0).collect();
            records.push_str(&format!(
                "=== {context}\nsetting: {setting:?}\nsource: {}\nshapes: {}\nquery: {}\nnamed: {named}\nnamed verdict: {verdict}\n",
                drawn.source,
                shapes.join(" ; "),
                failing,
            ));
            records.push_str(&format!("differs: {}\n", answers.odd(&drawn.text)));
            records.push_str(&listed_or_error("native", &answers.native));
            records.push_str(&listed_or_error("as written", &answers.as_written));
            match &answers.reference {
                Some(r) => records.push_str(&listed_or_error("reference", r)),
                None => records.push_str("reference: not compared\n"),
            }
        }
    }
    let recheck_count = recheck.map_or(String::new(), |mib| {
        format!(" ({rechecked} answered alike within {mib} MiB)")
    });
    let summary = format!(
        "SUMMARY seed {seed}: {checked} checked, {with_solutions} with solutions, {all_fail} fail in all three, {fallbacks} not native, {} disagree, {} known fault{recheck_count}",
        failures.len(),
        known.len()
    );
    eprintln!("{summary}");
    if let Some(dir) = &collect {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(format!("seed{seed}.txt")),
            format!("{summary}\n{records}"),
        )
        .unwrap();
        if !known.is_empty() {
            // Both mixed tests may write one seed's: each adds its own lines.
            use std::io::Write;
            let mut file = (std::fs::OpenOptions::new().create(true).append(true))
                .open(dir.join(format!("known-seed{seed}.txt")))
                .unwrap();
            file.write_all(format!("{}\n", known.join("\n")).as_bytes())
                .unwrap();
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {checked} queries disagree, e.g. {:#?}",
        failures.len(),
        &failures[..failures.len().min(3)]
    );
    assert!(
        known.len() <= KNOWN_PER_RUN,
        "{} queries are the planner's known fault, more than {KNOWN_PER_RUN}: {known:#?}",
        known.len()
    );
    assert!(
        with_solutions * 4 > checked,
        "only {with_solutions} of {checked} queries have solutions"
    );
}

/// Native's plan of two five-step sequences sharing no variable (`?b W/p3?/C/p2?/W e4 .
/// ?z W/p3?/C/p2?/W ?d`) when written `as_written` or not: native gathers the six triple
/// patterns into one BGP, the four paths after it; as written keeps each sequence's chain.
fn two_sequences_plan(as_written: bool) -> Vec<PlannedStep> {
    let step = |depth: usize, operator: &str, detail: &str| PlannedStep {
        depth,
        operator: operator.to_owned(),
        detail: detail.to_owned(),
        estimated_rows: None,
    };
    let scans = [
        "?b <W> _:b0",
        "_:b1 <C> _:b2",
        "_:b3 <W> <e4>",
        "?z <W> _:b4",
        "_:b5 <C> _:b6",
        "_:b7 <W> ?d",
    ];
    let paths = [
        "_:b0 (<p3>)? _:b1",
        "_:b2 (<p2>)? _:b3",
        "_:b4 (<p3>)? _:b5",
        "_:b6 (<p2>)? _:b7",
    ];
    let mut steps = vec![step(0, "project", "?b ?d ?z"), step(1, "join", "")];
    if as_written {
        for (k, bgp) in [&[0][..], &[1], &[2, 3], &[4], &[5]]
            .into_iter()
            .enumerate()
        {
            steps.push(step(2, "bgp", &format!("{} triple patterns", bgp.len())));
            steps.extend(bgp.iter().map(|&s| step(3, "scan", scans[s])));
            steps.extend(paths.get(k).map(|path| step(2, "path", path)));
        }
    } else {
        steps.push(step(2, "bgp", "6 triple patterns"));
        steps.extend(scans.map(|scan| step(3, "scan", scan)));
        steps.extend(paths.map(|path| step(2, "path", path)));
    }
    steps
}

/// Spec (the mixed differential's one counted disagreement, [`Verdict::Known`]): a case is
/// the known fault only where native was refused for memory, as written answered, the
/// reference (where it judges) agrees with as written, and native's plan joins a group's
/// triple patterns as one cross product its paths link, in a place the planner leaves
/// merged (here under `GRAPH ?g`). Any other disagreement fails, that shape elsewhere too.
#[test]
fn only_a_memory_refusal_of_the_cross_product_shape_is_the_known_fault() {
    let ok = || -> Rows { Ok(vec!["<a>\t<b>".to_owned()]) };
    // Native refused for memory, the other two alike.
    let known = || Answers {
        native: Err("refused".to_owned()),
        native_refused_for_memory: true,
        as_written: ok(),
        reference: Some(ok()),
    };
    let of = |answers: Answers, plan: Vec<PlannedStep>| verdict(&answers, || Some(plan), "");
    // The merged plan inside `GRAPH ?g`.
    let in_graph = || {
        let mut steps = two_sequences_plan(false);
        steps.iter_mut().skip(1).for_each(|step| step.depth += 1);
        let graph = PlannedStep {
            depth: 1,
            operator: "graph".to_owned(),
            detail: "?g".to_owned(),
            estimated_rows: None,
        };
        steps.insert(1, graph);
        steps
    };
    let shape = "6 triple patterns in 6 groups, two linked by the path _:b0 (<p3>)? _:b1";
    let agree = Answers {
        native: ok(),
        native_refused_for_memory: false,
        ..known()
    };
    assert_eq!(of(agree, in_graph()), Verdict::Agree);
    assert_eq!(of(known(), in_graph()), Verdict::Known(shape.to_owned()));
    let unjudged = Answers {
        reference: None,
        ..known()
    };
    assert_eq!(of(unjudged, in_graph()), Verdict::Known(shape.to_owned()));
    // Refused for memory, the plan along the chains.
    assert_eq!(of(known(), two_sequences_plan(true)), Verdict::Disagree);
    // Refused for memory, the cross product in a group the planner splits.
    assert_eq!(of(known(), two_sequences_plan(false)), Verdict::Disagree);
    let other_error = Answers {
        native_refused_for_memory: false,
        ..known()
    };
    assert_eq!(of(other_error, in_graph()), Verdict::Disagree);
    let as_written_refused = Answers {
        as_written: Err("refused".to_owned()),
        ..known()
    };
    assert_eq!(of(as_written_refused, in_graph()), Verdict::Disagree);
    let reference_differs = Answers {
        reference: Some(Ok(vec![])),
        ..known()
    };
    assert_eq!(of(reference_differs, in_graph()), Verdict::Disagree);
}

/// Spec (the recheck of a known fault's case, [`recheck_outcome`]): it passes as refused
/// again only where native is refused for memory again while as written answers and the
/// reference, where it judges, agrees with it; as answered alike only where native answers
/// and all three agree. Anything else fails the test, three failed evaluations too.
#[test]
fn a_recheck_passes_only_refused_beside_agreeing_answers_or_answered_alike() {
    let ok = || -> Rows { Ok(vec!["<a>\t<b>".to_owned()]) };
    let failed = || -> Rows { Err("failed".to_owned()) };
    let refused = || Answers {
        native: failed(),
        native_refused_for_memory: true,
        as_written: ok(),
        reference: Some(ok()),
    };
    let outcome = |answers: Answers| recheck_outcome(&answers, "");
    assert_eq!(outcome(refused()), Recheck::RefusedAgain);
    let unjudged = Answers {
        reference: None,
        ..refused()
    };
    assert_eq!(outcome(unjudged), Recheck::RefusedAgain);
    let answered = Answers {
        native: ok(),
        native_refused_for_memory: false,
        ..refused()
    };
    assert_eq!(outcome(answered), Recheck::AnsweredAlike);
    let fails = |answers: Answers| matches!(outcome(answers), Recheck::Fails(_));
    // Refused again, but as written and the reference differ.
    let others_differ = Answers {
        reference: Some(Ok(vec![])),
        ..refused()
    };
    assert!(fails(others_differ));
    // Refused again, as written and the reference failed too.
    let refused_beside_failures = Answers {
        as_written: failed(),
        reference: Some(failed()),
        ..refused()
    };
    assert!(fails(refused_beside_failures));
    // Three failed evaluations, none for memory.
    let three_failed = Answers {
        native_refused_for_memory: false,
        as_written: failed(),
        reference: Some(failed()),
        ..refused()
    };
    assert!(fails(three_failed));
    // Native failed otherwise than for memory.
    let other_error = Answers {
        native_refused_for_memory: false,
        ..refused()
    };
    assert!(fails(other_error));
    // Native answered other rows.
    let native_differs = Answers {
        native: Ok(vec![]),
        native_refused_for_memory: false,
        ..refused()
    };
    assert!(fails(native_differs));
}

/// A file of `mixed_known/`: seed `<S>`'s dataset of the mixed differential (`<S>.nq`, its
/// setting's statements included, as `NRESE_DIFF_COLLECT` wrote it) and query (`<S>.rq`).
fn known_fault_file(name: &str) -> String {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/mixed_known");
    std::fs::read_to_string(format!("{dir}/{name}")).unwrap()
}

/// Seed `seed`'s dataset, loaded.
fn known_fault_engine(seed: &str) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let parser = nrese_rdf_io::RdfParser::from_format(nrese_rdf_io::RdfFormat::NQuads);
    for quad in parser.for_reader(known_fault_file(&format!("{seed}.nq")).as_bytes()) {
        let quad: Quad = quad.unwrap();
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// `text` over seed `seed`'s dataset under `setting`: its three answers within `budget_mib`.
fn known_fault_case(seed: &str, text: &str, setting: Setting, budget_mib: usize) -> Answers {
    let engine = known_fault_engine(seed);
    let snapshot = engine.snapshot();
    let query = SparqlParser::new().parse_query(text).unwrap();
    let drawn = Drawn {
        text: text.to_owned(),
        source: "known fault".to_owned(),
        ordered: false,
        order_dependent: text.contains("SAMPLE("),
        reduced: false,
    };
    three_answers(&snapshot, &query, &drawn, setting, budget_mib)
}

/// Seed 710061's two five-step sequences over computed spatial relations, sharing no
/// variable: natively about 164 MiB of resident memory for 938 rows, as written 12 MiB.
const TWO_SEQUENCES: &str = "SELECT * WHERE { \
    <http://example.com/e5> <http://www.opengis.net/ont/geosparql#sfWithin>/<http://example.com/p3>?/<http://www.opengis.net/ont/geosparql#sfContains>/<http://example.com/p2>?/<http://www.opengis.net/ont/geosparql#sfWithin> ?d . \
    ?z <http://www.opengis.net/ont/geosparql#sfWithin>/<http://example.com/p3>?/<http://www.opengis.net/ont/geosparql#sfContains>/<http://example.com/p2>?/<http://www.opengis.net/ont/geosparql#sfWithin> ?c }";

fn two_sequences_plan_of_710061() -> Option<Vec<PlannedStep>> {
    let engine = known_fault_engine("710061");
    let query = SparqlParser::new().parse_query(TWO_SEQUENCES).unwrap();
    let planned = plan_query(&engine.snapshot(), &query, &Setting::Spatial.options());
    Some(planned.ok()?.steps)
}

/// Spec (no row is excused): the same two sequences within a budget they fit, native
/// answering with one row more than as written, disagree, so the differential fails.
#[test]
fn a_row_added_to_native_rows_of_the_known_shape_disagrees() {
    let mut answers = known_fault_case("710061", TWO_SEQUENCES, Setting::Spatial, BUDGET_MIB);
    assert_eq!(verdict(&answers, || None, TWO_SEQUENCES), Verdict::Agree);
    let native = answers.native.as_mut().unwrap();
    native.push(native[0].clone());
    native.sort();
    let got = verdict(&answers, two_sequences_plan_of_710061, TWO_SEQUENCES);
    assert_eq!(got, Verdict::Disagree);
}

/// Spec (SPARQL 1.1 §9.3): seed `seed`'s query of the mixed differential on its dataset
/// (`mixed_known/`), natively within [`BUDGET_MIB`], gives the rows the query as written
/// gives: its group's triple patterns are joined along the paths that link them, not as one
/// cross product (once refused for memory).
fn replay_known_fault_witness(seed: &str, setting: Setting) {
    let text = known_fault_file(&format!("{seed}.rq"));
    replay_case(seed, &text, setting, BUDGET_MIB);
}

/// `text` over seed `seed`'s dataset under `setting`, natively within `budget_mib`: the rows
/// the query gives as written, both evaluations answering (two failures don't count). The
/// native rows.
fn replay_case(seed: &str, text: &str, setting: Setting, budget_mib: usize) -> Vec<String> {
    let answers = known_fault_case(seed, text, setting, budget_mib);
    assert!(
        answers.native.is_ok() && answers.as_written.is_ok() && answers.agree(text),
        "seed {seed}: natively within {budget_mib} MiB, not the rows as written:\n{}{}",
        listed_or_error("native", &answers.native),
        listed_or_error("as written", &answers.as_written)
    );
    answers.native.unwrap()
}

/// Seed 710059's smallest form of the planner's fault: a VALUES on the end of one sequence,
/// two five-step sequences and a short one, under a grouping.
const SMALLEST_FORM: &str = "SELECT ?a (COUNT(DISTINCT CONCAT(COALESCE(STR(?c), \"-\"), \"/\", COALESCE(STR(?d), \"-\"))) AS ?x0) WHERE { \
    VALUES ?c { <http://example.com/e5> <http://example.com/e0> } \
    <http://example.com/e4> <http://example.com/p0>/(<http://example.com/p3>?|<http://example.com/p1>) ?d . \
    ?a <http://example.com/p0>/<http://example.com/p3>?/<http://example.com/p1>/<http://example.com/p2>?/<http://example.com/p0> ?c . \
    <http://example.com/e2> <http://example.com/p0>/<http://example.com/p3>?/<http://example.com/p1>/<http://example.com/p2>?/<http://example.com/p0> ?d . } GROUP BY ?a";

/// Spec (SPARQL 1.1 §9.3, §18.5): the smallest form answers natively, within the
/// differential's budget, what it answers as written; its sequences' patterns are joined
/// along the paths that link them, not as one cross product.
#[test]
fn the_smallest_form_of_linked_sequences_answers_as_written() {
    replay_case("710059", SMALLEST_FORM, Setting::SameAs, BUDGET_MIB);
}

/// Spec (blank nodes are join keys): the distinct ends of one sequence from a constant, beside
/// a VALUES it doesn't share, are the 3 rows as written (10 when the inner nodes were dropped).
#[test]
fn one_constant_sequence_beside_values_keeps_its_distinct_ends() {
    let text = "SELECT DISTINCT ?d WHERE { VALUES ?c { <http://example.com/e5> <http://example.com/e0> } \
        <http://example.com/e2> <http://example.com/p0>/<http://example.com/p3>?/<http://example.com/p1>/<http://example.com/p2>?/<http://example.com/p0> ?d . }";
    assert_eq!(
        replay_case("710059", text, Setting::SameAs, BUDGET_MIB).len(),
        3
    );
}

/// Spec (SPARQL 1.1 §9.3): seed 35's two five-step sequences over computed spatial
/// relations, one to a constant: natively within 64 MiB the 22,011 rows as written.
#[test]
fn two_spatial_sequences_answer_as_written_within_64_mib() {
    let text = "SELECT * WHERE { \
        ?b <http://www.opengis.net/ont/geosparql#sfWithin>/<http://example.com/p3>?/<http://www.opengis.net/ont/geosparql#sfContains>/<http://example.com/p2>?/<http://www.opengis.net/ont/geosparql#sfWithin> <http://example.com/e4> . \
        ?z <http://www.opengis.net/ont/geosparql#sfWithin>/<http://example.com/p3>?/<http://www.opengis.net/ont/geosparql#sfContains>/<http://example.com/p2>?/<http://www.opengis.net/ont/geosparql#sfWithin> ?d }";
    assert_eq!(replay_case("35", text, Setting::Spatial, 64).len(), 22_011);
}

/// Witness 35: see [`replay_known_fault_witness`].
#[test]
fn mixed_sequence_paths_cross_product_witness_35() {
    replay_known_fault_witness("35", Setting::Spatial);
}

/// Witness 710036: see [`replay_known_fault_witness`].
#[test]
fn mixed_sequence_paths_cross_product_witness_710036() {
    replay_known_fault_witness("710036", Setting::MergedDefaultGraph);
}

/// Witness 710059: see [`replay_known_fault_witness`].
#[test]
fn mixed_sequence_paths_cross_product_witness_710059() {
    replay_known_fault_witness("710059", Setting::SameAs);
}

/// Witness 710061: see [`replay_known_fault_witness`].
#[test]
fn mixed_sequence_paths_cross_product_witness_710061() {
    replay_known_fault_witness("710061", Setting::Spatial);
}

/// Witness 710137: see [`replay_known_fault_witness`].
#[test]
fn mixed_sequence_paths_cross_product_witness_710137() {
    replay_known_fault_witness("710137", Setting::SameAs);
}

/// Joins on variables that may be unbound (SPARQL compatibility: an unbound variable is
/// compatible with any value and takes it): inner joins, OPTIONAL, MINUS, (NOT) EXISTS and
/// joins that keep the order of a sorted subquery, all after an OPTIONAL that binds the
/// shared variable in some rows only. They run natively (they used to go to the general
/// evaluator while running) and give the reference evaluator's results. Wiring mutation-checked; the
/// kernels have their own test against the definitions.
#[test]
fn seeded_joins_on_unbound_variables_equal_the_reference() {
    let mut rng = Rng::seeded(20_261_004);
    let (mut checked, mut with_solutions) = (0, 0);
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    let covered = |checked: usize, with_solutions: usize| with_solutions * 4 > checked * 3;
    for dataset_case in 0.. {
        if !draws_on(dataset_case, 60, covered(checked, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..50 {
            let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
            // ?c is bound where the OPTIONAL matches.
            let base = format!("?a {} ?b OPTIONAL {{ ?a {} ?c }}", p(&mut rng), p(&mut rng));
            let (p1, p2) = (p(&mut rng), p(&mut rng));
            let group = match rng.below(10) {
                0 => format!("{base} OPTIONAL {{ ?c {p1} ?d }}"),
                1 => format!("{base} OPTIONAL {{ ?a {p1} ?c }}"),
                2 => format!("{base} OPTIONAL {{ ?b {p1} ?c FILTER(?c != ?a) }}"),
                3 => format!("{base} ?c {p1} ?d ."),
                4 => format!("{base} MINUS {{ ?c {p1} ?e }}"),
                5 => format!("{base} MINUS {{ ?a {p1} ?c }}"),
                6 => format!("{base} FILTER EXISTS {{ ?c {p1} ?e }}"),
                7 => format!("{base} FILTER NOT EXISTS {{ ?b {p1} ?c }}"),
                // The sorted subquery's order is kept through the join on ?c.
                8 => format!("{{ SELECT ?a ?c WHERE {{ {base} }} ORDER BY ?a ?c }} ?c {p1} ?d"),
                _ => format!("{base} OPTIONAL {{ ?c {p1} ?d }} OPTIONAL {{ ?d {p2} ?e }}"),
            };
            let text = format!("SELECT * WHERE {{ {group} }}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let context = format!("dataset {dataset_case}, query {query_case}: {text}");
            assert!(runs_natively(&query), "{context}");
            let explained = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
            assert_eq!(explained.executor, "native", "{context}");
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            assert_same_rows(&native, &expected, &context);
            checked += 1;
            with_solutions += usize::from(!expected.is_empty());
        }
    }
    assert!(
        covered(checked, with_solutions),
        "only {with_solutions} of {checked} queries have solutions"
    );
}

/// A filter on a variable that a subquery binds but doesn't project sees it unbound: the
/// filter is an error and the row is dropped. Checked against the answer the specification
/// gives (spareval's optimiser used to move such a filter into the subquery, where the
/// variable is bound, and return the rows).
#[test]
fn a_filter_sees_a_variable_a_subquery_hides_as_unbound() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (s, p, o) in [("e0", "p0", "e1"), ("e0", "p1", "e2"), ("e3", "p1", "e2")] {
        let quad = Quad::new(ex(s), ex(p), ex(o), GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let answers = |group: &str| {
        let text = format!(
            "SELECT * WHERE {{ {} }}",
            group.replace('<', &format!("<{EX}"))
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        assert!(runs_natively(&query), "{text}");
        rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        )
        .len()
    };
    let subquery = "{ SELECT ?a WHERE { ?a <p0> ?c . ?a <p1> ?d } }";
    // The subquery alone has the solution ?a = e0.
    assert_eq!(answers(subquery), 1);
    // ?c and ?d are not visible outside it.
    assert_eq!(answers(&format!("{subquery} FILTER(isIRI(?c))")), 0);
    assert_eq!(answers(&format!("{subquery} FILTER(?c != ?a)")), 0);
    assert_eq!(answers(&format!("{subquery} FILTER(!BOUND(?c))")), 1);
    // In a UNION: the branch without the variable has no solutions, the other keeps its own.
    assert_eq!(
        answers(&format!(
            "{{ {subquery} UNION {{ ?a <p1> ?d }} FILTER(isIRI(?d)) }}"
        )),
        2
    );
    // A variable it projects is visible, and the filter may move inside.
    assert_eq!(answers(&format!("{subquery} FILTER(isIRI(?a))")), 1);
    assert_eq!(answers(&format!("{subquery} FILTER(?a = <e3>)")), 0);
}

#[test]
fn count_star_of_one_pattern_reads_the_index() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..1000 {
        tx.insert(
            Quad::new(
                ex(&format!("s{i}")),
                ex("p"),
                Literal::new_simple_literal("o"),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for (text, expected) in [
        (
            "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
            "\"1000\"^^<http://www.w3.org/2001/XMLSchema#integer>",
        ),
        (
            "SELECT (COUNT(*) AS ?n) WHERE { ?s <http://example.com/p> ?o }",
            "\"1000\"^^<http://www.w3.org/2001/XMLSchema#integer>",
        ),
        (
            "SELECT (COUNT(*) AS ?n) WHERE { ?s <http://example.com/missing> ?o }",
            "\"0\"^^<http://www.w3.org/2001/XMLSchema#integer>",
        ),
    ] {
        let query = SparqlParser::new().parse_query(text).unwrap();
        assert!(runs_natively(&query));
        assert_eq!(
            rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false
            ),
            vec![expected]
        );
    }
}

/// Cyclic BGPs (triangles, 4-cycles, with types, constants, repeated variables and a
/// variable predicate) over dense graphs: the worst-case-optimal join equals the reference evaluator.
/// By default (tier unset or `landing`, with no seed or count), this test compares pinned queries for each cycle shape with and without a type. With `NRESE_CHECK_TIER=nightly`, `NRESE_FUZZ_SEED` or `NRESE_FUZZ_CASES`, it draws 40 datasets.
#[test]
fn seeded_cyclic_bgps_equal_the_reference() {
    let witnesses = [
        (0, 0),
        (0, 1),
        (0, 2),
        (0, 3),
        (0, 4),
        (0, 5),
        (0, 6),
        (0, 7),
        (0, 9),
        (0, 11),
        (0, 12),
        (0, 13),
        (0, 14),
        (0, 16),
        (0, 18),
        (0, 24),
        (1, 2),
        (1, 7),
        (2, 8),
    ];
    let pinned = pinned_cases();
    let cases = cases(3, 40);
    let mut rng = Rng::seeded(20_260_929);
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    let rdf_type = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    let mut checked = 0;
    let mut families = std::collections::BTreeSet::new();
    const SHAPES: u64 = 9;
    for dataset_case in 0..cases {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for _ in 0..40 + rng.below(120) {
            let quad = Quad::new(
                ex(&format!("e{}", rng.below(8))),
                ex(&format!("p{}", rng.below(3))),
                ex(&format!("e{}", rng.below(8))),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
        for e in 0..8 {
            if rng.below(2) == 0 {
                let quad = Quad::new(
                    ex(&format!("e{e}")),
                    NamedNode::new_unchecked(rdf_type),
                    ex(&format!("T{}", rng.below(2))),
                    GraphName::DefaultGraph,
                );
                tx.insert(quad.as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..25 {
            let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(3));
            let edge = |rng: &mut Rng, a: &str, b: &str| {
                let predicate = p(rng);
                if rng.below(2) == 0 {
                    format!("{a} {predicate} {b} .")
                } else {
                    format!("{b} {predicate} {a} .")
                }
            };
            let shape = rng.below(SHAPES);
            let mut body = match shape {
                0 | 1 => format!(
                    "{} {} {}",
                    edge(&mut rng, "?a", "?b"),
                    edge(&mut rng, "?b", "?c"),
                    edge(&mut rng, "?c", "?a")
                ),
                2 => format!(
                    "{} {} {} {}",
                    edge(&mut rng, "?a", "?b"),
                    edge(&mut rng, "?b", "?c"),
                    edge(&mut rng, "?c", "?d"),
                    edge(&mut rng, "?d", "?a")
                ),
                3 => format!(
                    "?a ?q ?b . {} {}",
                    edge(&mut rng, "?b", "?c"),
                    edge(&mut rng, "?c", "?a")
                ),
                4 => format!(
                    "?a <{EX}p0> ?a . {} {}",
                    edge(&mut rng, "?a", "?b"),
                    edge(&mut rng, "?b", "?a")
                ),
                5 => format!(
                    "{} {} {} {} {}",
                    edge(&mut rng, "?a", "?b"),
                    edge(&mut rng, "?b", "?c"),
                    edge(&mut rng, "?c", "?d"),
                    edge(&mut rng, "?d", "?e"),
                    edge(&mut rng, "?e", "?a")
                ),
                // Two triangles sharing `?a`.
                6 => format!(
                    "{} {} {} {} {} {}",
                    edge(&mut rng, "?a", "?b"),
                    edge(&mut rng, "?b", "?c"),
                    edge(&mut rng, "?c", "?a"),
                    edge(&mut rng, "?a", "?d"),
                    edge(&mut rng, "?d", "?e"),
                    edge(&mut rng, "?e", "?a")
                ),
                // A 4-cycle with a tail and a chord.
                7 => format!(
                    "{} {} {} {} {} {}",
                    edge(&mut rng, "?a", "?b"),
                    edge(&mut rng, "?b", "?c"),
                    edge(&mut rng, "?c", "?d"),
                    edge(&mut rng, "?d", "?a"),
                    edge(&mut rng, "?c", "?e"),
                    edge(&mut rng, "?a", "?c")
                ),
                _ => {
                    let (x, y) = (
                        format!("<{EX}e{}>", rng.below(8)),
                        format!("<{EX}e{}>", rng.below(8)),
                    );
                    format!(
                        "{} {} {}",
                        edge(&mut rng, "?a", "?b"),
                        edge(&mut rng, "?b", &x),
                        edge(&mut rng, &y, "?a")
                    )
                }
            };
            let typed = rng.below(2) == 0;
            if typed {
                body.push_str(&format!(" ?a a <{EX}T{}> .", rng.below(2)));
            }
            if pinned && !witnesses.contains(&(dataset_case, query_case)) {
                continue;
            }
            let text = format!("SELECT * WHERE {{ {body} }}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            assert_eq!(native, expected, "{text}");
            // Counted by the join (`wcoj::Query::count_solutions`), not from its rows: as
            // many as the reference's solutions.
            let count = format!("SELECT (COUNT(*) AS ?n) WHERE {{ {body} }}");
            let query = SparqlParser::new().parse_query(&count).unwrap();
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            let solutions = expected.len();
            assert_eq!(
                native,
                [format!(
                    "\"{solutions}\"^^<http://www.w3.org/2001/XMLSchema#integer>"
                )],
                "{count}"
            );
            checked += 1;
            if pinned && !expected.is_empty() {
                families.insert((shape, typed));
            }
        }
    }
    if pinned {
        assert_eq!(checked, witnesses.len());
        for shape in 0..SHAPES {
            for typed in [false, true] {
                assert!(
                    families.contains(&(shape, typed)),
                    "cycle {shape}, typed {typed}"
                );
            }
        }
    } else {
        assert_eq!(checked, cases * 25);
    }
}

/// COUNT(*) of a cyclic BGP, counted by its join, is exact while 64 bits hold it and fails
/// as the engine's range limit past them; it never answers a capped number. A triangle over
/// one statement and `m` patterns of 256 matches each are 256^m solutions: 2^56 for 7, and
/// 2^64, one past `u64::MAX`, for 8.
#[test]
fn a_cyclic_count_past_64_bits_fails_as_a_range_limit() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    tx.insert(Quad::new(ex("a"), ex("link"), ex("a"), GraphName::DefaultGraph).as_ref());
    for i in 0..256 {
        let quad = Quad::new(
            ex(&format!("s{i}")),
            ex("p"),
            ex("o"),
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    // A budget, so that a count from the rows would fail at once instead of making them.
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(64 << 20), None),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    let count = |m: usize| -> Result<Option<Term>, nrese_sparql::QueryEvaluationError> {
        let independent: String = (0..m)
            .map(|i| format!(" ?x{i} <{EX}p> <{EX}o> ."))
            .collect();
        let text = format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ ?a <{EX}link> ?b . ?b <{EX}link> ?c . \
             ?c <{EX}link> ?a .{independent} }}"
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let QueryResults::Solutions(mut solutions) = evaluate_query(&snapshot, &query, &options)?
        else {
            unreachable!("a SELECT")
        };
        Ok(solutions
            .next()
            .transpose()?
            .and_then(|s| s.get("n").cloned()))
    };
    let exact = Literal::new_typed_literal((1u64 << 56).to_string(), xsd::INTEGER);
    assert_eq!(count(7).unwrap(), Some(exact.into()));
    match count(8) {
        Err(nrese_sparql::QueryEvaluationError::CountBeyondRange { .. }) => {}
        other => panic!("256^8 solutions: {other:?}"),
    }
}

/// A selective pattern joined with a much larger one runs as a parallel index nested-loop
/// join (enough rows for several chunks); it equals the reference evaluator.
/// By default, this test uses 10,000 probe subjects, 1,808 above the two-chunk minimum. With `NRESE_CHECK_TIER=nightly`, it uses 12,000 with proportional background.
#[test]
fn parallel_probe_join_equals_the_reference() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let subjects = size(10_000, 12_000);
    for i in 0..subjects {
        let quad = Quad::new(
            ex(&format!("t{i}")),
            rdf_type.clone(),
            ex("T"),
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
        for j in 0..(i % 4) {
            let quad = Quad::new(
                ex(&format!("t{i}")),
                ex("p"),
                ex(&format!("o{}", (i * 7 + j) % 5000)),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
    }
    for i in 0..subjects / 3 * 100 {
        let quad = Quad::new(
            ex(&format!("u{}", i / 4)),
            ex("p"),
            ex(&format!("o{}", i % 5000)),
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    for text in [
        format!("SELECT ?x ?y WHERE {{ ?x a <{EX}T> . ?x <{EX}p> ?y }}"),
        format!("SELECT ?x ?y WHERE {{ ?x a <{EX}T> OPTIONAL {{ ?x <{EX}p> ?y }} }}"),
    ] {
        let query = SparqlParser::new().parse_query(&text).unwrap();
        assert!(runs_natively(&query), "{text}");
        let native = rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
        assert_eq!(native, expected, "{text}");
        assert!(native.len() >= subjects, "{text}");
    }
}

/// EXPLAIN runs the query and reports every operator: the BGP's join order with estimated
/// and actual rows, and the operators above it.
#[test]
fn explain_reports_the_plan() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    for i in 0..500 {
        let x = ex(&format!("x{i}"));
        let class = if i % 10 == 0 { "Grad" } else { "Student" };
        let quads = [
            Quad::new(
                x.clone(),
                rdf_type.clone(),
                ex(class),
                GraphName::DefaultGraph,
            ),
            Quad::new(
                x.clone(),
                ex("memberOf"),
                ex(&format!("d{}", i % 25)),
                GraphName::DefaultGraph,
            ),
            Quad::new(
                x,
                ex("takes"),
                ex(&format!("c{}", i % 40)),
                GraphName::DefaultGraph,
            ),
        ];
        for quad in &quads {
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let text = format!(
        "SELECT ?x ?c WHERE {{ ?x a <{EX}Grad> . ?x <{EX}memberOf> <{EX}d0> . ?x <{EX}takes> ?c FILTER(?c != <{EX}c1>) }}"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let explanation = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    let solutions = rows(
        evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
        false,
    );
    assert_eq!(explanation.executor, "native");
    assert_eq!(explanation.rows, solutions.len() as u64);
    // A filter over one basic graph pattern is placed inside it by the executor: no
    // rewrite. Over an OPTIONAL it moves into the left side.
    assert!(
        explanation.rewrites.is_empty(),
        "{:?}",
        explanation.rewrites
    );
    let optional = format!(
        "SELECT ?x WHERE {{ ?x <{EX}memberOf> <{EX}d0> OPTIONAL {{ ?x <{EX}takes> ?c }} FILTER(?x != <{EX}s1>) }}"
    );
    let optional = SparqlParser::new().parse_query(&optional).unwrap();
    let optional = explain_query(&snapshot, &optional, &QueryOptions::default()).unwrap();
    assert_eq!(optional.rewrites, ["filter-pushdown"]);
    // (The parser merges adjacent basic graph patterns itself; a group with an OPTIONAL
    // stays apart until the rewrite.)
    let grouped = format!(
        "SELECT ?x ?c WHERE {{ {{ ?x a <{EX}Grad> OPTIONAL {{ ?x <{EX}takes> ?c }} }} ?x <{EX}memberOf> <{EX}d0> }}"
    );
    let grouped = SparqlParser::new().parse_query(&grouped).unwrap();
    let explained = explain_query(&snapshot, &grouped, &QueryOptions::default()).unwrap();
    assert_eq!(explained.rewrites, ["join-groups"]);
    let grouped_rows = rows(
        evaluate_query(&snapshot, &grouped, &QueryOptions::default()).unwrap(),
        false,
    );
    assert_eq!(explained.rows, grouped_rows.len() as u64);
    // The plan before running: the same rewrites, the nodes from the top down, each
    // triple pattern with its exact count, the join with the orderer's estimate.
    let planned = plan_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert_eq!(planned.rewrites, explanation.rewrites);
    assert_eq!(planned.steps[0].operator, "project");
    let member_of = planned
        .steps
        .iter()
        .find(|s| s.operator == "scan" && s.detail.contains("memberOf"))
        .unwrap();
    assert_eq!(member_of.estimated_rows, Some(20), "{:#?}", planned.steps);
    let bgp = planned.steps.iter().find(|s| s.operator == "bgp").unwrap();
    assert!(bgp.estimated_rows.is_some_and(|rows| rows <= 20), "{bgp:?}");
    // What a remote endpoint returns is unknown, and so is what contains it.
    let remote = SparqlParser::new()
        .parse_query("SELECT * WHERE { SERVICE <http://example.com/sparql> { ?s ?p ?o } }")
        .unwrap();
    let planned = plan_query(&snapshot, &remote, &QueryOptions::default()).unwrap();
    let service = planned
        .steps
        .iter()
        .find(|s| s.operator == "service")
        .unwrap();
    assert_eq!(service.estimated_rows, None);
    assert_eq!(planned.steps[0].estimated_rows, None);
    let operators: Vec<(usize, &str)> = explanation
        .steps
        .iter()
        .map(|s| (s.depth, s.operator.as_str()))
        .collect();
    assert_eq!(operators[0], (0, "project"));
    assert_eq!(operators[1], (1, "filter"));
    let below: Vec<_> = explanation.steps.iter().filter(|s| s.depth == 2).collect();
    let bgp: Vec<_> = below.iter().filter(|s| s.operator != "filter").collect();
    assert_eq!(bgp.len(), 3, "{:#?}", explanation.steps);
    // memberOf d0 (20 rows) is the most selective start; every join step has an estimate.
    assert!(bgp[0].detail.contains("memberOf"), "{:#?}", bgp);
    assert!(bgp.iter().all(|s| s.estimated_rows.is_some()), "{:#?}", bgp);
    assert_eq!(bgp[0].rows, 20);
    // The filter runs right after the pattern that binds ?c.
    let takes = below.iter().position(|s| s.detail.contains("takes"));
    assert_eq!(
        below[takes.unwrap() + 1].operator,
        "filter",
        "{:#?}",
        explanation.steps
    );

    // A filter on a variable of the first pattern runs before the joins, so they read
    // fewer rows; a conjunct on a later variable waits for it.
    let text = format!(
        "SELECT ?x ?c ?d WHERE {{ ?x a <{EX}Student> . ?x <{EX}memberOf> ?d . ?x <{EX}takes> ?c
           FILTER(STRENDS(STR(?x), \"7\") && ?c != <{EX}c7>) }}"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let explanation = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    assert_eq!(
        rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false
        ),
        rows(reference(&snapshot, &query, &oracle).unwrap(), false)
    );
    let below: Vec<_> = explanation.steps.iter().filter(|s| s.depth == 2).collect();
    assert_eq!(
        (below[0].operator.as_str(), below[1].operator.as_str()),
        ("scan", "filter"),
        "{:#?}",
        explanation.steps
    );
    assert!(below[1].detail.contains("STRENDS") && below[1].rows < below[0].rows / 5);
    // Every step after it works on the filtered rows.
    assert!(
        below[2..].iter().all(|s| s.rows <= below[1].rows),
        "{:#?}",
        explanation.steps
    );
    assert_eq!(below.iter().filter(|s| s.operator == "filter").count(), 2);

    let construct = SparqlParser::new()
        .parse_query("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }")
        .unwrap();
    let native = explain_query(&snapshot, &construct, &QueryOptions::default()).unwrap();
    assert_eq!((native.executor, native.rows), ("native", 1500));
    let describe = SparqlParser::new()
        .parse_query(&format!("DESCRIBE <{EX}x1>"))
        .unwrap();
    let native = explain_query(&snapshot, &describe, &QueryOptions::default()).unwrap();
    assert_eq!((native.executor, native.rows), ("native", 3));
    // BNODE with a label: the native executor too (there is no other).
    let labelled = SparqlParser::new()
        .parse_query("SELECT ?b WHERE { BIND(BNODE(\"x\") AS ?b) }")
        .unwrap();
    let native = explain_query(&snapshot, &labelled, &QueryOptions::default()).unwrap();
    assert_eq!((native.executor, native.rows), ("native", 1));
}

/// Filters and aggregates over tables large enough to run in parallel chunks (with terms
/// computed by BIND, regular expressions, strings, decimals) equal the reference evaluator.
/// By default, this test uses 34,000 subjects so the post-BIND filter sees over 18,000 rows against a 16,384-row parallel threshold. With `NRESE_CHECK_TIER=nightly`, it uses 40,000.
#[test]
fn parallel_filters_and_aggregates_equal_the_reference() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..size(34_000, 40_000) as u32 {
        let s = ex(&format!("s{i}"));
        let values: [Term; 3] = [
            Literal::new_typed_literal((i % 997).to_string(), xsd::INTEGER).into(),
            Literal::new_typed_literal(format!("{}.{}", i % 89, i % 7), xsd::DECIMAL).into(),
            if i % 3 == 0 {
                Literal::new_language_tagged_literal_unchecked(format!("name {}", i % 311), "en")
                    .into()
            } else {
                Literal::new_simple_literal(format!("label-{}-{}", i % 53, i % 5)).into()
            },
        ];
        for (p, value) in ["n", "d", "l"].iter().zip(values) {
            let quad = Quad::new(s.clone(), ex(p), value, GraphName::DefaultGraph);
            tx.insert(quad.as_ref());
        }
        let group = Quad::new(
            s,
            ex("g"),
            ex(&format!("g{}", i % 1500)),
            GraphName::DefaultGraph,
        );
        tx.insert(group.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    let queries = [
        format!("SELECT ?s ?l WHERE {{ ?s <{EX}l> ?l FILTER(REGEX(STR(?l), \"-1[0-9]-\")) }}"),
        format!("SELECT ?s WHERE {{ ?s <{EX}l> ?l FILTER(CONTAINS(UCASE(STR(?l)), \"NAME 3\")) }}"),
        format!(
            "SELECT ?s ?x WHERE {{ ?s <{EX}n> ?n . ?s <{EX}d> ?d BIND(CONCAT(STR(?n), \"/\", STR(?d)) AS ?x) FILTER(STRLEN(?x) > 7 && ?d > 40) }}"
        ),
        format!(
            "SELECT ?g (COUNT(*) AS ?c) (SUM(?n) AS ?sn) (AVG(?d) AS ?ad) (MIN(?l) AS ?ml) (MAX(?d) AS ?xd) (COUNT(DISTINCT ?l) AS ?cl) WHERE {{ ?s <{EX}g> ?g . ?s <{EX}n> ?n . ?s <{EX}d> ?d . ?s <{EX}l> ?l }} GROUP BY ?g"
        ),
        format!(
            "SELECT ?g (SUM(?n * 2) AS ?s2) (MAX(STRLEN(STR(?l))) AS ?ml) (SAMPLE(?n) AS ?one) WHERE {{ ?s <{EX}g> ?g . ?s <{EX}n> ?n . ?s <{EX}l> ?l }} GROUP BY ?g"
        ),
        format!(
            "SELECT ?k (COUNT(*) AS ?c) WHERE {{ ?s <{EX}n> ?n BIND(CONCAT(\"k\", STR(?n / 100)) AS ?k) }} GROUP BY ?k"
        ),
    ];
    for text in queries {
        let query = SparqlParser::new()
            .parse_query(&text)
            .unwrap_or_else(|e| panic!("{e}: {text}"));
        assert!(runs_natively(&query), "{text}");
        let native = rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        let mut expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
        assert!(!expected.is_empty(), "{text}");
        let mut native = native;
        if text.contains("SAMPLE(?n) AS ?one") {
            // SAMPLE may pick any value of its group: the other columns must be equal,
            // and each sample must be an ?n of its group.
            let members = rows(
                reference(
                    &snapshot,
                    &SparqlParser::new()
                        .parse_query(&format!(
                            "SELECT ?g ?n WHERE {{ ?s <{EX}g> ?g . ?s <{EX}n> ?n }}"
                        ))
                        .unwrap(),
                    &oracle,
                )
                .unwrap(),
                false,
            );
            let members: HashSet<&str> = members.iter().map(String::as_str).collect();
            let split = |row: &str| -> (String, String) {
                let (rest, sample) = row.rsplit_once('\t').unwrap();
                (rest.to_owned(), sample.to_owned())
            };
            for row in &native {
                let (rest, sample) = split(row);
                let group = rest.split('\t').next().unwrap();
                assert!(
                    members.contains(format!("{group}\t{sample}").as_str()),
                    "{row}: {text}"
                );
            }
            native = native.iter().map(|r| split(r).0).collect();
            expected = expected.iter().map(|r| split(r).0).collect();
            native.sort();
            expected.sort();
        }
        if native != expected {
            let (a, b): (HashSet<_>, HashSet<_>) =
                (native.iter().collect(), expected.iter().collect());
            let only_native: Vec<_> = a.difference(&b).take(5).collect();
            let only_reference: Vec<_> = b.difference(&a).take(5).collect();
            panic!(
                "{text}
{} native vs {} reference rows
only native: {only_native:?}
only reference: {only_reference:?}",
                native.len(),
                expected.len()
            );
        }
    }
}

/// A graph result as sorted triple strings, every blank node written as `_:b` (they are
/// fresh per solution, so only their positions can be compared).
fn graph(results: QueryResults<'_>) -> Vec<String> {
    let QueryResults::Graph(triples) = results else {
        panic!("not a graph result");
    };
    let blank = |term: String| {
        if term.starts_with("_:") {
            "_:b".to_owned()
        } else {
            term
        }
    };
    let mut out: Vec<String> = triples
        .map(|t| {
            let t = t.unwrap();
            format!(
                "{} {} {}",
                blank(t.subject.to_string()),
                t.predicate,
                blank(t.object.to_string())
            )
        })
        .collect();
    out.sort();
    out
}

/// CONSTRUCT over the random generator's patterns (with a template of variables, bound or
/// not, constants, a blank node and a literal in subject position) equals the reference evaluator.
#[test]
fn seeded_construct_equals_the_reference() {
    use nrese_sparql_syntax::term::{BlankNode, NamedNodePattern, TermPattern, TriplePattern};
    use nrese_sparql_syntax::{Query, algebra::GraphPattern};

    let mut rng = Rng::seeded(20_260_929);
    let var = |name: &str| TermPattern::Variable(nrese_rdf::Variable::new_unchecked(name));
    let template = vec![
        TriplePattern {
            subject: var("a"),
            predicate: NamedNodePattern::NamedNode(ex("q")),
            object: var("b"),
        },
        TriplePattern {
            subject: TermPattern::BlankNode(BlankNode::new_unchecked("x")),
            predicate: NamedNodePattern::NamedNode(ex("r")),
            object: var("a"),
        },
        TriplePattern {
            subject: var("b"),
            predicate: NamedNodePattern::Variable(nrese_rdf::Variable::new_unchecked("c")),
            object: TermPattern::Literal(Literal::new_simple_literal("k")),
        },
        TriplePattern {
            subject: var("d"),
            predicate: NamedNodePattern::NamedNode(ex("s")),
            object: TermPattern::BlankNode(BlankNode::new_unchecked("x")),
        },
    ];
    let mut checked = 0;
    let covered = |checked: usize| checked > 1000;
    for drawn in 0.. {
        if !draws_on(drawn, 60, covered(checked)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for _ in 0..30 {
            let (text, _) = random_query(&mut rng);
            // Which solutions a LIMIT keeps is open (without ORDER BY, and with it where
            // the sort keys tie), and the template doesn't show them all: no single right
            // graph to compare. The SELECT tests compare limited results.
            if text.contains(" LIMIT ") {
                continue;
            }
            let Query::Select { pattern, .. } = SparqlParser::new().parse_query(&text).unwrap()
            else {
                unreachable!()
            };
            let pattern: GraphPattern = pattern;
            let query = Query::Construct {
                template: template.clone(),
                dataset: None,
                pattern,
                base_iri: None,
            };
            if !runs_natively(&query) {
                continue;
            }
            let native =
                graph(evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap());
            let oracle = QueryOptions {
                ..QueryOptions::default()
            };
            let expected = graph(reference(&snapshot, &query, &oracle).unwrap());
            assert_eq!(native, expected, "{query}");
            checked += 1;
        }
    }
    assert!(covered(checked), "{checked}");
}

/// GRAPH patterns (a graph variable or constant, mixed with default-graph patterns, the
/// graph variable shared across GRAPH blocks and grouped on) equal the reference evaluator.
#[test]
fn seeded_graph_patterns_equal_the_reference() {
    let mut rng = Rng::seeded(20_260_930);
    let (mut checked, mut fallbacks) = (0, 0);
    let covered = |checked: usize, fallbacks: usize| checked > 1500 && fallbacks * 4 < checked;
    for drawn in 0.. {
        if !draws_on(drawn, 80, covered(checked, fallbacks)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            // e1 is also a graph name, so ?g can join with entities.
            let graph: GraphName = match rng.below(5) {
                0 | 1 => GraphName::DefaultGraph,
                2 => ex("g0").into(),
                3 => ex("g1").into(),
                _ => ex("e1").into(),
            };
            let quad = Quad::new(quad.subject, quad.predicate, quad.object, graph);
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for _ in 0..40 {
            let inner = group_pattern(&mut rng, 0);
            let other = triple(&mut rng);
            let graph = rng
                .pick(&[
                    "?g",
                    "<http://example.com/g0>",
                    "<http://example.com/e1>",
                    "<http://example.com/g9>",
                ])
                .to_string();
            let text = match rng.below(5) {
                0 => format!("SELECT * WHERE {{ GRAPH {graph} {{ {inner} }} }}"),
                1 => format!("SELECT * WHERE {{ {other} GRAPH {graph} {{ {inner} }} }}"),
                2 => format!("SELECT * WHERE {{ GRAPH ?g {{ {inner} }} GRAPH ?g {{ {other} }} }}"),
                3 => format!(
                    "SELECT ?g (COUNT(*) AS ?n) WHERE {{ GRAPH ?g {{ {inner} }} }} GROUP BY ?g"
                ),
                _ => format!(
                    "SELECT * WHERE {{ GRAPH {graph} {{ {inner} OPTIONAL {{ {other} }} }} }}"
                ),
            };
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            if !runs_natively(&query) {
                fallbacks += 1;
                continue;
            }
            plan_round_trips(&query);
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            let oracle = QueryOptions {
                ..QueryOptions::default()
            };
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            assert_eq!(native, expected, "{text}");
            checked += 1;
        }
    }
    assert!(
        covered(checked, fallbacks),
        "{checked} checked, {fallbacks} fallbacks"
    );
}

/// SUBSTR, REPLACE, ENCODE_FOR_URI, IRI, the XSD casts and GROUP_CONCAT over random data
/// (dates with timezones, non-canonical integers, language strings) equal the reference evaluator.
/// GROUP_CONCAT joins in row order, which SPARQL leaves open: its parts are compared sorted.
#[test]
fn seeded_string_functions_casts_and_group_concat_equal_the_reference() {
    let expressions = [
        "SUBSTR(STR(?b), 2)",
        "SUBSTR(STR(?b), 2, 3)",
        "SUBSTR(?b, 1, 2)",
        "SUBSTR(STR(?b), 0, 2)",
        "REPLACE(STR(?b), \"[0-9]\", \"#\")",
        "REPLACE(?b, \"(s)([0-9])\", \"$2$1\")",
        "REPLACE(STR(?b), \"S\", \"x\", \"i\")",
        "REPLACE(STR(?b), \"(\", \"x\")",
        "ENCODE_FOR_URI(STR(?a))",
        "ENCODE_FOR_URI(?b)",
        "IRI(CONCAT(\"http://example.com/n/\", ENCODE_FOR_URI(STR(?b))))",
        "IRI(\"relative\")",
        "IRI(?a)",
        "<http://www.w3.org/2001/XMLSchema#integer>(?b)",
        "<http://www.w3.org/2001/XMLSchema#decimal>(?b)",
        "<http://www.w3.org/2001/XMLSchema#double>(?b)",
        "<http://www.w3.org/2001/XMLSchema#float>(?b)",
        "<http://www.w3.org/2001/XMLSchema#boolean>(?b)",
        "<http://www.w3.org/2001/XMLSchema#string>(?b)",
        "<http://www.w3.org/2001/XMLSchema#string>(?a)",
        "<http://www.w3.org/2001/XMLSchema#date>(?b)",
        "<http://www.w3.org/2001/XMLSchema#dateTime>(?b)",
        "<http://www.w3.org/2001/XMLSchema#dateTime>(\"2020-01-01T10:00:00Z\")",
        "<http://www.w3.org/2001/XMLSchema#integer>(STR(?b))",
    ];
    let mut rng = Rng::seeded(20_260_931);
    let oracle = QueryOptions {
        ..QueryOptions::default()
    };
    // GROUP_CONCAT values in a canonical order: the parts of each literal sorted (the
    // order of concatenation is open); the result is a simple literal (§18.5.1.7).
    let sorted_parts = |row: &str| -> String {
        row.split('\t')
            .map(
                |term| match term.strip_prefix('"').and_then(|t| t.split_once('"')) {
                    Some((value, rest)) => {
                        let mut parts: Vec<&str> = value.split(',').collect();
                        parts.sort_unstable();
                        let rest = if rest.starts_with('@') { "" } else { rest };
                        format!("\"{}\"{rest}", parts.join(","))
                    }
                    None => term.to_owned(),
                },
            )
            .collect::<Vec<_>>()
            .join("\t")
    };
    let mut checked = 0;
    for _ in 0..40 {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for expression in expressions {
            for text in [
                format!("SELECT ?a ?b ({expression} AS ?x) WHERE {{ ?a ?p ?b }}"),
                format!(
                    "SELECT ?a ?b (COALESCE({expression}, \"none\") AS ?x) WHERE {{ ?a ?p ?b FILTER(isLiteral({expression}) || isIRI({expression}) || ?p = <{EX}p0>) }}"
                ),
            ] {
                let query = SparqlParser::new()
                    .parse_query(&text)
                    .unwrap_or_else(|e| panic!("{e}: {text}"));
                assert!(runs_natively(&query), "{text}");
                let native = rows(
                    evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                    false,
                );
                let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
                assert_eq!(native, expected, "{text}");
                checked += 1;
            }
        }
        for concat in [
            "GROUP_CONCAT(?b; separator=\",\")",
            "GROUP_CONCAT(DISTINCT ?b; separator=\",\")",
            "GROUP_CONCAT(STR(?b); separator=\",\")",
            "GROUP_CONCAT(DISTINCT STR(?p); separator=\",\")",
        ] {
            let text = format!("SELECT ?a ({concat} AS ?x) WHERE {{ ?a ?p ?b }} GROUP BY ?a");
            let query = SparqlParser::new().parse_query(&text).unwrap();
            assert!(runs_natively(&query), "{text}");
            let normalise = |rows: Vec<String>| {
                let mut rows: Vec<String> = rows.iter().map(|r| sorted_parts(r)).collect();
                rows.sort();
                rows
            };
            let native = normalise(rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            ));
            let expected = normalise(rows(reference(&snapshot, &query, &oracle).unwrap(), false));
            assert_eq!(native, expected, "{text}");
            checked += 1;
        }
    }
    assert_eq!(checked, 40 * (24 * 2 + 4));
}

/// Every quad of `engine`, blank nodes written as `_:b`, sorted.
fn contents(engine: &Engine) -> Vec<String> {
    let snapshot = engine.snapshot();
    let blank = |t: String| {
        if t.starts_with("_:") {
            "_:b".to_owned()
        } else {
            t
        }
    };
    let mut out: Vec<String> = snapshot
        .quads_for_pattern(&nrese_engine::QuadPattern::all())
        .map(|q| {
            let q = snapshot.decode_quad(q).unwrap();
            format!(
                "{} {} {} {}",
                blank(q.subject.to_string()),
                q.predicate,
                blank(q.object.to_string()),
                blank(q.graph_name.to_string())
            )
        })
        .collect();
    out.sort();
    out
}

/// DELETE/INSERT … WHERE with the WHERE evaluated natively (over random patterns, with
/// blank nodes, graph variables and named graphs in the templates) changes the store
/// exactly as with the WHERE on the reference evaluator.
#[test]
fn seeded_native_updates_equal_the_reference() {
    use nrese_sparql::UpdateOptions;
    let mut rng = Rng::seeded(20_260_932);
    let templates = [
        (
            "DELETE { ?a ?p ?b }",
            "INSERT { ?b <http://example.com/q> ?a }",
        ),
        (
            "DELETE { ?a <http://example.com/p1> ?b }",
            "INSERT { _:x <http://example.com/r> ?a . _:x <http://example.com/r> ?b }",
        ),
        ("", "INSERT { GRAPH <http://example.com/g> { ?a ?p ?b } }"),
        (
            "DELETE { ?b ?p ?a }",
            "INSERT { GRAPH ?a { ?a <http://example.com/s> ?c } }",
        ),
        ("DELETE { ?a ?p ?b }", ""),
    ];
    let mut checked = 0;
    for _ in 0..60 {
        let data = random_dataset(&mut rng);
        let engines = [
            Engine::new(EngineConfig::default()).unwrap(),
            Engine::new(EngineConfig::default()).unwrap(),
        ];
        for engine in &engines {
            let mut tx = engine.transaction();
            for quad in &data {
                tx.insert(quad.as_ref());
            }
            tx.commit().unwrap();
        }
        for _ in 0..10 {
            let pattern = group_pattern(&mut rng, 0);
            let (delete, insert) = *rng.pick(&templates);
            let text = format!("{delete} {insert} WHERE {{ ?a ?p ?b . {pattern} }}");
            let update = SparqlParser::new()
                .parse_update(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            for (engine, reference) in engines.iter().zip([false, true]) {
                let options = UpdateOptions {
                    ..UpdateOptions::default()
                };
                update_engine(engine, &update, &options, reference);
            }
            let (native, oracle) = (contents(&engines[0]), contents(&engines[1]));
            if native != oracle {
                let only = |a: &[String], b: &[String]| -> Vec<String> {
                    a.iter().filter(|x| !b.contains(x)).cloned().collect()
                };
                panic!(
                    "{text}
only native: {:?}
only the reference: {:?}",
                    only(&native, &oracle),
                    only(&oracle, &native)
                );
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 600);
}

/// A quad one solution deletes and another inserts is present afterwards: every deletion
/// comes before any insertion (SPARQL 1.1 Update 3.1.3), on both paths.
#[test]
fn deletions_precede_insertions() {
    use nrese_sparql::UpdateOptions;
    let text = format!(
        "DELETE {{ ?d <{EX}q> <{EX}y> }} INSERT {{ ?i <{EX}q> <{EX}y> }} WHERE {{ {{ BIND(<{EX}x> AS ?i) }} UNION {{ BIND(<{EX}x> AS ?d) }} }}"
    );
    let update = SparqlParser::new().parse_update(&text).unwrap();
    for reference in [false, true] {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let quad = Quad::new(ex("x"), ex("q"), ex("y"), GraphName::DefaultGraph);
        let mut tx = engine.transaction();
        tx.insert(quad.as_ref());
        tx.commit().unwrap();
        update_engine(&engine, &update, &UpdateOptions::default(), reference);
        assert_eq!(contents(&engine).len(), 1, "reference: {reference}");
    }
}

/// SPARQL JSON, TSV and CSV written straight from the id table are byte for byte what the
/// results serialiser writes from the decoded solutions, over random queries and data with
/// every term kind, number forms and every character the formats escape.
#[test]
fn seeded_direct_results_equal_the_results_serialiser() {
    use nrese_sparql::{ResultsFormat, write_results};
    use nrese_sparql_results::{QueryResultsFormat, QueryResultsSerializer};

    let serialised = |results: QueryResults<'_>, format: QueryResultsFormat| -> Vec<u8> {
        let serializer = QueryResultsSerializer::from_format(format);
        let mut out = Vec::new();
        match results {
            QueryResults::Solutions(solutions) => {
                let mut writer = serializer
                    .serialize_solutions_to_writer(&mut out, solutions.variables().to_vec())
                    .unwrap();
                for solution in solutions {
                    writer.serialize(&solution.unwrap()).unwrap();
                }
                writer.finish().unwrap();
            }
            QueryResults::Boolean(value) => {
                serializer
                    .serialize_boolean_to_writer(&mut out, value)
                    .unwrap();
            }
            QueryResults::Graph(_) => unreachable!(),
        }
        out
    };
    let tricky: Vec<Term> = vec![
        Literal::new_simple_literal("quote \" backslash \\ newline \n tab \t").into(),
        Literal::new_simple_literal("control \u{1} \u{1f} \u{8} \u{c} \r and unicode é ü 漢字 😀")
            .into(),
        Literal::new_language_tagged_literal_unchecked("hello", "en-GB").into(),
        Literal::new_typed_literal(
            "custom",
            nrese_rdf::Datatype::new(NamedNode::new_unchecked("http://example.com/dt")).unwrap(),
        )
        .into(),
        Literal::new_typed_literal("typed string", xsd::STRING).into(),
        nrese_rdf::BlankNode::new_unchecked("b1").into(),
        NamedNode::new_unchecked("http://example.com/a\"b").into(),
        Literal::new_simple_literal("comma, and \"quotes\"").into(),
        Literal::new_typed_literal("+007", xsd::INTEGER).into(),
        Literal::new_typed_literal("1.", xsd::DECIMAL).into(),
        Literal::new_typed_literal(".5e3", xsd::DOUBLE).into(),
        Literal::new_typed_literal("NaN", xsd::DOUBLE).into(),
        Literal::new_typed_literal("1", xsd::BOOLEAN).into(),
    ];
    let mut rng = Rng::seeded(20_260_933);
    let mut checked = 0;
    let covered = |checked: usize| checked > 3000;
    for drawn in 0.. {
        if !draws_on(drawn, 60, covered(checked)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        for (i, object) in tricky.iter().enumerate() {
            let quad = Quad::new(
                ex(&format!("e{}", i % 6)),
                ex("p0"),
                object.clone(),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for _ in 0..25 {
            let (text, _) = random_query(&mut rng);
            let text = match rng.below(4) {
                // A computed value (not in the dictionary) with characters JSON escapes.
                0 if !text.starts_with("SELECT *") => {
                    text.replacen("SELECT", "SELECT (CONCAT(\"\\\"x\\n\", STR(?a)) AS ?z)", 1)
                }
                1 => format!("ASK {{ {} }}", triple(&mut rng)),
                _ => text,
            };
            let Ok(query) = SparqlParser::new().parse_query(&text) else {
                continue;
            };
            for (format, reference) in [
                (ResultsFormat::Json, QueryResultsFormat::Json),
                (ResultsFormat::Tsv, QueryResultsFormat::Tsv),
                (ResultsFormat::Csv, QueryResultsFormat::Csv),
            ] {
                let mut direct = Vec::new();
                let Some(written) = write_results(
                    &snapshot,
                    &query,
                    &QueryOptions::default(),
                    format,
                    None,
                    &mut direct,
                ) else {
                    continue;
                };
                written.unwrap();
                let expected = serialised(
                    evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                    reference,
                );
                assert_eq!(
                    String::from_utf8(direct).unwrap(),
                    String::from_utf8(expected).unwrap(),
                    "{format:?}: {text}"
                );
                checked += 1;
            }
        }
    }
    assert!(covered(checked), "{checked}");
}

/// Results of many blocks are serialised in parallel ([`nrese_sparql::write_results`]):
/// the same bytes as the results serialiser, rows in order, unbound values included.
#[test]
fn large_direct_results_equal_the_results_serialiser() {
    use nrese_sparql::{ResultsFormat, write_results};
    use nrese_sparql_results::{QueryResultsFormat, QueryResultsSerializer};

    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for n in 0..30_000u32 {
        let object: Term = match n % 3 {
            0 => Literal::new_simple_literal(format!(
                "text \"{n}\"
"
            ))
            .into(),
            1 => Literal::new_language_tagged_literal_unchecked(format!("label {n}"), "en").into(),
            _ => Literal::new_typed_literal(format!("{n}"), xsd::INTEGER).into(),
        };
        let quad = Quad::new(
            ex(&format!("s{}", n % 9_000)),
            ex("p"),
            object,
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
        if n % 7 == 0 {
            let quad = Quad::new(
                ex(&format!("s{}", n % 9_000)),
                ex("q"),
                ex(&format!("o{n}")),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let text = "SELECT ?s ?o ?x WHERE { ?s <http://example.com/p> ?o OPTIONAL { ?s <http://example.com/q> ?x } }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    for (format, reference) in [
        (ResultsFormat::Json, QueryResultsFormat::Json),
        (ResultsFormat::Tsv, QueryResultsFormat::Tsv),
        (ResultsFormat::Csv, QueryResultsFormat::Csv),
    ] {
        let mut direct = Vec::new();
        write_results(
            &snapshot,
            &query,
            &QueryOptions::default(),
            format,
            None,
            &mut direct,
        )
        .expect("written directly")
        .unwrap();
        let QueryResults::Solutions(solutions) =
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap()
        else {
            unreachable!()
        };
        let mut expected = Vec::new();
        let mut writer = QueryResultsSerializer::from_format(reference)
            .serialize_solutions_to_writer(&mut expected, solutions.variables().to_vec())
            .unwrap();
        let mut rows = 0;
        for solution in solutions {
            writer.serialize(&solution.unwrap()).unwrap();
            rows += 1;
        }
        writer.finish().unwrap();
        assert_eq!(rows, 30_000);
        assert_eq!(
            String::from_utf8(direct).unwrap(),
            String::from_utf8(expected).unwrap(),
            "{format:?}"
        );
    }
}

/// A random dataset for the merged default graph: statements in the default graph and in
/// three named graphs, a third of them in a second graph as well, and some default-graph
/// statements inferred.
fn load_spread_over_graphs(engine: &Engine, rng: &mut Rng) {
    let graphs = |rng: &mut Rng| -> GraphName {
        match rng.below(4) {
            0 => GraphName::DefaultGraph,
            1 => ex("g0").into(),
            2 => ex("g1").into(),
            _ => ex("e1").into(),
        }
    };
    let mut tx = engine.transaction();
    for quad in random_dataset(rng) {
        let first = graphs(rng);
        if first.is_default_graph() && rng.below(3) == 0 {
            let triple = EncodedTriple::new(
                tx.intern(quad.subject.as_ref().into()),
                tx.intern(quad.predicate.as_ref().into()),
                tx.intern(quad.object.as_ref()),
            );
            tx.insert_inferred(triple);
        } else {
            let copy = Quad::new(
                quad.subject.clone(),
                quad.predicate.clone(),
                quad.object.clone(),
                first,
            );
            tx.insert(copy.as_ref());
        }
        if rng.below(3) == 0 {
            let second = graphs(rng);
            let copy = Quad::new(quad.subject, quad.predicate, quad.object, second);
            tx.insert(copy.as_ref());
        }
    }
    tx.commit().unwrap();
}

/// The merged default graph (`union_default_graph`): the native executor equals the reference evaluator
/// over the merging dataset adapter, on the random queries of the main test and on
/// queries that mix `GRAPH` blocks with merged patterns, under every read model. A
/// statement held by several graphs counts once in both.
#[test]
fn seeded_the_merged_default_graph_equals_the_reference() {
    let mut rng = Rng::seeded(20_260_933);
    let (mut checked, mut fallbacks, mut native_runs, mut native_runs_plain) = (0, 0, 0, 0);
    let covered =
        |checked: usize, fallbacks: usize, native_runs: usize, native_runs_plain: usize| {
            checked > 4000
                && fallbacks * 20 < checked
                && native_runs * 4 > checked * 3
                && native_runs * 20 > native_runs_plain * 19
        };
    for dataset_case in 0.. {
        if !draws_on(
            dataset_case,
            120,
            covered(checked, fallbacks, native_runs, native_runs_plain),
        ) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        load_spread_over_graphs(&engine, &mut rng);
        let snapshot = engine.snapshot();
        for query_case in 0..40 {
            let model = *rng.pick(&[
                ReadModel::Materialised,
                ReadModel::Asserted,
                ReadModel::Inferred,
            ]);
            let native_options = QueryOptions {
                read_model: model,
                union_default_graph: true,
                ..QueryOptions::default()
            };
            let oracle = QueryOptions {
                ..native_options.clone()
            };
            let (text, ordered) = if rng.below(4) == 0 {
                let inner = group_pattern(&mut rng, 0);
                let other = triple(&mut rng);
                let graph =
                    *rng.pick(&["?g", "<http://example.com/g0>", "<http://example.com/e1>"]);
                let text = match rng.below(3) {
                    0 => format!("SELECT * WHERE {{ {other} GRAPH {graph} {{ {inner} }} }}"),
                    1 => format!(
                        "SELECT * WHERE {{ {inner} OPTIONAL {{ GRAPH ?g {{ {other} }} }} }}"
                    ),
                    _ => format!(
                        "SELECT ?g (COUNT(*) AS ?n) WHERE {{ {other} GRAPH ?g {{ {inner} }} }} GROUP BY ?g"
                    ),
                };
                (text, false)
            } else {
                random_query(&mut rng)
            };
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            if !runs_natively(&query) {
                fallbacks += 1;
                continue;
            }
            plan_round_trips(&query);
            let native_in = |options: &QueryOptions| {
                explain_query(&snapshot, &query, options).unwrap().executor == "native"
            };
            native_runs += usize::from(native_in(&native_options));
            native_runs_plain += usize::from(native_in(&QueryOptions {
                read_model: model,
                ..QueryOptions::default()
            }));
            // Equal values may come out in either order under ORDER BY, and MIN and MAX
            // may give any of equal values.
            let native = rows_up_to_equal_values(
                evaluate_query(&snapshot, &query, &native_options).unwrap(),
                ordered,
                has_extremes(&text),
            );
            let context = format!("dataset {dataset_case}, query {query_case}, {model:?}: {text}");
            if let Some(limit) = limited(&text) {
                let unlimited = text[..text.rfind(" LIMIT ").unwrap()].to_owned();
                let query = SparqlParser::new().parse_query(&unlimited).unwrap();
                let mut all = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
                assert_eq!(native.len(), all.len().min(limit), "{context}");
                for row in &native {
                    let position = all.iter().position(|r| r == row);
                    assert!(position.is_some(), "{row} is not a solution: {context}");
                    all.remove(position.unwrap());
                }
            } else {
                let expected = rows_up_to_equal_values(
                    reference(&snapshot, &query, &oracle).unwrap(),
                    ordered,
                    has_extremes(&text),
                );
                assert_eq!(native, expected, "{context}");
            }
            checked += 1;
        }
    }
    // The queries must really have run on the native executor, and about as often as with
    // the plain default graph:
    // what hands a query back at run time (unbound join keys) isn't the merge.
    assert!(
        covered(checked, fallbacks, native_runs, native_runs_plain),
        "{checked} checked, {fallbacks} not native by shape, {native_runs} ran natively, {native_runs_plain} with the plain default graph"
    );
}

/// The shortcuts that read counts or probe the index, in the merged default graph, over
/// data where most statements are held by two or three graphs: `COUNT(*)` of one pattern,
/// `GROUP BY` with row counts, a streamed `LIMIT`, and an index nested-loop join. Each
/// statement must count once (the index itself counts one per graph).
/// By default, this test keeps the query and graph shapes with 1,000 typed subjects. With `NRESE_CHECK_TIER=nightly`, it uses 3,000.
#[test]
fn merged_default_graph_shortcuts_count_statements_once() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let graphs: [GraphName; 3] = [GraphName::DefaultGraph, ex("g0").into(), ex("g1").into()];
    let mut statements = 0usize;
    let mut insert = |subject: NamedNode, predicate: NamedNode, object: NamedNode, i: usize| {
        statements += 1;
        // In one, two or all three graphs.
        for (n, graph) in graphs.iter().enumerate() {
            if n == i % 3 || i.is_multiple_of(2) || (n == 0 && i.is_multiple_of(5)) {
                let quad = Quad::new(
                    subject.clone(),
                    predicate.clone(),
                    object.clone(),
                    graph.clone(),
                );
                tx.insert(quad.as_ref());
            }
        }
    };
    let subjects = size(1_000, 3_000);
    for i in 0..subjects {
        insert(ex(&format!("t{i}")), rdf_type.clone(), ex("T"), i);
        for j in 0..(i % 4) {
            insert(
                ex(&format!("t{i}")),
                ex("p"),
                ex(&format!("o{}", (i * 7 + j) % 900)),
                i + j,
            );
        }
    }
    for i in 0..subjects * 20 {
        insert(
            ex(&format!("u{}", i / 4)),
            ex("p"),
            ex(&format!("o{}", i % 900)),
            i,
        );
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let native_options = QueryOptions {
        union_default_graph: true,
        ..QueryOptions::default()
    };
    let oracle = QueryOptions {
        ..native_options.clone()
    };
    let run = |text: &str, options: &QueryOptions| {
        let query = SparqlParser::new().parse_query(text).unwrap();
        assert!(runs_natively(&query), "{text}");
        rows(evaluate_query(&snapshot, &query, options).unwrap(), false)
    };
    let run_reference = |text: &str| {
        let query = SparqlParser::new().parse_query(text).unwrap();
        rows(reference(&snapshot, &query, &oracle).unwrap(), false)
    };
    let integer = |n: usize| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    assert_eq!(
        run(
            "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
            &native_options
        ),
        [integer(statements)]
    );
    // More quads than statements: the copies are there.
    assert!(snapshot.len() as usize > statements * 3 / 2);
    for text in [
        format!("SELECT (COUNT(*) AS ?n) WHERE {{ ?s a <{EX}T> }}"),
        format!("SELECT (COUNT(*) AS ?n) WHERE {{ ?s <{EX}p> ?o }}"),
        "SELECT ?p (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?p".to_owned(),
        format!("SELECT ?o (COUNT(*) AS ?n) WHERE {{ ?s <{EX}p> ?o }} GROUP BY ?o"),
        format!("SELECT ?x ?y WHERE {{ ?x a <{EX}T> . ?x <{EX}p> ?y }}"),
        format!("SELECT ?x ?y WHERE {{ ?x a <{EX}T> OPTIONAL {{ ?x <{EX}p> ?y }} }}"),
        format!("SELECT ?x ?z WHERE {{ <{EX}t7> <{EX}p> ?y . ?x <{EX}p> ?y . ?x <{EX}p> ?z }}"),
    ] {
        let native = run(&text, &native_options);
        assert!(!native.is_empty(), "{text}");
        assert_eq!(native, run_reference(&text), "{text}");
        let explained = explain_query(
            &snapshot,
            &SparqlParser::new().parse_query(&text).unwrap(),
            &native_options,
        )
        .unwrap();
        assert_eq!(explained.executor, "native", "{text}");
    }
    // The join above must have probed the index: that is the path under test.
    let probes = explain_query(
        &snapshot,
        &SparqlParser::new()
            .parse_query(&format!(
                "SELECT ?x ?z WHERE {{ <{EX}t7> <{EX}p> ?y . ?x <{EX}p> ?y . ?x <{EX}p> ?z }}"
            ))
            .unwrap(),
        &native_options,
    )
    .unwrap();
    assert!(
        probes
            .steps
            .iter()
            .any(|step| step.operator == "index join"),
        "{:?}",
        probes
            .steps
            .iter()
            .map(|s| s.operator.clone())
            .collect::<Vec<_>>()
    );

    // A streamed LIMIT: that many rows, each a distinct solution of the unlimited query.
    let limited = format!("SELECT * WHERE {{ <{EX}t7> ?p ?o FILTER(isIRI(?o)) }} LIMIT 3");
    let all = run_reference(&format!(
        "SELECT * WHERE {{ <{EX}t7> ?p ?o FILTER(isIRI(?o)) }}"
    ));
    let native = run(&limited, &native_options);
    assert_eq!(native.len(), all.len().min(3));
    let distinct: HashSet<&String> = native.iter().collect();
    assert_eq!(
        distinct.len(),
        native.len(),
        "a statement came out twice: {native:?}"
    );
    assert!(native.iter().all(|row| all.contains(row)));
}

/// Updates whose `WHERE` reads the merged default graph change the store the same way on
/// both executors. What an update writes or deletes without `GRAPH` is the default graph.
#[test]
fn seeded_updates_over_the_merged_default_graph_equal_the_reference() {
    use nrese_sparql::UpdateOptions;
    let mut rng = Rng::seeded(20_260_934);
    let templates = [
        (
            "DELETE { ?a ?p ?b }",
            "INSERT { ?b <http://example.com/q> ?a }",
        ),
        ("", "INSERT { GRAPH <http://example.com/g> { ?a ?p ?b } }"),
        (
            "DELETE { GRAPH <http://example.com/g0> { ?a ?p ?b } }",
            "INSERT { ?a <http://example.com/moved> ?b }",
        ),
        ("DELETE { ?a ?p ?b }", ""),
    ];
    let mut changed = 0;
    let covered = |changed: usize| changed > 100;
    for drawn in 0.. {
        if !draws_on(drawn, 60, covered(changed)) {
            break;
        }
        let engines = [
            Engine::new(EngineConfig::default()).unwrap(),
            Engine::new(EngineConfig::default()).unwrap(),
        ];
        let seed = rng.0;
        for engine in &engines {
            rng.0 = seed;
            load_spread_over_graphs(engine, &mut rng);
        }
        for _ in 0..8 {
            // Half simple (so that many updates change something), half arbitrary.
            let pattern = if rng.below(2) == 0 {
                triple(&mut rng)
            } else {
                group_pattern(&mut rng, 0)
            };
            let (delete, insert) = *rng.pick(&templates);
            let text = format!("{delete} {insert} WHERE {{ ?a ?p ?b . {pattern} }}");
            let update = SparqlParser::new()
                .parse_update(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let before = contents(&engines[0]);
            for (engine, reference) in engines.iter().zip([false, true]) {
                let options = UpdateOptions {
                    union_default_graph: true,
                    ..UpdateOptions::default()
                };
                update_engine(engine, &update, &options, reference);
            }
            let (native, oracle) = (contents(&engines[0]), contents(&engines[1]));
            assert_eq!(native, oracle, "{text}");
            changed += usize::from(native != before);
        }
    }
    assert!(covered(changed), "only {changed} updates changed anything");
}

/// A `WHERE` body for the dataset tests: what the default graph of the dataset holds,
/// `GRAPH` with a name or a variable over every kind of pattern (triple patterns, paths,
/// subqueries, `VALUES` and `BIND` without a triple pattern, `MINUS`, (NOT) EXISTS, nested
/// `GRAPH`, the graph variable as a subject or object), and joins of the two. Patterns
/// are connected, so that they have solutions.
///
/// The reference evaluator follows SPARQL 1.1 §18.6 in all of these, so nothing is left
/// out: rows no statement gives (`BIND`, `VALUES`) under any graph name, one outside the
/// dataset too; subqueries and `MINUS` without a variable in common under `GRAPH ?g`.
fn dataset_body(rng: &mut Rng) -> String {
    let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
    let graph = |rng: &mut Rng| {
        rng.pick(&[
            "?g",
            "?g",
            "<http://example.com/g0>",
            "<http://example.com/g1>",
            "<http://example.com/e1>",
            "<http://example.com/g9>",
        ])
        .to_string()
    };
    let path = |rng: &mut Rng| {
        rng.pick(&[
            "<P0>+",
            "(<P0>|<P1>)+",
            "<P1>/<P2>",
            "^<P2>/<P0>",
            "!(<P0>|<P1>)",
            "<P0>|<P3>",
        ])
        .replace("<P", &format!("<{EX}p"))
    };
    match rng.below(16) {
        0 => group_pattern(rng, 0),
        1 => format!(
            "{} GRAPH {} {{ {} }}",
            triple(rng),
            graph(rng),
            group_pattern(rng, 0)
        ),
        // Paths in a named graph, from a free and from a bound start.
        2 => format!("GRAPH {} {{ ?a {} ?c }}", graph(rng), path(rng)),
        3 => format!(
            "GRAPH {} {{ ?a {} ?b . ?b {} ?c }}",
            graph(rng),
            p(rng),
            path(rng)
        ),
        4 => format!(
            "?a {} ?b . GRAPH {} {{ ?b {} ?c }}",
            p(rng),
            graph(rng),
            path(rng)
        ),
        // Zero-length paths from a constant: a term is a node of a graph that names it.
        5 => format!(
            "GRAPH ?g {{ <{EX}e{}> ({}|{})* ?c }}",
            rng.below(7),
            p(rng),
            p(rng)
        ),
        // A subquery.
        6 => format!(
            "GRAPH {} {{ {{ SELECT ?a (COUNT(?b) AS ?n) (MAX(?b) AS ?m) WHERE {{ ?a {} ?b }} GROUP BY ?a }} }}",
            graph(rng),
            p(rng)
        ),
        // MINUS: no variable in common removes nothing.
        7 => {
            format!(
                "GRAPH {} {{ ?a {} ?b MINUS {{ {} {} ?d }} }}",
                graph(rng),
                p(rng),
                rng.pick(&["?a", "?b", "?c"]),
                p(rng)
            )
        }
        // Rows that no triple pattern gives.
        8 | 9 => format!(
            "GRAPH {} {{ {} }}",
            graph(rng),
            *rng.pick(&[
                "",
                "BIND(1 AS ?x)",
                "{ BIND(1 AS ?x) } { BIND(2 AS ?y) }",
                "VALUES ?x { 1 2 }",
                "VALUES (?x ?g) { (1 <http://example.com/g0>) (2 UNDEF) }",
            ])
        ),
        10 => format!(
            "GRAPH {} {{ ?a {} ?b GRAPH ?h {{ ?b {} ?c }} }}",
            graph(rng),
            p(rng),
            p(rng)
        ),
        // The default graph of the dataset, read by paths.
        11 => format!("?a {} ?c . OPTIONAL {{ ?c {} ?d }}", path(rng), p(rng)),
        12 => format!(
            "GRAPH {} {{ ?a {} ?b FILTER {}EXISTS {{ ?b {} ?c }} }}",
            graph(rng),
            p(rng),
            if rng.below(2) == 0 { "NOT " } else { "" },
            p(rng)
        ),
        // The graph's name among its own terms (e1 names a graph and an entity).
        13 => {
            let path = path(rng);
            format!(
                "GRAPH ?g {{ {} }}",
                rng.pick(&[
                    "?g ?p ?b".to_owned(),
                    "?a ?p ?g".to_owned(),
                    "?a ?p ?b BIND(?g AS ?x)".to_owned(),
                    format!("?g {path} ?b"),
                    format!("?a {path} ?g"),
                ])
            )
        }
        14 => format!(
            "GRAPH ?g {{ ?a {} ?b }} GRAPH ?h {{ ?a {} ?c }} FILTER(?g != ?h)",
            p(rng),
            p(rng)
        ),
        _ => format!(
            "{{ ?a {} ?b }} UNION {{ GRAPH {} {{ ?a {} ?b OPTIONAL {{ ?b {} ?c }} }} }}",
            p(rng),
            graph(rng),
            p(rng),
            path(rng)
        ),
    }
}

/// `FROM` and `FROM NAMED` clauses: none, one graph, several (their merge), a graph the
/// store doesn't hold, named graphs only, and both kinds.
fn dataset_clause(rng: &mut Rng) -> String {
    let from: &[&str] = match rng.below(7) {
        0 | 1 => &[],
        2 => &["g0"],
        3 => &["g0", "g1"],
        4 => &["g0", "g1", "e1"],
        5 => &["g9"],
        _ => &["g1", "g9"],
    };
    let named: &[&str] = match rng.below(5) {
        0 | 1 => &[],
        2 => &["g0"],
        3 => &["g1", "e1"],
        _ => &["g0", "g1", "e1", "g9"],
    };
    from.iter()
        .map(|g| format!("FROM <{EX}{g}> "))
        .chain(named.iter().map(|g| format!("FROM NAMED <{EX}{g}> ")))
        .collect()
}

/// The protocol's dataset (`default-graph-uri`, `named-graph-uri`), which replaces the
/// query's: the store's default graph may be one of its default graphs.
fn protocol_dataset(rng: &mut Rng) -> Option<nrese_sparql::QueryDatasetSpecification> {
    let default: Vec<GraphName> = match rng.below(7) {
        0..=2 => return None,
        3 => vec![ex("g0").into()],
        4 => vec![GraphName::DefaultGraph, ex("g1").into()],
        5 => vec![GraphName::DefaultGraph],
        _ => vec![ex("g0").into(), ex("e1").into(), ex("g9").into()],
    };
    let only_the_store_default = default == [GraphName::DefaultGraph];
    let mut dataset = nrese_sparql::QueryDatasetSpecification::new();
    dataset.set_default_graph(default);
    if only_the_store_default || rng.below(2) == 0 {
        dataset.set_available_named_graphs(vec![ex("g1").into(), ex("e1").into()]);
    }
    Some(dataset)
}

/// Datasets (`FROM`, `FROM NAMED`, the protocol's parameters) and `GRAPH` over any
/// pattern run on the native executor and equal the reference evaluator, under every read model and
/// with the store's default graph plain or merged.
#[test]
fn seeded_datasets_and_graph_patterns_equal_the_reference() {
    let mut rng = Rng::seeded(20_260_935);
    let (mut checked, mut with_solutions, mut with_dataset, mut fallbacks) = (0, 0, 0, 0);
    let covered = |checked: usize, with_solutions: usize, with_dataset: usize, fallbacks: usize| {
        fallbacks * 50 < checked && with_solutions * 3 > checked && with_dataset * 2 > checked
    };
    for dataset_case in 0.. {
        if !draws_on(
            dataset_case,
            100,
            covered(checked, with_solutions, with_dataset, fallbacks),
        ) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        load_spread_over_graphs(&engine, &mut rng);
        let snapshot = engine.snapshot();
        for query_case in 0..40 {
            let clause = dataset_clause(&mut rng);
            let body = dataset_body(&mut rng);
            let text = match rng.below(4) {
                0 => format!("SELECT DISTINCT * {clause}WHERE {{ {body} }}"),
                1 => format!("ASK {clause}WHERE {{ {body} }}"),
                _ => format!("SELECT * {clause}WHERE {{ {body} }}"),
            };
            let options = QueryOptions {
                read_model: *rng.pick(&[
                    ReadModel::Materialised,
                    ReadModel::Asserted,
                    ReadModel::Inferred,
                ]),
                union_default_graph: rng.below(3) == 0,
                dataset: protocol_dataset(&mut rng),
                ..QueryOptions::default()
            };
            let context = format!(
                "dataset {dataset_case}, query {query_case}, {:?}, merged {}, protocol {:?}: {text}",
                options.read_model, options.union_default_graph, options.dataset
            );
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            // The random patterns of the main test hold operators that don't run natively
            // yet (EXISTS in an OPTIONAL's condition).
            if !runs_natively(&query) {
                fallbacks += 1;
                continue;
            }
            plan_round_trips(&query);
            // A silent fallback would hide a query the executor can't take.
            assert_eq!(
                explain_query(&snapshot, &query, &options).unwrap().executor,
                "native",
                "{context}"
            );
            let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
            let oracle = QueryOptions { ..options.clone() };
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            assert_same_rows(&native, &expected, &context);
            checked += 1;
            with_solutions += usize::from(!native.is_empty() && native != ["false"]);
            with_dataset += usize::from(!clause.is_empty() || options.dataset.is_some());
        }
    }
    assert!(
        covered(checked, with_solutions, with_dataset, fallbacks),
        "{checked} checked, {fallbacks} not native by shape, {with_solutions} with solutions, {with_dataset} with a dataset"
    );
}

/// What a dataset is (SPARQL 1.1 §13.2), by example and not by comparison: `FROM` alone
/// leaves no named graphs, `FROM NAMED` alone leaves an empty default graph, several
/// `FROM` merge (a statement two of them hold counts once), the protocol's dataset
/// replaces the query's, and `GRAPH` naming a graph outside the dataset has no solutions
/// (§18.6), even for a pattern that reads no statement.
#[test]
fn a_dataset_is_what_the_query_names() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let quad = |s: &str, o: &str, g: GraphName| Quad::new(ex(s), ex("p"), ex(o), g);
    for q in [
        quad("d", "d1", GraphName::DefaultGraph),
        quad("a", "b", ex("g0").into()),
        quad("b", "c", ex("g0").into()),
        quad("a", "b", ex("g1").into()),
        quad("c", "d", ex("g1").into()),
        quad("x", "y", ex("g2").into()),
    ] {
        tx.insert(q.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let count = |text: &str, options: &QueryOptions| -> usize {
        let query = SparqlParser::new().parse_query(text).unwrap();
        assert_eq!(
            explain_query(&snapshot, &query, options).unwrap().executor,
            "native",
            "{text}"
        );
        let native = rows(evaluate_query(&snapshot, &query, options).unwrap(), false);
        let oracle = QueryOptions { ..options.clone() };
        let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
        assert_eq!(native, expected, "{text}");
        native.len()
    };
    let plain = QueryOptions::default();
    let g = |name: &str| format!("<{EX}{name}>");
    let (g0, g1, g2, g9) = (g("g0"), g("g1"), g("g2"), g("g9"));
    for (text, solutions) in [
        ("SELECT * WHERE { ?s ?p ?o }".to_owned(), 1),
        (format!("SELECT * FROM {g0} WHERE {{ ?s ?p ?o }}"), 2),
        // a-b is in both graphs: once in their merge.
        (
            format!("SELECT * FROM {g0} FROM {g1} WHERE {{ ?s ?p ?o }}"),
            3,
        ),
        (
            format!("SELECT * FROM {g0} FROM {g1} WHERE {{ ?s <{EX}p>+ ?o }}"),
            6,
        ),
        (format!("SELECT * FROM {g0} WHERE {{ ?s <{EX}p>+ ?o }}"), 3),
        (format!("SELECT * FROM {g9} WHERE {{ ?s ?p ?o }}"), 0),
        // FROM alone: no named graphs.
        (
            format!("SELECT * FROM {g0} WHERE {{ GRAPH ?g {{ ?s ?p ?o }} }}"),
            0,
        ),
        (
            format!("SELECT * FROM {g0} WHERE {{ GRAPH {g1} {{ ?s ?p ?o }} }}"),
            0,
        ),
        (format!("SELECT * FROM {g0} WHERE {{ GRAPH ?g {{ }} }}"), 0),
        // FROM NAMED alone: an empty default graph.
        (format!("SELECT * FROM NAMED {g0} WHERE {{ ?s ?p ?o }}"), 0),
        (
            format!("SELECT * FROM NAMED {g0} WHERE {{ GRAPH ?g {{ ?s ?p ?o }} }}"),
            2,
        ),
        (
            format!("SELECT * FROM NAMED {g0} WHERE {{ GRAPH {g1} {{ ?s ?p ?o }} }}"),
            0,
        ),
        (
            format!(
                "SELECT * FROM NAMED {g0} FROM NAMED {g2} WHERE {{ GRAPH ?g {{ ?s <{EX}p>+ ?o }} }}"
            ),
            4,
        ),
        (
            format!(
                "SELECT * FROM NAMED {g0} FROM NAMED {g2} FROM NAMED {g9} WHERE {{ GRAPH ?g {{ }} }}"
            ),
            2,
        ),
        // Without a dataset: every named graph, and not the default graph.
        ("SELECT * WHERE { GRAPH ?g { } }".to_owned(), 3),
        (
            format!("SELECT * WHERE {{ GRAPH ?g {{ ?s <{EX}p>+ ?o }} }}"),
            6,
        ),
        (
            format!(
                "SELECT * FROM {g2} FROM NAMED {g0} WHERE {{ ?x ?q ?y GRAPH ?g {{ ?s ?p ?o }} }}"
            ),
            2,
        ),
        // a-b is in g0 as well, which the merge doesn't hold: it counts, once.
        (
            format!("SELECT * FROM {g1} FROM {g2} WHERE {{ ?s ?p ?o }}"),
            3,
        ),
    ] {
        assert_eq!(count(&text, &plain), solutions, "{text}");
    }
    // The store's default graph named in the protocol's dataset.
    for (default, named, text, solutions) in [
        (
            vec![GraphName::DefaultGraph],
            Some(vec![ex("g2").into()]),
            "SELECT * WHERE { ?s ?p ?o }",
            1,
        ),
        (
            vec![GraphName::DefaultGraph],
            Some(vec![ex("g2").into()]),
            "SELECT * WHERE { GRAPH ?g { ?s ?p ?o } }",
            1,
        ),
        (
            vec![GraphName::DefaultGraph, ex("g1").into()],
            None,
            "SELECT * WHERE { ?s ?p ?o }",
            3,
        ),
    ] {
        let mut dataset = nrese_sparql::QueryDatasetSpecification::new();
        dataset.set_default_graph(default);
        if let Some(named) = named {
            dataset.set_available_named_graphs(named);
        }
        let options = QueryOptions {
            dataset: Some(dataset),
            union_default_graph: true,
            ..QueryOptions::default()
        };
        assert_eq!(
            count(text, &options),
            solutions,
            "{text} over {:?}",
            options.dataset
        );
    }
    // The merge of every graph but some (SHACL's data graph), asked for without the union
    // default graph: nothing left out is every graph, as is leaving out a graph the store
    // doesn't hold; the named graphs stay the store's.
    let unknown = || -> GraphName { ex("g9").into() };
    for (left_out, text, solutions) in [
        (vec![], "SELECT * WHERE { ?s ?p ?o }", 5),
        (vec![unknown()], "SELECT * WHERE { ?s ?p ?o }", 5),
        (vec![ex("g0").into()], "SELECT * WHERE { ?s ?p ?o }", 4),
        (
            vec![GraphName::DefaultGraph, ex("g2").into()],
            "SELECT * WHERE { ?s ?p ?o }",
            3,
        ),
        (vec![ex("g0").into()], "SELECT * WHERE { GRAPH ?g { } }", 3),
    ] {
        let mut dataset = nrese_sparql::QueryDatasetSpecification::new();
        dataset.set_default_graph_excluding(left_out.clone());
        let options = QueryOptions {
            dataset: Some(dataset),
            ..QueryOptions::default()
        };
        assert_eq!(
            count(text, &options),
            solutions,
            "{text} without {left_out:?}"
        );
    }
    // Rows no statement gives, under names in and outside the dataset: checked by example
    // and against the reference evaluator.
    let native_count = |text: &str| {
        let query = SparqlParser::new().parse_query(text).unwrap();
        let native = rows(evaluate_query(&snapshot, &query, &plain).unwrap(), false);
        let expected = rows(reference(&snapshot, &query, &plain).unwrap(), false);
        assert_eq!(native, expected, "{text}");
        native.len()
    };
    let subquery = "SELECT ?g ?n WHERE { GRAPH ?g { SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o } } }";
    let query = SparqlParser::new().parse_query(subquery).unwrap();
    let integer = "^^<http://www.w3.org/2001/XMLSchema#integer>";
    assert_eq!(
        rows(evaluate_query(&snapshot, &query, &plain).unwrap(), false),
        [
            format!("{g0}\t\"2\"{integer}"),
            format!("{g1}\t\"2\"{integer}"),
            format!("{g2}\t\"1\"{integer}"),
        ],
        "a subquery under GRAPH ?g runs in each graph"
    );
    for (text, solutions) in [
        (
            "SELECT * WHERE { GRAPH ?g { ?s ?p ?o MINUS { ?x ?y ?z } } }".to_owned(),
            5,
        ),
        (
            format!("SELECT * WHERE {{ GRAPH {g9} {{ VALUES ?x {{ 1 2 }} }} }}"),
            0,
        ),
        (
            format!("SELECT * WHERE {{ GRAPH {g0} {{ VALUES ?x {{ 1 2 }} }} }}"),
            2,
        ),
        (
            format!("SELECT * FROM NAMED {g1} WHERE {{ GRAPH {g0} {{ BIND(1 AS ?x) }} }}"),
            0,
        ),
        (
            format!(
                "SELECT * FROM NAMED {g0} FROM NAMED {g2} WHERE {{ GRAPH ?g {{ VALUES ?x {{ 1 2 }} }} }}"
            ),
            4,
        ),
        (
            format!("SELECT * WHERE {{ GRAPH {g9} {{ <{EX}x> <{EX}p>* ?o }} }}"),
            0,
        ),
        // A BIND to the graph variable keeps the rows of the graph it names.
        (
            format!("SELECT * WHERE {{ GRAPH ?g {{ ?s ?p ?o BIND({g0} AS ?g) }} }}"),
            2,
        ),
        (
            format!("SELECT * WHERE {{ GRAPH {g2} {{ <{EX}x> <{EX}p>* ?o }} }}"),
            2,
        ),
    ] {
        assert_eq!(native_count(&text), solutions, "{text}");
    }
    // The protocol's dataset replaces the query's.
    let mut dataset = nrese_sparql::QueryDatasetSpecification::new();
    dataset.set_default_graph(vec![ex("g2").into()]);
    dataset.set_available_named_graphs(vec![ex("g1").into()]);
    let protocol = QueryOptions {
        dataset: Some(dataset),
        ..QueryOptions::default()
    };
    for (text, solutions) in [
        (format!("SELECT * FROM {g0} WHERE {{ ?s ?p ?o }}"), 1),
        (
            format!("SELECT * FROM NAMED {g0} WHERE {{ GRAPH ?g {{ ?s ?p ?o }} }}"),
            2,
        ),
        (format!("SELECT * WHERE {{ GRAPH {g0} {{ ?s ?p ?o }} }}"), 0),
    ] {
        assert_eq!(count(&text, &protocol), solutions, "{text}");
    }
    // The merged default graph is the store's default only: a dataset names its own.
    let merged = QueryOptions {
        union_default_graph: true,
        ..QueryOptions::default()
    };
    assert_eq!(count("SELECT * WHERE { ?s ?p ?o }", &merged), 5);
    assert_eq!(
        count(&format!("SELECT * FROM {g0} WHERE {{ ?s ?p ?o }}"), &merged),
        2
    );
}

/// Updates with a dataset of their own (`WITH`, `USING`, `USING NAMED`, the protocol's
/// parameters) change the store the same way on both executors.
#[test]
fn seeded_updates_with_a_dataset_equal_the_reference() {
    use nrese_sparql::UpdateOptions;
    let mut rng = Rng::seeded(20_260_936);
    let (mut checked, mut changed) = (0, 0);
    let covered = |checked: usize, changed: usize| checked >= 480 && changed * 4 > checked;
    for drawn in 0.. {
        if !draws_on(drawn, 60, covered(checked, changed)) {
            break;
        }
        let engines = [
            Engine::new(EngineConfig::default()).unwrap(),
            Engine::new(EngineConfig::default()).unwrap(),
        ];
        let seed = rng.0;
        for engine in &engines {
            rng.0 = seed;
            load_spread_over_graphs(engine, &mut rng);
        }
        for _ in 0..8 {
            let p = format!("<{EX}p{}>", rng.below(4));
            let pattern = match rng.below(4) {
                0 => format!("?a {p} ?b"),
                1 => format!("?a {p} ?b . GRAPH ?g {{ ?b ?q ?c }}"),
                2 => format!("?a {p}+ ?b"),
                _ => format!("?a {p} ?b OPTIONAL {{ GRAPH <{EX}g1> {{ ?b ?q ?c }} }}"),
            };
            let template = *rng.pick(&[
                "DELETE { ?a ?p ?b } INSERT { ?b <http://example.com/q> ?a }",
                "INSERT { GRAPH <http://example.com/new> { ?a <http://example.com/q> ?b } }",
                "DELETE { ?a <http://example.com/p0> ?b }",
                "INSERT { ?b <http://example.com/q> ?c }",
            ]);
            let text = match rng.below(5) {
                0 => format!("WITH <{EX}g0> {template} WHERE {{ {pattern} }}"),
                1 => format!("{template} USING <{EX}g0> WHERE {{ {pattern} }}"),
                2 => format!("{template} USING <{EX}g0> USING <{EX}g1> WHERE {{ {pattern} }}"),
                3 => format!(
                    "{template} USING <{EX}e1> USING NAMED <{EX}g0> USING NAMED <{EX}g1> WHERE {{ {pattern} }}"
                ),
                _ => format!("{template} WHERE {{ {pattern} }}"),
            };
            let using = (rng.below(4) == 0).then(|| {
                let mut dataset = nrese_sparql::QueryDatasetSpecification::new();
                dataset.set_default_graph(vec![ex("g1").into(), ex("g0").into()]);
                dataset.set_available_named_graphs(vec![ex("e1").into()]);
                dataset
            });
            let update = SparqlParser::new()
                .parse_update(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let before = contents(&engines[0]);
            for (engine, reference) in engines.iter().zip([false, true]) {
                let options = UpdateOptions {
                    using: using.clone(),
                    ..UpdateOptions::default()
                };
                update_engine(engine, &update, &options, reference);
            }
            let (native, oracle) = (contents(&engines[0]), contents(&engines[1]));
            assert_eq!(native, oracle, "{text} (protocol {using:?})");
            checked += 1;
            changed += usize::from(native != before);
        }
    }
    assert!(
        covered(checked, changed),
        "{changed} of {checked} updates changed something"
    );
}

/// The default graph merged from listed graphs (`FROM <g0> FROM <g1>`) through the
/// shortcuts that read the index directly (an index nested-loop join, a streamed `LIMIT`,
/// `COUNT(*)` of one pattern): each statement once, and none from another graph. The
/// `LIMIT` of one pattern streams until it has its rows, as over one graph. A blank node
/// two graphs share is one node of the merge (the owner's decision, as Jena, GraphDB and
/// Oxigraph; RDF merge, SPARQL 1.1 §13.2, would keep the two apart: two solutions).
#[test]
fn a_merge_of_listed_graphs_takes_no_shortcut_through_other_graphs() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let quad = |s: &str, o: String, g: &str| Quad::new(ex(s), ex("p"), ex(&o), ex(g));
    tx.insert(quad("a", "b".to_owned(), "g0").as_ref());
    for i in 0..40 {
        for g in ["g0", "g1"] {
            tx.insert(quad("b", format!("x{i}"), g).as_ref());
        }
        tx.insert(quad("b", format!("y{i}"), "g2").as_ref());
    }
    for g in ["g0", "g1"] {
        let shared = nrese_rdf::BlankNode::new_unchecked("shared");
        tx.insert(Quad::new(shared, ex("q"), ex("x"), ex(g)).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let from = format!("FROM <{EX}g0> FROM <{EX}g1>");
    for (text, solutions, operator) in [
        (
            format!("SELECT * {from} WHERE {{ <{EX}a> <{EX}p> ?b . ?b <{EX}p> ?c }}"),
            40,
            None,
        ),
        (
            format!("SELECT * {from} WHERE {{ ?b <{EX}p> ?c }} LIMIT 100"),
            41,
            Some(("limit pushdown", "until 100 rows")),
        ),
        (
            format!("SELECT (COUNT(*) AS ?n) {from} WHERE {{ ?b <{EX}p> ?c }}"),
            1,
            None,
        ),
        (
            format!("SELECT * {from} WHERE {{ ?s <{EX}q> ?o }}"),
            1,
            None,
        ),
    ] {
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let options = QueryOptions::default();
        let plan = explain_query(&snapshot, &query, &options).unwrap();
        assert_eq!(plan.executor, "native");
        if let Some((operator, detail)) = operator {
            assert!(
                plan.steps
                    .iter()
                    .any(|s| s.operator == operator && s.detail.ends_with(detail)),
                "{text}: no {operator} {detail}"
            );
        }
        let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
        assert_eq!(native.len(), solutions, "{text}");
        assert!(
            native.iter().all(|row| !row.contains("/y")),
            "{text}: {native:?}"
        );
        if text.contains("COUNT") {
            assert!(native[0].starts_with("\"41\""), "{text}: {native:?}");
        }
    }
}

/// Joins in a default graph merged from several graphs (`FROM`, the protocol's dataset, the
/// merge of every graph, a restricted reader's readable graphs) and in `GRAPH`, run by
/// index probes and by scans ([`QueryOptions::index_joins`]): both equal the reference
/// evaluator (a restricted reader's on the dataset of its readable graphs). A third of the
/// statements are in a second graph too: a probe skips the graphs outside the set and
/// gives a statement once.
#[test]
fn seeded_joins_over_graph_sets_by_probes_and_by_scans_equal_the_reference() {
    use nrese_rdf::NamedOrBlankNode;
    use nrese_sparql::{GraphAccess, GraphPatterns, QueryDatasetSpecification};
    let mut rng = Rng::seeded(20_261_019);
    let (mut checked, mut probed, mut with_solutions) = (0, 0, 0);
    let covered = |checked: usize, probed: usize, with_solutions: usize| {
        checked > 200 && probed * 2 > checked && with_solutions * 3 > checked
    };
    let graph = |rng: &mut Rng| -> GraphName {
        match rng.below(4) {
            0 => GraphName::DefaultGraph,
            n => ex(&format!("g{}", n - 1)).into(),
        }
    };
    let named = |graphs: &[&str]| -> Vec<NamedOrBlankNode> {
        graphs.iter().map(|g| ex(g).into()).collect()
    };
    let dataset = |default: Vec<GraphName>, named: Vec<NamedOrBlankNode>| {
        let mut dataset = QueryDatasetSpecification::new();
        dataset.set_default_graph(default);
        dataset.set_available_named_graphs(named);
        Some(dataset)
    };
    for drawn in 0.. {
        if !draws_on(drawn, 6, covered(checked, probed, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in skewed_dataset(&mut rng) {
            let copies = 1 + usize::from(rng.below(3) == 0);
            for _ in 0..copies {
                let g = graph(&mut rng);
                let copy = Quad::new(
                    quad.subject.clone(),
                    quad.predicate.clone(),
                    quad.object.clone(),
                    g,
                );
                tx.insert(copy.as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..40 {
            let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(3));
            let rare = format!("?a <{EX}rare> ?b .");
            let body = match rng.below(7) {
                0 => format!("{rare} ?b {} ?c .", p(&mut rng)),
                1 => format!("{rare} ?b {} ?c . ?c <{EX}name> ?n .", p(&mut rng)),
                2 => format!("{rare} ?a {} ?c . ?c {} ?d .", p(&mut rng), p(&mut rng)),
                3 => format!("{rare} OPTIONAL {{ ?b {} ?c }}", p(&mut rng)),
                4 => format!("{rare} ?c {} ?d FILTER(?c = ?b)", p(&mut rng)),
                5 => format!("GRAPH ?g {{ {rare} ?b {} ?c }}", p(&mut rng)),
                _ => format!("{rare} GRAPH ?g {{ ?b {} ?c }}", p(&mut rng)),
            };
            let from = |graphs: &[&str]| -> String {
                graphs.iter().map(|g| format!("FROM <{EX}{g}> ")).collect()
            };
            let (clause, options, oracle) = match rng.below(5) {
                0 => (from(&["g0", "g1"]), QueryOptions::default(), None),
                1 => (
                    format!(
                        "{}FROM NAMED <{EX}g1> FROM NAMED <{EX}g2> ",
                        from(&["g0", "g1", "g2"])
                    ),
                    QueryOptions::default(),
                    None,
                ),
                2 => {
                    let default = vec![GraphName::DefaultGraph, ex("g1").into(), ex("g2").into()];
                    let options = QueryOptions {
                        dataset: dataset(default, named(&["g0", "g1"])),
                        ..QueryOptions::default()
                    };
                    (String::new(), options, None)
                }
                3 => {
                    let options = QueryOptions {
                        union_default_graph: true,
                        ..QueryOptions::default()
                    };
                    (String::new(), options, None)
                }
                _ => {
                    let access = GraphAccess {
                        patterns: GraphPatterns {
                            graphs: vec![format!("{EX}g0"), format!("{EX}g1")],
                            default_graph: rng.below(2) == 0,
                            ..GraphPatterns::default()
                        },
                        inferred: true,
                        ..GraphAccess::default()
                    };
                    let mut default: Vec<GraphName> = vec![ex("g0").into(), ex("g1").into()];
                    if access.patterns.default_graph {
                        default.push(GraphName::DefaultGraph);
                    }
                    let oracle = QueryOptions {
                        dataset: dataset(default, named(&["g0", "g1"])),
                        ..QueryOptions::default()
                    };
                    let options = QueryOptions {
                        union_default_graph: true,
                        access: Some(std::sync::Arc::new(access)),
                        ..QueryOptions::default()
                    };
                    (String::new(), options, Some(oracle))
                }
            };
            let text = format!("SELECT * {clause}WHERE {{ {body} }}");
            let context = format!("dataset {drawn}, query {query_case}: {text}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let oracle = oracle.unwrap_or_else(|| options.clone());
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            for index_joins in [Some(true), Some(false)] {
                let options = QueryOptions {
                    index_joins,
                    ..options.clone()
                };
                let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
                assert_same_rows(&native, &expected, &format!("{context}, {index_joins:?}"));
            }
            let probes = QueryOptions {
                index_joins: Some(true),
                ..options
            };
            let plan = explain_query(&snapshot, &query, &probes).unwrap();
            assert_eq!(plan.executor, "native", "{context}");
            probed += usize::from(plan.steps.iter().any(|s| s.operator == "index join"));
            with_solutions += usize::from(!expected.is_empty());
            checked += 1;
        }
    }
    assert!(
        covered(checked, probed, with_solutions),
        "{checked} checked, {probed} probed, {with_solutions} with solutions"
    );
}

/// An `EXISTS` for [`seeded_exists_equal_the_reference`]: over any pattern, correlated with the outer
/// solution through the variables it binds, through filters at its top, or deeper (inside
/// an OPTIONAL, MINUS or BIND, where the native executor hands the query back).
fn exists_pattern(rng: &mut Rng) -> String {
    let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
    let outer = |rng: &mut Rng| rng.pick(&["?a", "?b", "?c"]).to_string();
    match rng.below(24) {
        0 => format!("?b {} ?x", p(rng)),
        1 => format!("?x {} {}", p(rng), outer(rng)),
        // Correlated filters at the top.
        2 => format!("?x {} ?y FILTER(?y > {})", p(rng), outer(rng)),
        3 => format!("?a {} ?y FILTER(?y != ?b && ?y != {})", p(rng), outer(rng)),
        4 => format!("?x {} ?y FILTER(sameTerm(?x, {}))", p(rng), outer(rng)),
        5 => format!("{{ ?b {} ?x }} UNION {{ ?x {} ?b }}", p(rng), p(rng)),
        6 => format!("?a {}+ ?x", p(rng)),
        7 => format!("?a {} ?x OPTIONAL {{ ?x {} ?y }}", p(rng), p(rng)),
        8 => format!("VALUES ?b {{ <{EX}e1> 3 \"s1\"@en }}"),
        9 => format!(
            "{{ SELECT ?a (COUNT(?x) AS ?n) WHERE {{ ?a {} ?x }} GROUP BY ?a }} FILTER(?n > 1)",
            p(rng)
        ),
        10 => format!("?a {} ?x MINUS {{ ?x {} ?y }}", p(rng), p(rng)),
        11 => format!(
            "?a {} ?x FILTER NOT EXISTS {{ ?x {} {} }}",
            p(rng),
            p(rng),
            outer(rng)
        ),
        // Deeper correlation: the general evaluator's.
        12 => format!(
            "?x {} ?y OPTIONAL {{ ?y {} {} }}",
            p(rng),
            p(rng),
            outer(rng)
        ),
        13 => format!(
            "?x {} ?y BIND({} AS ?z) FILTER(?z = ?y)",
            p(rng),
            outer(rng)
        ),
        14 => format!("?x {} ?y MINUS {{ ?y {} {} }}", p(rng), p(rng), outer(rng)),
        // A subquery's own variable that shares a name with an outer one isn't the outer one.
        15 => format!(
            "{{ SELECT ?x WHERE {{ ?x {} ?y OPTIONAL {{ ?y {} {} }} }} }}",
            p(rng),
            p(rng),
            outer(rng)
        ),
        16 => format!("{{ SELECT ?b WHERE {{ ?b {} ?y }} LIMIT 1 }}", p(rng)),
        // Triple patterns alone: over two values of the row, meeting in one value, linked
        // through a variable of their own, with one twice, and sharing nothing with the row.
        17 => format!("?a {} {}", p(rng), outer(rng)),
        18 => format!("?a ?x {}", outer(rng)),
        19 => format!("?b {} ?x ; {} ?y", p(rng), p(rng)),
        20 => format!("?x {} ?b . ?b {} ?y", p(rng), p(rng)),
        21 => format!("?b {} ?x . ?x {} ?y", p(rng), p(rng)),
        22 => format!("?x {} ?x . ?x {} {}", p(rng), p(rng), outer(rng)),
        _ => format!("?x {} ?y", p(rng)),
    }
}

/// `EXISTS` over any pattern and anywhere an expression may stand (FILTER, inside `||`
/// and `!`, BIND, an OPTIONAL's condition, under GRAPH, a sort key, behind a cast), correlated with
/// the outer solution in every way, on outer solutions with unbound variables: equal to the reference evaluator,
/// and on the native executor wherever the correlation allows. MINUS of the same patterns
/// too. Each query runs by the estimates, and with index joins forced and switched off, so
/// that the pattern is looked up at the rows' values wherever it can be. A query sorted by an
/// `EXISTS` selects its key too: its rows come in the key's order (SPARQL 1.1 §15.1), and a `LIMIT`
/// keeps the keys that come first, whatever the order of rows with one key.
#[test]
fn seeded_exists_equal_the_reference() {
    let mut rng = Rng::seeded(20_260_937);
    let (mut checked, mut native_runs, mut with_solutions, mut looked) = (0, 0, 0, 0);
    let mut sorted_runs = [0, 0];
    // Of the sorted runs about one in eight has both keys.
    let covered = |checked: usize,
                   native_runs: usize,
                   with_solutions: usize,
                   sorted: [usize; 2]| {
        native_runs * 10 > checked * 7 && with_solutions * 2 > checked && sorted[1] * 16 > sorted[0]
    };
    for drawn in 0.. {
        if !draws_on(
            drawn,
            80,
            covered(checked, native_runs, with_solutions, sorted_runs),
        ) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        load_spread_over_graphs(&engine, &mut rng);
        let snapshot = engine.snapshot();
        for query_case in 0..65 {
            let outer = match rng.below(8) {
                // Rows given: a term no statement has, a literal, one unbound, one twice.
                0 => format!(
                    "VALUES (?a ?b) {{ (<{EX}e1> 3) (<{EX}e2> UNDEF) (<{EX}none> <{EX}e1>) (<{EX}e1> 3) (\"s1\"@en <{EX}e2>) }}"
                ),
                1 => format!("VALUES ?b {{ <{EX}e1> <{EX}e2> 3 <{EX}e1> }}"),
                // No rows.
                2 => format!("?a <{EX}none> ?b"),
                _ => format!(
                    "?a <{EX}p{}> ?b . {}",
                    rng.below(4),
                    if rng.below(2) == 0 {
                        format!("OPTIONAL {{ ?b <{EX}p{}> ?c }}", rng.below(4))
                    } else {
                        format!("?b <{EX}p{}> ?c", rng.below(4))
                    }
                ),
            };
            let exists = exists_pattern(&mut rng);
            // Outside an EXISTS, which puts the row's value in, a LIMIT may give any row.
            let whole = exists.replace(" LIMIT 1", "");
            let not = if rng.below(3) == 0 { "NOT " } else { "" };
            // Without a cast the key is sorted by other code.
            let cast = rng.pick(&[
                "",
                "<http://www.w3.org/2001/XMLSchema#integer>",
                "<http://www.w3.org/2001/XMLSchema#string>",
                "<http://www.w3.org/2001/XMLSchema#boolean>",
            ]);
            let key = format!("{cast}({not}EXISTS {{ {exists} }})");
            let mut sorted = None;
            let text = match rng.below(13) {
                0 | 1 => format!("SELECT * WHERE {{ {outer} FILTER {not}EXISTS {{ {exists} }} }}"),
                2 => format!(
                    "SELECT * WHERE {{ {outer} FILTER(BOUND(?c) || {not}EXISTS {{ {exists} }}) }}"
                ),
                3 => format!("SELECT * WHERE {{ {outer} BIND({not}EXISTS {{ {exists} }} AS ?e) }}"),
                4 => format!(
                    "SELECT * WHERE {{ ?a <{EX}p{}> ?b OPTIONAL {{ ?b <{EX}p{}> ?c FILTER {not}EXISTS {{ {exists} }} }} }}",
                    rng.below(4),
                    rng.below(4)
                ),
                5 => format!(
                    "SELECT * WHERE {{ GRAPH ?g {{ {outer} FILTER {not}EXISTS {{ {exists} }} }} }}"
                ),
                6 => format!(
                    "SELECT * WHERE {{ GRAPH <{EX}g0> {{ {outer} FILTER {not}EXISTS {{ {exists} }} }} }}"
                ),
                7 => format!("SELECT * WHERE {{ {outer} MINUS {{ {whole} }} }}"),
                8 => format!(
                    "SELECT * WHERE {{ GRAPH {} {{ {outer} MINUS {{ {whole} }} }} }}",
                    rng.pick(&["?g", "<http://example.com/g1>"])
                ),
                9 => format!("SELECT * WHERE {{ {outer} BIND({key} AS ?e) }}"),
                form @ (10 | 11) => {
                    let descending = rng.below(2) == 0;
                    sorted = Some(descending);
                    let direction = if descending { "DESC" } else { "ASC" };
                    let (others, limit) = match form {
                        10 => (" ?a ?b", String::new()),
                        _ => ("", format!(" LIMIT {}", 1 + rng.below(4))),
                    };
                    format!(
                        "SELECT ({key} AS ?e){others} WHERE {{ {outer} }} ORDER BY {direction}({key}){limit}"
                    )
                }
                _ => format!(
                    "SELECT ?a (COUNT(*) AS ?n) WHERE {{ {outer} FILTER {not}EXISTS {{ {exists} }} }} GROUP BY ?a"
                ),
            };
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let options = QueryOptions {
                read_model: *rng.pick(&[ReadModel::Materialised, ReadModel::Asserted]),
                union_default_graph: rng.below(2) == 0,
                ..QueryOptions::default()
            };
            let context = format!(
                "query {query_case}, merged {}: {text}",
                options.union_default_graph
            );
            if runs_natively(&query) {
                assert_eq!(
                    explain_query(&snapshot, &query, &options).unwrap().executor,
                    "native",
                    "{context}"
                );
                native_runs += 1;
            }
            let oracle = QueryOptions { ..options.clone() };
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            for index_joins in [None, Some(true), Some(false)] {
                let options = QueryOptions {
                    index_joins,
                    ..options.clone()
                };
                let mut native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), true);
                if let Some(descending) = sorted {
                    // The values of one cast sort as their texts do.
                    let mut keys: Vec<&str> = native
                        .iter()
                        .map(|row| row.split('\t').next().unwrap())
                        .collect();
                    if descending {
                        keys.reverse();
                    }
                    assert!(
                        keys.is_sorted(),
                        "{context}, {index_joins:?}: out of order: {native:?}"
                    );
                    sorted_runs[0] += 1;
                    sorted_runs[1] += usize::from(keys.first() != keys.last());
                }
                native.sort();
                assert_same_rows(&native, &expected, &format!("{context}, {index_joins:?}"));
            }
            let forced = QueryOptions {
                index_joins: Some(true),
                ..options
            };
            let plan = explain_query(&snapshot, &query, &forced).unwrap();
            looked += usize::from(plan.steps.iter().any(|s| s.operator == "index look"));
            checked += 1;
            with_solutions += usize::from(!expected.is_empty());
        }
    }
    assert!(
        looked * 20 > checked,
        "{checked} checked, {looked} looked up at the rows' values"
    );
    assert!(
        covered(checked, native_runs, with_solutions, sorted_runs),
        "{checked} checked, {native_runs} native (a quarter of the EXISTS patterns are correlated deeper than the native executor takes), {with_solutions} with solutions, sorted runs and those with both keys {sorted_runs:?}"
    );
}

/// DESCRIBE over variables, IRIs and `*`, in the store's default graph, the merged one and
/// a dataset's, with blank node objects (described in turn, chains and a cycle among them):
/// the native executor answers it, as the reference evaluator does.
#[test]
fn seeded_describe_equals_the_reference() {
    use nrese_rdf::BlankNode;
    let mut rng = Rng::seeded(20_260_938);
    let mut checked = 0;
    for _ in 0..40 {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        load_spread_over_graphs(&engine, &mut rng);
        let mut tx = engine.transaction();
        let (b0, b1) = (BlankNode::default(), BlankNode::default());
        for (s, p, o) in [
            (ex("e1").into(), ex("p1"), Term::from(b0.clone())),
            (b0.clone().into(), ex("p2"), b1.clone().into()),
            (b1.clone().into(), ex("p2"), b0.clone().into()),
            (b1.clone().into(), ex("p3"), ex("e2").into()),
        ] {
            let s: nrese_rdf::NamedOrBlankNode = s;
            tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for _ in 0..25 {
            let p = rng.below(4);
            let text = match rng.below(6) {
                0 => format!("DESCRIBE ?a WHERE {{ ?a <{EX}p{p}> ?b }}"),
                1 => format!("DESCRIBE ?a ?b WHERE {{ ?a <{EX}p{p}> ?b }}"),
                2 => format!("DESCRIBE <{EX}e{}>", rng.below(7)),
                // Which rows a LIMIT keeps is open without an order that fixes them.
                3 => format!("DESCRIBE * WHERE {{ ?a <{EX}p{p}> ?b }} ORDER BY ?a ?b LIMIT 3"),
                4 => format!("DESCRIBE ?a FROM <{EX}g0> WHERE {{ ?a <{EX}p{p}> ?b }}"),
                _ => format!("DESCRIBE <{EX}e1> ?b WHERE {{ <{EX}e1> ?p ?b }}"),
            };
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let options = QueryOptions {
                union_default_graph: rng.below(3) == 0,
                ..QueryOptions::default()
            };
            assert!(runs_natively(&query), "{text}");
            assert_eq!(
                explain_query(&snapshot, &query, &options).unwrap().executor,
                "native"
            );
            let native = graph(evaluate_query(&snapshot, &query, &options).unwrap());
            let oracle = QueryOptions { ..options.clone() };
            let expected = graph(reference(&snapshot, &query, &oracle).unwrap());
            assert_eq!(
                native, expected,
                "{text} (merged {})",
                options.union_default_graph
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 1000);
}

/// Promotion, checked arithmetic and aggregate error handling at the shared numeric
/// boundary, compared term for term across native and reference execution paths.
#[test]
fn numeric_expressions_and_totals_equal_the_reference() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let check = |body: String| {
        let text = format!("PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> {body}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        assert!(runs_natively(&query), "{text}");
        assert_eq!(
            rows(evaluate_query(&snapshot, &query, &options).unwrap(), false),
            rows(reference(&snapshot, &query, &options).unwrap(), false),
            "{text}"
        );
    };
    let values = [
        "0",
        "1",
        "-1",
        "9223372036854775807",
        "-9223372036854775808",
        "1.5",
        "-0.5",
        "1e0",
        "\"2.5\"^^xsd:float",
        "\"-0\"^^xsd:float",
        "\"INF\"^^xsd:double",
        "\"-INF\"^^xsd:double",
        "\"NaN\"^^xsd:float",
        "\"NaN\"^^xsd:double",
        "\"01\"^^xsd:int",
        "\"bad\"^^xsd:integer",
        "\"text\"",
        "UNDEF",
    ];
    // The reference shares expression and aggregate value semantics, but evaluates
    // groups independently of the native fast paths. Fixed value expectations below
    // separately guard arithmetic itself.
    for left in values {
        check(format!(
            "SELECT (-?a AS ?neg) (ABS(?a) AS ?abs) (CEIL(?a) AS ?ceil) \
             (FLOOR(?a) AS ?floor) (ROUND(?a) AS ?round) {{ VALUES ?a {{ {left} }} }}"
        ));
        for right in values {
            check(format!(
                "SELECT (?a + ?b AS ?add) (?a - ?b AS ?sub) (?a * ?b AS ?mul) \
                 (?a / ?b AS ?div) {{ VALUES (?a ?b) {{ ({left} {right}) }} }}"
            ));
            // Variable, memoised expression and DISTINCT/general aggregate paths.
            for argument in ["?v", "(?v + 0)", "DISTINCT ?v"] {
                check(format!(
                    "SELECT (SUM({argument}) AS ?sum) (AVG({argument}) AS ?avg) \
                     {{ VALUES ?v {{ {left} {right} }} }}"
                ));
            }
        }
    }
    for values in ["", "UNDEF", "1 UNDEF", "1 1 2"] {
        check(format!(
            "SELECT (SUM(?v) AS ?sum) (AVG(?v) AS ?avg) (COUNT(?v) AS ?count) \
             (MIN(?v) AS ?min) (MAX(?v) AS ?max) {{ VALUES ?v {{ {values} }} }}"
        ));
    }
}

/// Fixed expectations, independent of the shared expression evaluator and SUM/AVG
/// helpers used by the reference. Check lexical value, datatype and unbound results.
#[test]
fn numeric_values_keep_their_sparql_semantics() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    let check = |body: String, expected: Option<(&str, nrese_rdf::DatatypeRef<'_>)>| {
        let text = format!("PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> {body}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let QueryResults::Solutions(mut solutions) =
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap()
        else {
            panic!("expected solutions: {text}");
        };
        let solution = solutions.next().unwrap().unwrap();
        let expected = expected
            .map(|(value, datatype)| Term::from(Literal::new_typed_literal(value, datatype)));
        assert_eq!(solution.get("result"), expected.as_ref(), "{text}");
        assert!(solutions.next().is_none(), "{text}");
    };
    for (expression, expected) in [
        ("1 + 2", Some(("3", xsd::INTEGER))),
        ("1 + 2.5", Some(("3.5", xsd::DECIMAL))),
        ("1.0 + \"2.5\"^^xsd:float", Some(("3.5", xsd::FLOAT))),
        ("\"2.5\"^^xsd:float + 1e0", Some(("3.5", xsd::DOUBLE))),
        ("1 / 2", Some(("0.5", xsd::DECIMAL))),
        ("1 / 0", None),
        ("1.0 / 0.0", None),
        ("1e0 / 0e0", Some(("INF", xsd::DOUBLE))),
        ("0e0 / 0e0", Some(("NaN", xsd::DOUBLE))),
        ("\"NaN\"^^xsd:float + 1", Some(("NaN", xsd::FLOAT))),
        ("9223372036854775807 + 1", None),
        ("-9223372036854775808 - 1", None),
        ("9223372036854775807 * 2", None),
        ("-(-9223372036854775808)", None),
        ("ABS(-9223372036854775808)", None),
        ("ROUND(-0.5)", Some(("0", xsd::DECIMAL))),
        (
            "\"PT1H\"^^xsd:dayTimeDuration + \"PT30M\"^^xsd:dayTimeDuration",
            Some(("PT1H30M", xsd::DAY_TIME_DURATION)),
        ),
        ("\"text\" + 1", None),
    ] {
        check(format!("SELECT ({expression} AS ?result) {{}}"), expected);
    }
    for (values, sum, average) in [
        ("", Some(("0", xsd::INTEGER)), Some(("0", xsd::INTEGER))),
        (
            "1 2",
            Some(("3", xsd::INTEGER)),
            Some(("1.5", xsd::DECIMAL)),
        ),
        (
            "1 2.5",
            Some(("3.5", xsd::DECIMAL)),
            Some(("1.75", xsd::DECIMAL)),
        ),
        (
            "1 \"2.5\"^^xsd:float",
            Some(("3.5", xsd::FLOAT)),
            Some(("1.75", xsd::FLOAT)),
        ),
        (
            "1 2.5e0",
            Some(("3.5", xsd::DOUBLE)),
            Some(("1.75", xsd::DOUBLE)),
        ),
        (
            "1 \"NaN\"^^xsd:float",
            Some(("NaN", xsd::FLOAT)),
            Some(("NaN", xsd::FLOAT)),
        ),
        ("9223372036854775807 1", None, None),
        ("1 UNDEF", None, None),
        ("UNDEF", None, Some(("0", xsd::INTEGER))),
        ("UNDEF UNDEF", None, Some(("0", xsd::INTEGER))),
        ("1 \"text\"", None, None),
        ("\"text\" \"other\"", None, None),
        (
            "\"P1M\"^^xsd:yearMonthDuration \"P3M\"^^xsd:yearMonthDuration",
            Some(("P4M", xsd::YEAR_MONTH_DURATION)),
            Some(("P2M", xsd::YEAR_MONTH_DURATION)),
        ),
        (
            "\"PT1H\"^^xsd:dayTimeDuration \"PT2H\"^^xsd:dayTimeDuration",
            Some(("PT3H", xsd::DAY_TIME_DURATION)),
            Some(("PT1H30M", xsd::DAY_TIME_DURATION)),
        ),
        (
            "\"P1M\"^^xsd:yearMonthDuration \"PT1H\"^^xsd:dayTimeDuration",
            None,
            None,
        ),
    ] {
        for (function, expected) in [("SUM", sum), ("AVG", average)] {
            check(
                format!("SELECT ({function}(?v) AS ?result) {{ VALUES ?v {{ {values} }} }}"),
                expected,
            );
        }
    }
}

/// SPARQL 1.1 §18.5.1.2 drops erring arguments from Count; by §18.5.1.3 and §18.5.1.4 a
/// Sum over an error is an error, and Avg(M) is "0"^^xsd:integer where Count(M) = 0 and
/// Sum(M) / Count(M) otherwise. Four groups whose arguments all err, all succeed, mix, or
/// err by a division by zero, so each aggregate has its own answer per group: whole rows
/// (the key with its aggregate) as written, planned, streamed and by the reference, and
/// one implicit group. (The bare values' table is `numeric_values_keep_their_sparql_semantics`.)
#[test]
fn aggregates_by_group_drop_erring_arguments_from_the_count() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let values: [(&str, &str, Term); 8] = [
        ("a1", "g1", Literal::new_simple_literal("a").into()),
        ("a2", "g1", Literal::new_simple_literal("b").into()),
        ("b1", "g2", Literal::from(1_i64).into()),
        ("b2", "g2", Literal::from(2_i64).into()),
        ("c1", "g3", Literal::new_simple_literal("c").into()),
        ("c2", "g3", Literal::from(4_i64).into()),
        ("d1", "g4", Literal::from(0_i64).into()),
        ("d2", "g4", Literal::from(0_i64).into()),
    ];
    for (s, g, v) in values {
        tx.insert(Quad::new(ex(s), ex("group"), ex(g), GraphName::DefaultGraph).as_ref());
        tx.insert(Quad::new(ex(s), ex("val"), v, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let typed = |n: &str, t: &str| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#{t}>");
    let (zero, undef) = (typed("0", "integer"), "UNDEF".to_owned());
    let reciprocal_mean = [
        zero.clone(),
        typed("0.75", "decimal"),
        undef.clone(),
        zero.clone(),
    ];
    // Per aggregate, the answers of g1 ("a", "b"), g2 (1, 2), g3 ("c", 4) and g4 (0, 0).
    let cases = [
        (
            "AVG(?v * 1)",
            [
                zero.clone(),
                typed("1.5", "decimal"),
                undef.clone(),
                typed("0", "decimal"),
            ],
        ),
        ("AVG(1 / ?v)", reciprocal_mean.clone()),
        ("AVG(DISTINCT (1 / ?v))", reciprocal_mean),
        (
            "AVG(?v)",
            [
                undef.clone(),
                typed("1.5", "decimal"),
                undef.clone(),
                typed("0", "decimal"),
            ],
        ),
        (
            "SUM(1 / ?v)",
            [
                undef.clone(),
                typed("1.5", "decimal"),
                undef.clone(),
                undef.clone(),
            ],
        ),
        (
            "COUNT(1 / ?v)",
            [
                zero.clone(),
                typed("2", "integer"),
                typed("1", "integer"),
                zero.clone(),
            ],
        ),
    ];
    let routes = [
        (
            "as written",
            QueryOptions {
                as_written: true,
                ..QueryOptions::default()
            },
        ),
        ("planned", QueryOptions::default()),
        (
            "streamed",
            QueryOptions {
                stream_rows: Some(1),
                ..QueryOptions::default()
            },
        ),
    ];
    let check = |text: &str, expected: &[String]| {
        let query = SparqlParser::new().parse_query(text).unwrap();
        for (route, options) in &routes {
            let found = rows(evaluate_query(&snapshot, &query, options).unwrap(), false);
            assert_eq!(found, expected, "{route}: {text}");
        }
        let reference = rows(
            reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        assert_eq!(reference, expected, "reference: {text}");
    };
    for (aggregate, answers) in &cases {
        let text = format!(
            "SELECT ?g ({aggregate} AS ?a) WHERE {{ ?s <{EX}group> ?g . ?s <{EX}val> ?v }} GROUP BY ?g"
        );
        let expected: Vec<String> = answers
            .iter()
            .enumerate()
            .map(|(i, answer)| format!("<{EX}g{}>\t{answer}", i + 1))
            .collect();
        check(&text, &expected);
    }
    let implicit =
        format!("SELECT (AVG(1 / ?v) AS ?a) WHERE {{ ?s <{EX}group> <{EX}g1> ; <{EX}val> ?v }}");
    check(&implicit, std::slice::from_ref(&zero));
    // COUNTs beside a SUM whose values are all numbers: a term that is no number (a
    // string) counts, an error (a division by zero) doesn't.
    let beside = format!(
        "SELECT ?g (SUM(?v) AS ?t) (COUNT(STR(?v)) AS ?n) (COUNT(1 / ?v) AS ?r) \
         WHERE {{ ?s <{EX}group> ?g . ?s <{EX}val> ?v FILTER(isNumeric(?v)) }} GROUP BY ?g"
    );
    let int = |n: &str| typed(n, "integer");
    let expected = [
        format!("<{EX}g2>\t{}\t{}\t{}", int("3"), int("2"), int("2")),
        format!("<{EX}g3>\t{}\t{}\t{}", int("4"), int("1"), int("1")),
        format!("<{EX}g4>\t{}\t{}\t{}", int("0"), int("2"), int("0")),
    ];
    check(&beside, &expected);
}

/// Aggregates of numbers and their COUNTs, some of a variable another aggregate reads too
/// (SPARQL 1.1 §18.5.1.2: COUNT counts the bound values): per group, SUM, COUNT of the
/// same variable, COUNT of another and COUNT(*). g1's values are all bound (1 and 2, or
/// 1.25 and 2.5), g2 has one unbound (3 and none: SUM unbound), and only one row of each
/// binds `?w`. Integers and decimals: an integer column and one that isn't are summed by
/// different passes. Whole rows as written, planned, streamed and by the reference.
#[test]
fn counts_beside_a_sum_count_their_own_variable() {
    let xsd = |t: &str| format!("http://www.w3.org/2001/XMLSchema#{t}");
    let decimal = |v: &str| Literal::new_typed_literal(v, nrese_rdf::vocab::xsd::DECIMAL);
    let int = |n: i64| format!("\"{n}\"^^<{}>", xsd("integer"));
    let kinds: [([Term; 3], String); 2] = [
        ([1_i64, 2, 3].map(|v| Literal::from(v).into()), int(3)),
        (
            ["1.25", "2.5", "3"].map(|v| decimal(v).into()),
            format!("\"3.75\"^^<{}>", xsd("decimal")),
        ),
    ];
    for ([v1, v2, v3], sum) in kinds {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let mut add = |s: &str, p: &str, o: Term| {
            tx.insert(Quad::new(ex(s), ex(p), o, GraphName::DefaultGraph).as_ref());
        };
        for (s, g, v) in [
            ("a1", "g1", Some(v1)),
            ("a2", "g1", Some(v2)),
            ("b1", "g2", Some(v3)),
            ("b2", "g2", None),
        ] {
            add(s, "group", ex(g).into());
            if let Some(v) = v {
                add(s, "val", v);
            }
        }
        add("a1", "other", ex("x").into());
        add("b2", "other", ex("y").into());
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let query = SparqlParser::new()
            .parse_query(&format!(
                "SELECT ?g (SUM(?v) AS ?t) (COUNT(?v) AS ?n) (COUNT(?w) AS ?m) (COUNT(*) AS ?r) \
             WHERE {{ ?s <{EX}group> ?g OPTIONAL {{ ?s <{EX}val> ?v }} \
             OPTIONAL {{ ?s <{EX}other> ?w }} }} GROUP BY ?g"
            ))
            .unwrap();
        let expected = [
            format!("<{EX}g1>\t{sum}\t{}\t{}\t{}", int(2), int(1), int(2)),
            format!("<{EX}g2>\tUNDEF\t{}\t{}\t{}", int(1), int(1), int(2)),
        ];
        let reference = rows(
            reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        assert_eq!(reference, expected, "reference");
        for (route, options) in [
            (
                "as written",
                QueryOptions {
                    as_written: true,
                    ..QueryOptions::default()
                },
            ),
            ("planned", QueryOptions::default()),
            (
                "streamed",
                QueryOptions {
                    stream_rows: Some(1),
                    ..QueryOptions::default()
                },
            ),
        ] {
            let found = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
            assert_eq!(found, expected, "{route}: {sum}");
        }
    }
}

/// Grouped SUM(?v) and COUNT(STR(?v)), as written, under memory limits that the
/// per-column path fits and the one pass over all aggregates would not: the answer is
/// SPARQL's, as main gives it, never `MemoryLimit`. The pass doesn't take a COUNT of an
/// expression without a SUM or AVG of it beside. What it would hold: per group and aggregate a state of 344
/// bytes (twice, with the result) and per group a list of 24, and per distinct value and
/// expression a remembered number of 114 bytes; the per-column path holds the rows, one
/// group's values at a time, and a term per distinct value of `STR(?v)`.
/// - 4,096 groups of one value 1: the pass's states are 4,096 × (2 × 344 + 24) =
///   2,916,352 bytes, past a limit of 1 MiB.
/// - 64 groups of 128 distinct values (8,192 in all): the states are 45,568 bytes, the
///   numbers 2 × 8,192 × 114 = 1,867,776 bytes, past a limit of 1.25 MiB; the per-column
///   path holds about 0.65 MB.
#[test]
fn a_one_pass_that_does_not_fit_leaves_the_groups_to_the_per_column_path() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    let int = |n: usize| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    let mut failed = Vec::new();
    for (groups, per_group, limit) in [(4_096_usize, 1_usize, 1 << 20), (64, 128, 5 << 18)] {
        let values: String = (0..groups * per_group)
            .map(|i| match per_group {
                1 => format!("({i} 1) "),
                _ => format!("({} {i}) ", i % groups),
            })
            .collect();
        let text = format!(
            "SELECT ?g (SUM(?v) AS ?t) (COUNT(STR(?v)) AS ?n) \
             WHERE {{ VALUES (?g ?v) {{ {values}}} }} GROUP BY ?g"
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let mut expected: Vec<String> = (0..groups)
            .map(|g| {
                let sum = match per_group {
                    1 => 1,
                    _ => (0..per_group).map(|k| k * groups + g).sum(),
                };
                format!("{}\t{}\t{}", int(g), int(sum), int(per_group))
            })
            .collect();
        expected.sort();
        let options = QueryOptions {
            as_written: true,
            resources: nrese_sparql::Resources {
                memory: nrese_exec::Envelope::new(Some(limit), None),
                ..nrese_sparql::Resources::default()
            },
            ..QueryOptions::default()
        };
        let case = format!("{groups} groups of {per_group}, limit {limit}");
        match evaluate_query(&snapshot, &query, &options) {
            Ok(results) => {
                let mut found = rows(results, false);
                found.sort();
                if found != expected {
                    failed.push(format!("{case}: not SPARQL's answer"));
                }
            }
            Err(error) => failed.push(format!("{case}: {error:?}")),
        }
    }
    // Every case's outcome, not only the first one's.
    assert!(failed.is_empty(), "{failed:#?}");
}

/// A COUNT of an expression beside a SUM of another (SPARQL 1.1 §18.5.1.2: COUNT drops the
/// errors) is counted by the per-column path, as main counts it, not by the one pass over
/// all aggregates: 4,096 groups, group g with the one value g, so SUM is g and
/// COUNT(1 / ?v) is 1, but 0 in group 0 (a division by zero). EXPLAIN names no aggregation
/// route, so the route shows in memory: as written under 1.5 MiB, which the per-column path
/// (about 0.6 MB, a remembered quotient per value included)
/// fits and the pass's states (4,096 × (2 × 344 + 24) = 2,916,352 bytes) don't, the answer
/// is SPARQL's; a pass would end the query at that reservation. Unlimited and planned too,
/// and by the reference.
#[test]
fn an_independent_count_beside_a_sum_is_counted_as_main_counts_it() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    let int = |n: usize| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    let values: String = (0..4_096).map(|g| format!("({g} {g}) ")).collect();
    let text = format!(
        "SELECT ?g (SUM(?v) AS ?t) (COUNT(1 / ?v) AS ?n) \
         WHERE {{ VALUES (?g ?v) {{ {values}}} }} GROUP BY ?g"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let mut expected: Vec<String> = (0..4_096)
        .map(|g| format!("{}\t{}\t{}", int(g), int(g), int(usize::from(g > 0))))
        .collect();
    expected.sort();
    let sorted = |mut found: Vec<String>| {
        found.sort();
        found
    };
    let reference = rows(
        reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
        false,
    );
    assert_eq!(sorted(reference), expected, "reference");
    let limited = QueryOptions {
        as_written: true,
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(3 << 19), None),
            ..nrese_sparql::Resources::default()
        },
        ..QueryOptions::default()
    };
    for (route, options) in [
        ("as written, within 1.5 MiB", limited),
        ("planned", QueryOptions::default()),
    ] {
        match evaluate_query(&snapshot, &query, &options) {
            Ok(results) => assert_eq!(sorted(rows(results, false)), expected, "{route}"),
            Err(error) => panic!("{route}: {error:?}"),
        }
    }
}

/// A SUM and a COUNT of the same expression (SPARQL 1.1 §18.5.1: each over the group's
/// values of it), as written, under memory limits that the per-column path fits: SPARQL's
/// rows, never `MemoryLimit`, wherever the one pass over all aggregates doesn't fit.
/// 4,096 groups, group g with the one value g:
/// - `SUM(?v * 2)` and `COUNT(?v * 2)`: 2g and 1. Under 1.5 MiB the pass's states
///   (4,096 × (2 × 344 + 24) = 2,916,352 bytes) don't fit; under 3,400,000 bytes they do,
///   but not its remembered numbers (4,096 × 114 = 466,944 bytes) as well.
/// - `SUM(xsd:double(?v))` and `COUNT` of it, under 4,000,000 bytes: g as a double and 1.
///   The states and numbers fit, but not the 4,096 new double terms beside them.
#[test]
fn a_sum_and_a_count_of_one_expression_answer_where_the_one_pass_does_not_fit() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    let int = |n: usize| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    let values: String = (0..4_096).map(|g| format!("({g} {g}) ")).collect();
    let query = |argument: &str| {
        let text = format!(
            "SELECT ?g (SUM({argument}) AS ?t) (COUNT({argument}) AS ?n) \
             WHERE {{ VALUES (?g ?v) {{ {values}}} }} GROUP BY ?g"
        );
        SparqlParser::new().parse_query(&text).unwrap()
    };
    let capped = |limit: usize| QueryOptions {
        as_written: true,
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(limit), None),
            ..nrese_sparql::Resources::default()
        },
        ..QueryOptions::default()
    };
    let answer = |query: &nrese_sparql_syntax::Query, limit: usize| match evaluate_query(
        &snapshot,
        query,
        &capped(limit),
    ) {
        Ok(results) => {
            let mut found = rows(results, false);
            found.sort();
            Ok(found)
        }
        Err(error) => Err(format!("{error:?}")),
    };
    let mut failed = Vec::new();
    let doubled = query("?v * 2");
    let mut expected: Vec<String> = (0..4_096)
        .map(|g| format!("{}\t{}\t{}", int(g), int(2 * g), int(1)))
        .collect();
    expected.sort();
    for limit in [3 << 19, 3_400_000] {
        match answer(&doubled, limit) {
            Ok(found) if found == expected => {}
            Ok(_) => failed.push(format!("SUM(?v * 2), limit {limit}: not SPARQL's rows")),
            Err(error) => failed.push(format!("SUM(?v * 2), limit {limit}: {error}")),
        }
    }
    // The double's lexical form is the engine's to choose: each row's sum is read by value.
    let cast = query("<http://www.w3.org/2001/XMLSchema#double>(?v)");
    match answer(&cast, 4_000_000) {
        Ok(found) => {
            let mut groups = Vec::new();
            for row in &found {
                let cells: Vec<&str> = row.split('\t').collect();
                let sum = cells.get(1).and_then(|cell| {
                    let (lexical, datatype) = cell.strip_prefix('"')?.split_once("\"^^")?;
                    let double = datatype == "<http://www.w3.org/2001/XMLSchema#double>";
                    double.then(|| lexical.parse::<f64>().ok()).flatten()
                });
                match (cells.first(), sum, cells.get(2)) {
                    (Some(g), Some(sum), Some(&count)) if count == int(1) => {
                        groups.push(((*g).to_owned(), sum))
                    }
                    _ => failed.push(format!("SUM(xsd:double(?v)): row {row}")),
                }
            }
            groups.sort_by(|a, b| a.0.cmp(&b.0));
            let mut wanted: Vec<(String, f64)> = (0..4_096).map(|g| (int(g), g as f64)).collect();
            wanted.sort_by(|a, b| a.0.cmp(&b.0));
            if groups != wanted {
                failed.push("SUM(xsd:double(?v)), limit 4000000: not SPARQL's rows".to_owned());
            }
        }
        Err(error) => failed.push(format!("SUM(xsd:double(?v)), limit 4000000: {error}")),
    }
    // Every case's outcome, not only the first one's.
    assert!(failed.is_empty(), "{failed:#?}");
}

/// The rows of `results` with every typed literal read by value (`"2.0"^^xsd:decimal` and
/// `"2"^^xsd:integer` both `2`), sorted; an error as its text.
fn rows_by_value(
    results: Result<QueryResults<'_>, nrese_sparql::QueryEvaluationError>,
) -> Result<Vec<String>, String> {
    let value = |cell: &str| {
        let number = cell
            .strip_prefix('"')
            .and_then(|rest| rest.split_once("\"^^"));
        match number.and_then(|(lexical, _)| lexical.parse::<f64>().ok()) {
            Some(number) => number.to_string(),
            None => cell.to_owned(),
        }
    };
    let mut found: Vec<String> = rows(results.map_err(|error| format!("{error:?}"))?, false)
        .iter()
        .map(|row| row.split('\t').map(value).collect::<Vec<_>>().join("\t"))
        .collect();
    found.sort();
    Ok(found)
}

/// A query whose one pass over all aggregates takes a `COUNT` of an expression beside its
/// `SUM` or `AVG`, crossed with `?k` afterwards, answered under a limit just past the least
/// one where the per-column path answers it. That least limit B is measured on the tree, to
/// 4 KiB: the one at which `control` answers (the same query with `COUNT(e + 0)` for
/// `COUNT(e)`, whose values are the same and which the pass declines, as the per-column path
/// counts it). The query must give `expected` at B + `held` / 2, inside [B, B + `held`), where
/// `held` bytes kept past the pass would refuse the cross product.
fn answers_just_past_where_its_control_fits(
    snapshot: &nrese_engine::Snapshot,
    query: &str,
    control: &str,
    options: impl Fn(Option<usize>) -> QueryOptions,
    expected: &[String],
    held: usize,
) {
    let query = SparqlParser::new().parse_query(query).unwrap();
    let control = SparqlParser::new().parse_query(control).unwrap();
    let answer = |query: &nrese_sparql_syntax::Query, limit: Option<usize>| {
        rows_by_value(evaluate_query(snapshot, query, &options(limit)))
    };
    let expected = Ok(expected.to_vec());
    assert_eq!(answer(&query, None), expected, "unlimited");
    let (mut low, mut high) = (1_usize << 20, 64_usize << 20);
    assert_eq!(
        answer(&control, Some(high)),
        expected,
        "control, limit {high}"
    );
    while high - low > 4_096 {
        let middle = low + (high - low) / 2;
        match answer(&control, Some(middle)) == expected {
            true => high = middle,
            false => low = middle,
        }
    }
    let limit = high + held / 2;
    let window = format!("limit {limit}, window [{high}, {})", high + held);
    assert_eq!(answer(&control, Some(limit)), expected, "control, {window}");
    assert_eq!(answer(&query, Some(limit)), expected, "{window}");
}

/// The options `limit` under, as written or planned, streamed in morsels of `stream` rows.
fn capped_options(limit: Option<usize>, as_written: bool, stream: Option<usize>) -> QueryOptions {
    QueryOptions {
        as_written,
        stream_rows: stream,
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(limit, None),
            ..nrese_sparql::Resources::default()
        },
        ..QueryOptions::default()
    }
}

/// [`answers_just_past_where_its_control_fits`] for a user's `SUM(?v * 2)` and `COUNT(?v * 2)`
/// over 4,096 groups of one value g each (2g and 1), crossed with `?k` in 1 to 32, as
/// written: SPARQL 1.1 §18.5.1 and §18.4's join of compatible mappings, every pair once.
#[test]
fn a_sum_and_count_of_one_expression_crossed_with_values_answer_under_a_limit() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let values: String = (0..4_096).map(|g| format!("({g} {g}) ")).collect();
    let ks: String = (1..=32).map(|k| format!("{k} ")).collect();
    let text = |count: &str| {
        format!(
            "SELECT ?g ?s ?c ?k WHERE {{ {{ SELECT ?g (SUM(?v * 2) AS ?s) ({count} AS ?c) \
             WHERE {{ VALUES (?g ?v) {{ {values}}} }} GROUP BY ?g }} VALUES ?k {{ {ks}}} }}"
        )
    };
    let mut expected: Vec<String> = (0..4_096)
        .flat_map(|g| (1..=32).map(move |k| format!("{g}\t{}\t1\t{k}", 2 * g)))
        .collect();
    expected.sort();
    answers_just_past_where_its_control_fits(
        &engine.snapshot(),
        &text("COUNT(?v * 2)"),
        &text("COUNT(?v * 2 + 0)"),
        |limit| capped_options(limit, true, None),
        &expected,
        4_096 * 114,
    );
}

/// [`answers_just_past_where_its_control_fits`] for eager aggregation (planned) of
/// `AVG(?price * 2)` beside a user's `COUNT(?price * 2)`: 256 teams of two products of eight
/// offers each, the 4,096 prices 0 to 4,095 (team t's are 16t to 16t + 15: AVG 32t + 15,
/// COUNT 16), crossed with `?k` in 1 to 512.
#[test]
fn an_eager_average_beside_a_count_of_its_argument_crossed_with_values_answers_under_a_limit() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for offer in 0..4_096_i64 {
        let (product, team) = (offer / 8, offer / 16);
        let (offer_node, product_node) = (ex(&format!("o{offer}")), ex(&format!("p{product}")));
        let quads = [
            (
                product_node.clone(),
                "team",
                Term::from(ex(&format!("t{team}"))),
            ),
            (offer_node.clone(), "product", Term::from(product_node)),
            (offer_node, "price", Term::from(Literal::from(offer))),
        ];
        for (s, p, o) in quads {
            tx.insert(Quad::new(s, ex(p), o, GraphName::DefaultGraph).as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let ks: String = (1..=512).map(|k| format!("{k} ")).collect();
    let text = |count: &str| {
        format!(
            "PREFIX : <{EX}> SELECT ?team ?a ?n ?k WHERE {{ {{ SELECT ?team \
             (AVG(?price * 2) AS ?a) ({count} AS ?n) WHERE {{ ?product :team ?team . \
             ?offer :product ?product ; :price ?price }} GROUP BY ?team }} VALUES ?k {{ {ks}}} }}"
        )
    };
    let query = SparqlParser::new()
        .parse_query(&text("COUNT(?price * 2)"))
        .unwrap();
    let explained = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert!(
        explained.rewrites.contains(&"eager-aggregation"),
        "{:?}",
        explained.rewrites
    );
    let mut expected: Vec<String> = (0..256)
        .flat_map(|t| (1..=512).map(move |k| format!("<{EX}t{t}>\t{}\t16\t{k}", 32 * t + 15)))
        .collect();
    expected.sort();
    answers_just_past_where_its_control_fits(
        &snapshot,
        &text("COUNT(?price * 2)"),
        &text("COUNT(?price * 2 + 0)"),
        |limit| capped_options(limit, false, None),
        &expected,
        4_096 * 114,
    );
}

/// [`answers_just_past_where_its_control_fits`] for a streamed `AVG(?v * 2)` (morsels of 256
/// rows, each grouped to a `SUM` and a `COUNT` of `?v * 2`), with `COUNT(?s)` beside it:
/// 4,096 subjects, s_i in group i mod 256 with value i (group g's are g + 256j: AVG
/// 2g + 3,840, COUNT 16), crossed with `?k` in 1 to 512.
#[test]
fn a_streamed_average_crossed_with_values_answers_under_a_limit() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..4_096_i64 {
        let subject = ex(&format!("s{i}"));
        let group = Term::from(ex(&format!("g{}", i % 256)));
        tx.insert(Quad::new(subject.clone(), ex("g"), group, GraphName::DefaultGraph).as_ref());
        let value = Term::from(Literal::from(i));
        tx.insert(Quad::new(subject, ex("v"), value, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let ks: String = (1..=512).map(|k| format!("{k} ")).collect();
    let text = |count: &str| {
        format!(
            "PREFIX : <{EX}> SELECT ?g ?a ?n ?k WHERE {{ {{ SELECT ?g (AVG(?v * 2) AS ?a) \
             ({count} AS ?n) WHERE {{ ?s :g ?g . ?s :v ?v }} GROUP BY ?g }} VALUES ?k {{ {ks}}} }}"
        )
    };
    let query = SparqlParser::new().parse_query(&text("COUNT(?s)")).unwrap();
    let explained = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert!(
        !explained.rewrites.contains(&"eager-aggregation"),
        "{:?}",
        explained.rewrites
    );
    let mut expected: Vec<String> = (0..256)
        .flat_map(|g| (1..=512).map(move |k| format!("<{EX}g{g}>\t{}\t16\t{k}", 2 * g + 3_840)))
        .collect();
    expected.sort();
    answers_just_past_where_its_control_fits(
        &snapshot,
        &text("COUNT(?s)"),
        &text("COUNT(?v * 2 + 0)"),
        |limit| capped_options(limit, false, Some(256)),
        &expected,
        4_096 * 114,
    );
}

/// [`answers_just_past_where_its_control_fits`] for a user's `SUM(STRLEN(?v))` and
/// `COUNT(STRLEN(?v))` over 16 subjects each with the same 1,024 strings of 1,024
/// characters (16,384 rows: each group sums to 1,048,576 and counts 1,024), crossed with
/// `?k` in 1 to 16,384, as written: what the pass would keep past itself is the strings it
/// decodes, 1 MiB of text.
#[test]
fn a_sum_and_count_of_a_string_expression_keep_no_decoded_terms_past_their_pass() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for g in 0..16 {
        for j in 0..1_024 {
            let text = Term::from(Literal::from(format!("{j:04}{}", "x".repeat(1_020))));
            let quad = Quad::new(ex(&format!("g{g}")), ex("p"), text, GraphName::DefaultGraph);
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let ks: String = (1..=16_384).map(|k| format!("{k} ")).collect();
    let text = |count: &str| {
        format!(
            "PREFIX : <{EX}> SELECT ?g ?s ?n ?k WHERE {{ {{ SELECT ?g (SUM(STRLEN(?v)) AS ?s) \
             ({count} AS ?n) WHERE {{ ?g :p ?v }} GROUP BY ?g }} VALUES ?k {{ {ks}}} }}"
        )
    };
    let mut expected: Vec<String> = (0..16)
        .flat_map(|g| (1..=16_384).map(move |k| format!("<{EX}g{g}>\t1048576\t1024\t{k}")))
        .collect();
    expected.sort();
    answers_just_past_where_its_control_fits(
        &engine.snapshot(),
        &text("COUNT(STRLEN(?v))"),
        &text("COUNT(STRLEN(?v) + 0)"),
        |limit| capped_options(limit, true, None),
        &expected,
        1_024 * 1_024,
    );
}

/// Eager aggregation (the early group over B, the join's input without the group's keys)
/// where it pays, its aggregates reading B's values and the join variable B binds in every
/// solution. Per team two products with four offers each: t0's prices are all 0, so
/// `1 / ?price` errs on every offer (AVG 0, an integer); t1's are 1, 1, 2, 2 (0.75); t2's are
/// 0, 1, 2, 2 (an error beside values: unbound). The whole rows are the hand-counted ones,
/// planned, as written and by the reference, and EXPLAIN shows the rewrite.
#[test]
fn eager_aggregation_answers_each_group_as_sparql() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let add = |tx: &mut nrese_engine::Transaction, s: String, p: &str, o: Term| {
        tx.insert(Quad::new(ex(&s), ex(p), o, GraphName::DefaultGraph).as_ref());
    };
    for (team, prices) in [[0_i64, 0, 0, 0], [1, 1, 2, 2], [0, 1, 2, 2]]
        .iter()
        .enumerate()
    {
        for product in 0..2 {
            let id = format!("product{team}_{product}");
            add(&mut tx, id.clone(), "team", ex(&format!("t{team}")).into());
            for (offer, price) in prices.iter().enumerate() {
                let name = format!("offer{team}_{product}_{offer}");
                add(&mut tx, name.clone(), "product", ex(&id).into());
                add(&mut tx, name, "price", Literal::from(*price).into());
            }
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let text = format!(
        "PREFIX : <{EX}> SELECT ?team (COUNT(?product) AS ?offers) (AVG(1 / ?price) AS ?a) \
         WHERE {{ ?product :team ?team . ?offer :product ?product ; :price ?price }} GROUP BY ?team"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let typed = |n: &str, t: &str| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#{t}>");
    let eight = typed("8", "integer");
    let expected = [
        format!("<{EX}t0>\t{eight}\t{}", typed("0", "integer")),
        format!("<{EX}t1>\t{eight}\t{}", typed("0.75", "decimal")),
        format!("<{EX}t2>\t{eight}\tUNDEF"),
    ];
    let as_written = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    for (route, options) in [
        ("planned", QueryOptions::default()),
        ("as written", as_written),
    ] {
        let found = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
        assert_eq!(found, expected, "{route}");
    }
    let reference = rows(
        reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
        false,
    );
    assert_eq!(reference, expected, "reference");
    let explained = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert!(
        explained.rewrites.contains(&"eager-aggregation"),
        "{:?}",
        explained.rewrites
    );
}

/// Eager aggregation groups B, the join's input without the group's keys, before the join.
/// Where B may leave an aggregated variable unbound, A can bind it in the join after the
/// early group read it unbound, so the rewrite must not take B early; where B binds it in
/// every solution it may. With the early group forced (`plan::eager_aggregation`), each
/// answer is SPARQL's (§18.3, compatible mappings keep A's value), and the forced plan
/// differs from the one that never takes the early group exactly where B binds `?x`:
/// - B leaves `?x` unbound under OPTIONAL, A binds 5 and 7: SUM 12, MIN 5, MAX 7, AVG 6, COUNT 2;
/// - B's VALUES leave `?x` unbound, A binds 2 on one row and nothing on the other: SUM and
///   AVG unbound (an error beside a value), COUNT 1;
/// - B binds 5 and 7 (the rewrite applies): as in the first.
///
/// And where `?x` is B's alone (the rewrite applies), AVG's partial count must count what B
/// binds: B binds 5 and 7, as in the first; B leaves `?x` unbound under OPTIONAL in every
/// row: SUM unbound, AVG "0"^^xsd:integer (no value: Count 0, §18.5.1.4), COUNT 0.
#[test]
fn eager_aggregation_refuses_a_variable_its_side_may_leave_unbound() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    let as_written = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    let typed = |n: &str, t: &str| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#{t}>");
    let a = "VALUES (?g ?s ?x) { (1 10 5) (1 20 7) }";
    let bound = [
        ("SUM", typed("12", "integer")),
        ("MIN", typed("5", "integer")),
        ("MAX", typed("7", "integer")),
        ("AVG", typed("6", "decimal")),
        ("COUNT", typed("2", "integer")),
    ];
    let mixed = [
        ("SUM", "UNDEF".to_owned()),
        ("AVG", "UNDEF".to_owned()),
        ("COUNT", typed("1", "integer")),
    ];
    let none = [
        ("SUM", "UNDEF".to_owned()),
        ("AVG", typed("0", "integer")),
        ("COUNT", typed("0", "integer")),
    ];
    let own = "VALUES (?g ?s) { (1 10) (1 20) }";
    let variants = [
        (
            a,
            "{ VALUES ?s { 10 20 } OPTIONAL { VALUES (?s ?x) { (30 1) } } }",
            false,
            &bound[..],
        ),
        (
            "VALUES (?g ?s ?x) { (1 10 2) (1 20 UNDEF) }",
            "VALUES (?s ?x) { (10 UNDEF) (20 UNDEF) }",
            false,
            &mixed[..],
        ),
        (a, "{ VALUES (?s ?x) { (10 5) (20 7) } }", true, &bound[..]),
        (
            own,
            "{ VALUES (?s ?x) { (10 5) (20 7) } }",
            true,
            &bound[..],
        ),
        (
            own,
            "{ VALUES ?s { 10 20 } OPTIONAL { VALUES (?s ?x) { (30 1) } } }",
            true,
            &none[..],
        ),
    ];
    let never = |_: &nrese_sparql::plan::Plan, _: &[nrese_rdf::Variable]| false;
    for (a, b, rewritten, answers) in variants {
        for (aggregate, answer) in answers {
            let text = format!("SELECT ?g ({aggregate}(?x) AS ?a) WHERE {{ {a} {b} }} GROUP BY ?g");
            let query = SparqlParser::new().parse_query(&text).unwrap();
            let nrese_sparql_syntax::Query::Select { pattern, .. } = &query else {
                unreachable!("a select")
            };
            let early = nrese_sparql::plan::eager_aggregation(pattern);
            let forced = nrese_sparql_syntax::Query::Select {
                dataset: None,
                pattern: early.clone(),
                base_iri: None,
            };
            let expected = [format!("{}\t{answer}", typed("1", "integer"))];
            for (route, query) in [("as written", &query), ("early group forced", &forced)] {
                let found = rows(
                    evaluate_query(&snapshot, query, &as_written).unwrap(),
                    false,
                );
                assert_eq!(found, expected, "{route}: {text}");
            }
            let plain = nrese_sparql::plan::eager_aggregation_where(pattern, &never);
            assert_eq!(early != plain, rewritten, "the early group taken: {text}");
        }
    }
}

/// An `EXISTS` behind a cast in an aggregate argument is evaluated per solution (SPARQL 1.1
/// §17.4.1.4, §18.5.1): the executor answers as the reference does, or refuses the query as
/// unsupported, directly and streamed; it never takes the `EXISTS` for an error. One group
/// of two subjects, one of them marked: the SUM's arguments are an error (the cast of
/// "bad") and 1, so SUM is unbound; the first AVG's are 1 and an error, so it is unbound;
/// the second AVG's (`EXISTS {}` holds everywhere) are two errors, so it is integer 0.
#[test]
fn an_exists_behind_a_cast_in_an_aggregate_is_answered_as_sparql_or_refused() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let node = |iri: &str| NamedNode::new_unchecked(iri);
    let mut tx = engine.transaction();
    let mut add = |s: &str, p: &str, o: Term| {
        tx.insert(Quad::new(node(s), node(p), o, GraphName::DefaultGraph).as_ref());
    };
    for (s, v) in [("urn:s1", 1_i64), ("urn:s2", 2)] {
        add(s, "urn:group", node("urn:g1").into());
        add(s, "urn:value", Literal::from(v).into());
    }
    add("urn:s1", "urn:marked", node("urn:yes").into());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let int = "<http://www.w3.org/2001/XMLSchema#integer>";
    let body = "WHERE { ?s <urn:group> ?g . ?s <urn:value> ?v } GROUP BY ?g";
    let marked = "EXISTS { ?s <urn:marked> <urn:yes> }";
    let cases = [
        (
            format!("SELECT ?g (SUM({int}(COALESCE(IF({marked}, \"bad\", 1), 1))) AS ?a) {body}"),
            "UNDEF".to_owned(),
        ),
        (
            format!("SELECT ?g (AVG({int}(IF({marked}, 1, ?missing))) AS ?a) {body}"),
            "UNDEF".to_owned(),
        ),
        (
            format!(
                "SELECT ?g (AVG({int}(COALESCE(IF(EXISTS {{}}, \"bad\", 1), 1))) AS ?a) {body}"
            ),
            format!("\"0\"^^{int}"),
        ),
    ];
    let streamed = QueryOptions {
        stream_rows: Some(1),
        ..QueryOptions::default()
    };
    for (text, mean) in &cases {
        let query = SparqlParser::new().parse_query(text).unwrap();
        let expected = [format!("<urn:g1>\t{mean}")];
        let reference = rows(
            reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        assert_eq!(reference, expected, "reference: {text}");
        for (route, options) in [
            ("direct", QueryOptions::default()),
            ("streamed", streamed.clone()),
        ] {
            match evaluate_query(&snapshot, &query, &options) {
                Err(nrese_sparql::QueryEvaluationError::Unsupported(_)) => {}
                Ok(results) => assert_eq!(rows(results, false), expected, "{route}: {text}"),
                Err(error) => panic!("{route}: {error}: {text}"),
            }
        }
    }
}

/// `ORDER BY` a key that holds an `EXISTS`, behind a cast or not, sorts by its value for each
/// solution (SPARQL 1.1 §15.1, §17.4.1.4). Of three subjects the second alone is marked, so
/// neither the subjects' order nor its reverse is the answer, as it would be if the key were
/// an error in every row. An unbound variable takes part in the matching (§17.4.1.4): the
/// second subject has no tag, so any marked thing answers for it; the third's tag is the
/// mark, the first's is not. A pattern with a triple term that holds variables is answered
/// so too, or refused as unsupported.
#[test]
fn order_by_an_exists_sorts_by_its_value_for_each_solution() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let node = |iri: &str| NamedNode::new_unchecked(iri);
    let mut tx = engine.transaction();
    let mut add = |s: &str, p: &str, o: Term| {
        tx.insert(Quad::new(node(s), node(p), o, GraphName::DefaultGraph).as_ref());
    };
    for (s, v) in [("urn:s1", 1_i64), ("urn:s2", 2), ("urn:s3", 3)] {
        add(s, "urn:value", Literal::from(v).into());
    }
    add("urn:s2", "urn:marked", node("urn:yes").into());
    add("urn:s1", "urn:tag", node("urn:no").into());
    add("urn:s3", "urn:tag", node("urn:yes").into());
    let stated = nrese_rdf::Triple::new(node("urn:s2"), node("urn:value"), Literal::from(2_i64));
    add("urn:note", "urn:about", stated.into());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let int = "<http://www.w3.org/2001/XMLSchema#integer>";
    let marked = "EXISTS { ?s <urn:marked> ?m }";
    let noted = "EXISTS { ?note <urn:about> <<( ?s <urn:value> ?v )>> }";
    let tagged = "EXISTS { ?x <urn:marked> ?tag }";
    let all = "?s <urn:value> ?v";
    let tags = "?s <urn:value> ?v OPTIONAL { ?s <urn:tag> ?tag }";
    let cases: [(&str, String, &[&str]); 11] = [
        (all, format!("DESC({int}({marked})) ?s"), &["2", "1", "3"]),
        (all, format!("{int}({marked}) DESC(?s)"), &["3", "1", "2"]),
        (all, format!("DESC({int}({marked})) LIMIT 1"), &["2"]),
        (
            all,
            format!("DESC({int}({marked})) ?s LIMIT 2"),
            &["2", "1"],
        ),
        (all, format!("{int}(NOT {marked}) ?s"), &["2", "1", "3"]),
        (all, format!("DESC({marked}) ?s"), &["2", "1", "3"]),
        (all, format!("DESC({marked}) LIMIT 1"), &["2"]),
        // The second subject alone has no tag.
        (all, "EXISTS { ?s <urn:tag> ?t } LIMIT 1".to_owned(), &["2"]),
        (tags, format!("DESC({tagged}) ?s"), &["2", "3", "1"]),
        // Two keys, each its own: the second alone parts the first and the third subject.
        (tags, format!("{marked} DESC({tagged})"), &["3", "1", "2"]),
        (all, format!("DESC({int}({noted})) ?s"), &["2", "1", "3"]),
    ];
    let as_written = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    for (pattern, keys, subjects) in &cases {
        let text = format!("SELECT ?s WHERE {{ {pattern} }} ORDER BY {keys}");
        let open = keys.contains(noted);
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let expected: Vec<String> = subjects.iter().map(|n| format!("<urn:s{n}>")).collect();
        for (route, options) in [
            ("planned", &QueryOptions::default()),
            ("as written", &as_written),
        ] {
            let found = match evaluate_query(&snapshot, &query, options) {
                Err(nrese_sparql::QueryEvaluationError::Unsupported(_)) if open => continue,
                found => found.map(|results| rows(results, true)),
            };
            let found = found.map_err(|error| error.to_string());
            assert_eq!(found, Ok(expected.clone()), "{route}: {text}");
        }
    }
}

/// TIMEZONE and TZ of dates and times of every kind, the hashes, and IRI() resolved against
/// the query's BASE equal the reference evaluator; RAND, UUID, STRUUID, BNODE() and NOW() have the
/// properties SPARQL gives them (fresh per call, or one value per query).
#[test]
fn seeded_the_remaining_functions_run_natively() {
    let mut rng = Rng::seeded(20_260_939);
    let engine = Engine::new(EngineConfig::default()).unwrap();
    load_spread_over_graphs(&engine, &mut rng);
    let snapshot = engine.snapshot();
    let xsd = "http://www.w3.org/2001/XMLSchema#";
    let temporal = [
        format!("\"2001-01-01T10:00:00Z\"^^<{xsd}dateTime>"),
        format!("\"2001-01-01T10:00:00-05:30\"^^<{xsd}dateTime>"),
        format!("\"2001-01-01T10:00:00\"^^<{xsd}dateTime>"),
        format!("\"2001-01-01+14:00\"^^<{xsd}date>"),
        format!("\"10:00:00+01:00\"^^<{xsd}time>"),
        format!("\"2001-02Z\"^^<{xsd}gYearMonth>"),
        format!("\"2001\"^^<{xsd}gYear>"),
        format!("\"--02-03-01:00\"^^<{xsd}gMonthDay>"),
        format!("\"---03Z\"^^<{xsd}gDay>"),
        format!("\"--02\"^^<{xsd}gMonth>"),
        format!("\"not a date\"^^<{xsd}dateTime>"),
        "\"2001-01-01\"".to_owned(),
    ];
    let mut texts: Vec<String> = Vec::new();
    for value in &temporal {
        texts.push(format!(
            "SELECT (TIMEZONE({value}) AS ?d) (TZ({value}) AS ?t) WHERE {{}}"
        ));
    }
    // Over the stored dates (with and without timezones) and strings.
    texts.push("SELECT ?o (TIMEZONE(?o) AS ?d) (TZ(?o) AS ?t) WHERE { ?s ?p ?o }".to_owned());
    for hash in ["MD5", "SHA1", "SHA256", "SHA384", "SHA512"] {
        texts.push(format!("SELECT ?o ({hash}(?o) AS ?h) WHERE {{ ?s ?p ?o }}"));
        texts.push(format!(
            "SELECT ({hash}(\"abc\") AS ?h) ({hash}(\"é\"^^<{xsd}string>) AS ?k) WHERE {{}}"
        ));
    }
    for base in ["http://example.com/dir/", "http://example.com/dir/doc#frag"] {
        texts.push(format!(
            "BASE <{base}> SELECT ?o (IRI(?v) AS ?i) WHERE {{ ?s ?p ?o BIND(STR(?o) AS ?v) }}"
        ));
        texts.push(format!(
            "BASE <{base}> SELECT (IRI(\"../up\") AS ?a) (IRI(\"x?q\") AS ?b) (IRI(\"\") AS ?c) (IRI(<rel>) AS ?d) WHERE {{}}"
        ));
    }
    for text in &texts {
        let query = SparqlParser::new()
            .parse_query(text)
            .unwrap_or_else(|e| panic!("{e}: {text}"));
        assert!(runs_natively(&query), "{text}");
        let native = rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        let oracle = QueryOptions {
            ..QueryOptions::default()
        };
        let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
        assert_eq!(native, expected, "{text}");
    }
    let one = |text: &str| -> Vec<String> {
        let query = SparqlParser::new().parse_query(text).unwrap();
        assert!(runs_natively(&query), "{text}");
        rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        )
    };
    let count = one("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")[0].clone();
    // Fresh per call: as many distinct values as rows; RAND in [0, 1).
    for fresh in ["UUID()", "STRUUID()", "BNODE()", "RAND()"] {
        assert_eq!(
            one(&format!(
                "SELECT (COUNT(DISTINCT ?x) AS ?n) WHERE {{ ?s ?p ?o BIND({fresh} AS ?x) }}"
            ))[0],
            count,
            "{fresh}"
        );
    }
    assert_eq!(
        one(
            "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o FILTER(RAND() >= 0 && RAND() < 1 && isNumeric(RAND())) }"
        )[0],
        count
    );
    let uuids = one(
        "SELECT ?u ?s WHERE { BIND(UUID() AS ?u) BIND(STRUUID() AS ?s) FILTER(isIRI(?u) && STRSTARTS(STR(?u), \"urn:uuid:\") && STRLEN(?s) = 36 && REGEX(?s, \"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$\")) }",
    );
    assert_eq!(uuids.len(), 1, "{uuids:?}");
    assert_eq!(
        one("SELECT ?b WHERE { BIND(BNODE() AS ?b) FILTER(isBlank(?b)) }").len(),
        1
    );
    // NOW: one instant for the whole query, a dateTime with a timezone.
    assert_eq!(
        one(
            "SELECT (COUNT(DISTINCT ?t) AS ?n) WHERE { VALUES ?row { 1 2 3 } BIND(NOW() AS ?t) FILTER(DATATYPE(?t) = <http://www.w3.org/2001/XMLSchema#dateTime> && TZ(?t) != \"\") }"
        )[0],
        "\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>"
    );
}

/// Data where one predicate is rare and the others common, so that a join across group
/// parts pays to evaluate from the rare side (native/sideways.rs).
fn skewed_dataset(rng: &mut Rng) -> Vec<Quad> {
    let mut quads = Vec::new();
    for i in 0..600 {
        for p in 0..3 {
            if rng.below(3) > 0 {
                quads.push(Quad::new(
                    ex(&format!("e{i}")),
                    ex(&format!("p{p}")),
                    ex(&format!("e{}", rng.below(600))),
                    GraphName::DefaultGraph,
                ));
            }
        }
        quads.push(Quad::new(
            ex(&format!("e{i}")),
            ex("name"),
            Literal::new_simple_literal(format!("n{}", i % 97)),
            GraphName::DefaultGraph,
        ));
    }
    for _ in 0..6 {
        quads.push(Quad::new(
            ex(&format!("e{}", rng.below(600))),
            ex("rare"),
            ex(&format!("e{}", rng.below(600))),
            GraphName::DefaultGraph,
        ));
    }
    quads
}

/// Groups whose parts a join crosses (OPTIONAL, UNION, BIND, FILTER, paths, subqueries,
/// MINUS), with a rare pattern in one part and common ones in the others, in both orders:
/// evaluating one part from another's rows equals the reference evaluator, and the rare side does seed
/// index probes into the common patterns.
#[test]
fn seeded_sideways_joins_equal_the_reference() {
    let mut rng = Rng::seeded(20_260_940);
    let (mut checked, mut probed) = (0, 0);
    let covered = |checked: usize, probed: usize| probed * 3 > checked;
    for drawn in 0.. {
        if !draws_on(drawn, 4, covered(checked, probed)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in skewed_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for _ in 0..60 {
            let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(3));
            let rare = format!("?a <{EX}rare> ?b .");
            let common = |rng: &mut Rng| {
                let v = *rng.pick(&["?a", "?b"]);
                match rng.below(11) {
                    // ?b is out of this group's scope: the seed must not show it.
                    10 => format!(
                        "?a <{EX}name> ?n . BIND(COALESCE(?b, \"none\") AS ?m{})",
                        rng.below(1_000_000)
                    ),
                    0 => format!("{v} {} ?c . ?c {} ?d .", p(rng), p(rng)),
                    1 => format!("OPTIONAL {{ {v} {} ?c . ?c <{EX}name> ?n }}", p(rng)),
                    2 => format!("OPTIONAL {{ {v} {} ?c FILTER(?c != ?a) }}", p(rng)),
                    3 => format!("{{ {v} {} ?c }} UNION {{ ?c {} {v} }}", p(rng), p(rng)),
                    4 => format!(
                        "{v} <{EX}name> ?n . BIND(CONCAT(?n, \"!\") AS ?m{})",
                        rng.below(1_000_000)
                    ),
                    5 => format!("{v} {} ?c FILTER(?c != ?b)", p(rng)),
                    6 => format!("{v} {}+ ?c .", p(rng)),
                    7 => format!(
                        "{{ SELECT {v} (COUNT(?c) AS ?k) WHERE {{ {v} {} ?c }} GROUP BY {v} }}",
                        p(rng)
                    ),
                    8 => format!("{v} {} ?c MINUS {{ ?c {} ?a }}", p(rng), p(rng)),
                    _ => format!(
                        "OPTIONAL {{ {v} {} ?c }} OPTIONAL {{ ?c <{EX}name> ?n }}",
                        p(rng)
                    ),
                }
            };
            let (x, y) = (common(&mut rng), common(&mut rng));
            let body = match rng.below(4) {
                0 => format!("{rare} {x}"),
                1 => format!("{x} {rare}"),
                2 => format!("{{ {x} }} {{ {rare} }} {y}"),
                _ => format!("{x} {{ {rare} {y} }}"),
            };
            let text = format!("SELECT * WHERE {{ {body} }}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            let oracle = QueryOptions {
                ..QueryOptions::default()
            };
            let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
            assert_same_rows(&native, &expected, &text);
            let plan = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
            probed += usize::from(plan.steps.iter().any(|s| s.operator == "index join"));
            checked += 1;
        }
    }
    assert!(
        covered(checked, probed),
        "{probed} of {checked} probed the index"
    );
}

/// Requests of several operations, where later WHERE clauses read what earlier ones
/// inserted and deleted (on the pending state's snapshot): the store ends as with the reference evaluator.
#[test]
fn seeded_multi_operation_updates_equal_the_reference() {
    use nrese_sparql::UpdateOptions;
    let mut rng = Rng::seeded(20_260_941);
    let mut changed = 0;
    let covered = |changed: usize| changed > 150;
    for drawn in 0.. {
        if !draws_on(drawn, 40, covered(changed)) {
            break;
        }
        let data = random_dataset(&mut rng);
        let engines = [
            Engine::new(EngineConfig::default()).unwrap(),
            Engine::new(EngineConfig::default()).unwrap(),
        ];
        for engine in &engines {
            let mut tx = engine.transaction();
            for quad in &data {
                tx.insert(quad.as_ref());
            }
            tx.commit().unwrap();
        }
        for _ in 0..8 {
            let mut operations = Vec::new();
            for _ in 0..2 + rng.below(3) {
                let p = rng.below(4);
                let q = rng.below(4);
                operations.push(match rng.below(5) {
                    0 => format!(
                        "INSERT DATA {{ <{EX}e{}> <{EX}p{p}> <{EX}e{}> . <{EX}new{}> <{EX}p{q}> \"s1\" }}",
                        rng.below(6),
                        rng.below(6),
                        rng.below(3)
                    ),
                    1 => format!(
                        "DELETE {{ ?a <{EX}p{p}> ?b }} INSERT {{ ?b <{EX}p{q}> ?a }} WHERE {{ ?a <{EX}p{p}> ?b . {} }}",
                        group_pattern(&mut rng, 1)
                    ),
                    2 => format!("DELETE WHERE {{ ?a <{EX}p{p}> ?b . ?b <{EX}p{q}> ?c }}"),
                    3 => format!(
                        "INSERT {{ GRAPH <{EX}g> {{ ?a <{EX}copy> ?b }} }} WHERE {{ ?a <{EX}p{p}> ?b }}"
                    ),
                    _ => format!(
                        "INSERT {{ ?a <{EX}seen> ?c }} WHERE {{ GRAPH <{EX}g> {{ ?a <{EX}copy> ?b }} ?b <{EX}p{q}> ?c }}"
                    ),
                });
            }
            let text = operations.join(" ;\n");
            let update = SparqlParser::new()
                .parse_update(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let before = contents(&engines[0]);
            for (engine, reference) in engines.iter().zip([false, true]) {
                let options = UpdateOptions {
                    ..UpdateOptions::default()
                };
                update_engine(engine, &update, &options, reference);
            }
            let (native, oracle) = (contents(&engines[0]), contents(&engines[1]));
            assert_eq!(native, oracle, "{text}");
            changed += usize::from(native != before);
        }
    }
    assert!(covered(changed), "only {changed} requests changed anything");
}

/// Data closed under `owl:sameAs` (every fact replicated over identity classes, the
/// `sameAs` relation complete): with `equality_closed`, grouped queries whose OPTIONALs
/// feed `COUNT(DISTINCT …)`, MIN, MAX or SAMPLE join on one representative per class;
/// the answers equal the reference evaluator's, and the OPTIONAL's join is smaller.
#[test]
fn seeded_identity_classes_shrink_detached_optionals() {
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let mut rng = Rng::seeded(20_260_942);
    let (mut checked, mut shrunk) = (0, 0);
    let covered = |checked: usize, shrunk: usize| shrunk * 3 > checked;
    for drawn in 0.. {
        if !draws_on(drawn, 12, covered(checked, shrunk)) {
            break;
        }
        // Classes of 1 to 5 identities; facts between classes, replicated.
        let mut classes: Vec<Vec<NamedNode>> = Vec::new();
        for c in 0..12 {
            classes.push(
                (0..1 + rng.below(5))
                    .map(|m| ex(&format!("c{c}m{m}")))
                    .collect(),
            );
        }
        let mut quads = Vec::new();
        for class in &classes {
            for a in class {
                for b in class {
                    if class.len() > 1 {
                        quads.push(Quad::new(
                            a.clone(),
                            same_as.clone(),
                            b.clone(),
                            GraphName::DefaultGraph,
                        ));
                    }
                }
            }
        }
        for _ in 0..40 {
            let (s, o) = (rng.below(12) as usize, rng.below(12) as usize);
            let p = ex(&format!("p{}", rng.below(3)));
            let literal = rng.below(4) == 0;
            for a in &classes[s] {
                if literal {
                    quads.push(Quad::new(
                        a.clone(),
                        p.clone(),
                        Literal::new_simple_literal(format!("v{o}")),
                        GraphName::DefaultGraph,
                    ));
                } else {
                    for b in &classes[o] {
                        quads.push(Quad::new(
                            a.clone(),
                            p.clone(),
                            b.clone(),
                            GraphName::DefaultGraph,
                        ));
                    }
                }
            }
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in &quads {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for _ in 0..15 {
            let (p, q) = (rng.below(3), rng.below(3));
            let aggregate = *rng.pick(&[
                "COUNT(DISTINCT ?x)",
                "MIN(?x)",
                "MAX(?x)",
                "SAMPLE(?x)",
                "COUNT(DISTINCT ?x) AS ?m) (MIN(?x)",
            ]);
            let text = format!(
                "SELECT ?k ({aggregate} AS ?n) WHERE {{ ?k <{EX}p{p}> ?y . OPTIONAL {{ ?y <{EX}p{q}> ?x }} }} GROUP BY ?k"
            );
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let closed = QueryOptions {
                equality_closed: true,
                ..QueryOptions::default()
            };
            // SAMPLE may pick another value; compare it as "bound or not".
            let normalise = |rows: Vec<String>| -> Vec<String> {
                if aggregate.starts_with("SAMPLE") {
                    rows.into_iter()
                        .map(|r| {
                            // Columns are tab-separated: the key, then the sample.
                            let bound = !r.ends_with("UNDEF");
                            format!("{} {bound}", r.split('\t').next().unwrap())
                        })
                        .collect::<Vec<_>>()
                } else {
                    rows
                }
            };
            let native = normalise(rows(
                evaluate_query(&snapshot, &query, &closed).unwrap(),
                false,
            ));
            let oracle = QueryOptions {
                ..QueryOptions::default()
            };
            let mut expected =
                normalise(rows(reference(&snapshot, &query, &oracle).unwrap(), false));
            expected.sort();
            let mut native_sorted = native.clone();
            native_sorted.sort();
            assert_eq!(native_sorted, expected, "{text}");
            let rows_of = |options: &QueryOptions| -> u64 {
                explain_query(&snapshot, &query, options)
                    .unwrap()
                    .steps
                    .iter()
                    .filter(|s| s.operator == "optional")
                    .map(|s| s.rows)
                    .sum()
            };
            let open = QueryOptions::default();
            shrunk += usize::from(rows_of(&closed) < rows_of(&open));
            checked += 1;
        }
    }
    assert!(
        covered(checked, shrunk),
        "{shrunk} of {checked} joins shrank"
    );
}

/// A selective filter makes its pattern count as smaller when the join order is planned:
/// the equality-filtered larger pattern starts, and the answers don't change.
#[test]
fn selective_filters_move_their_pattern_first() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..3000 {
        tx.insert(
            Quad::new(
                ex(&format!("s{}", i % 1500)),
                ex("label"),
                Literal::new_simple_literal(format!("v{i}")),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    for i in 0..500 {
        tx.insert(
            Quad::new(
                ex(&format!("s{i}")),
                ex("kind"),
                ex(&format!("k{}", i % 7)),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let text =
        format!("SELECT * WHERE {{ ?s <{EX}label> ?l . ?s <{EX}kind> ?k FILTER(?l = \"v42\") }}");
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let plan = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    let first = plan
        .steps
        .iter()
        .find(|s| s.operator == "scan" || s.operator == "range scan")
        .unwrap();
    assert!(first.detail.contains("label"), "{:#?}", plan.steps);
    let optimised = rows(
        evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
        false,
    );
    let written = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    assert_eq!(
        optimised,
        rows(evaluate_query(&snapshot, &query, &written).unwrap(), false)
    );
    assert_eq!(optimised.len(), 1);
}

/// A random term of RDF 1.2 data: IRIs, numbers, plain, language-tagged and directional
/// strings, blank nodes, and triple terms of them (nested up to `depth`).
fn rdf12_object(rng: &mut Rng, depth: u32) -> Term {
    match rng.below(if depth > 0 { 9 } else { 7 }) {
        0 | 1 => ex(&format!("e{}", rng.below(4))).into(),
        2 => Literal::new_typed_literal(rng.below(4).to_string(), xsd::INTEGER).into(),
        3 => Literal::new_language_tagged_literal_unchecked(format!("s{}", rng.below(2)), "en")
            .into(),
        4 => Literal::new_directional_language_tagged_literal_unchecked(
            format!("s{}", rng.below(2)),
            "en",
            *rng.pick(&[nrese_rdf::BaseDirection::Ltr, nrese_rdf::BaseDirection::Rtl]),
        )
        .into(),
        5 => nrese_rdf::BlankNode::new_unchecked(format!("b{}", rng.below(3))).into(),
        6 => Literal::new_simple_literal(format!("s{}", rng.below(2))).into(),
        _ => rdf12_triple(rng, depth - 1).into(),
    }
}

fn rdf12_triple(rng: &mut Rng, depth: u32) -> nrese_rdf::Triple {
    let subject: nrese_rdf::NamedOrBlankNode = if rng.below(4) == 0 {
        nrese_rdf::BlankNode::new_unchecked(format!("b{}", rng.below(3))).into()
    } else {
        ex(&format!("e{}", rng.below(4))).into()
    };
    nrese_rdf::Triple::new(
        subject,
        ex(&format!("p{}", rng.below(3))),
        rdf12_object(rng, depth),
    )
}

/// A part of a triple term pattern: a variable, a constant or a nested pattern.
fn rdf12_part(rng: &mut Rng, depth: u32, object: bool) -> String {
    match rng.below(if object && depth > 0 { 6 } else { 5 }) {
        0..=2 => rng.pick(&["?s", "?o", "?x", "?y"]).to_string(),
        3 => format!("<{EX}e{}>", rng.below(4)),
        4 if object => rng
            .pick(&["1", "\"s0\"@en", "\"s1\"@en--rtl", "\"s0\""])
            .to_string(),
        4 => format!("<{EX}e{}>", rng.below(4)),
        _ => rdf12_pattern(rng, depth - 1),
    }
}

fn rdf12_pattern(rng: &mut Rng, depth: u32) -> String {
    let predicate = if rng.below(4) == 0 {
        "?p".to_owned()
    } else {
        format!("<{EX}p{}>", rng.below(3))
    };
    format!(
        "<<( {} {predicate} {} )>>",
        rdf12_part(rng, depth, false),
        rdf12_part(rng, depth, true)
    )
}

/// The SPARQL 1.2 executor against the reference: triple-term patterns (variables at any
/// depth, repeated, shared with plain positions, blank nodes), reified-triple syntax,
/// triple terms in `VALUES`, and the functions on triple terms and base directions in
/// `FILTER`, `BIND` and `ORDER BY`.
#[test]
fn seeded_triple_terms_and_base_directions_equal_the_reference() {
    let mut rng = Rng::seeded(20_261_001);
    let reifies = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>";
    let mut checked = 0;
    let mut with_solutions = 0;
    let covered = |checked: usize, with_solutions: usize| with_solutions > checked / 4;
    for dataset_case in 0.. {
        if !draws_on(dataset_case, 60, covered(checked, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for _ in 0..10 + rng.below(30) {
            let quad = match rng.below(3) {
                // A reification: a reifier, its triple term, a statement about it.
                0 => {
                    let reifier = ex(&format!("r{}", rng.below(5)));
                    let triple = rdf12_triple(&mut rng, 2);
                    tx.insert(
                        Quad::new(
                            reifier.clone(),
                            ex("q"),
                            rdf12_object(&mut rng, 0),
                            GraphName::DefaultGraph,
                        )
                        .as_ref(),
                    );
                    Quad::new(
                        reifier,
                        NamedNode::new_unchecked(&reifies[1..reifies.len() - 1]),
                        triple,
                        GraphName::DefaultGraph,
                    )
                }
                _ => {
                    let t = rdf12_triple(&mut rng, 2);
                    Quad::new(t.subject, t.predicate, t.object, GraphName::DefaultGraph)
                }
            };
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..40 {
            let pattern = match rng.below(4) {
                0 => format!(
                    "?r {reifies} {} . ?r <{EX}q> ?z .",
                    rdf12_pattern(&mut rng, 2)
                ),
                1 => format!("?x ?p {} .", rdf12_pattern(&mut rng, 2)),
                2 => format!(
                    "?r {reifies} ?t . ?r <{EX}q> ?z . FILTER(isTRIPLE(?t) && {})",
                    rng.pick(&[
                        "SUBJECT(?t) = ?r || isIRI(SUBJECT(?t))",
                        "hasLANG(OBJECT(?t))",
                        "LANGDIR(OBJECT(?t)) = \"rtl\"",
                        "OBJECT(?t) = 1",
                        "isTRIPLE(OBJECT(?t))",
                    ])
                ),
                _ => format!(
                    "?x ?p ?t . BIND(TRIPLE(?x, ?p, ?t) AS ?u) FILTER(?t != ?u) {}",
                    rng.pick(&[
                        "",
                        "FILTER(hasLANGDIR(?t))",
                        "FILTER(sameTerm(PREDICATE(?u), ?p))",
                    ])
                ),
            };
            // Ordered by every variable a pattern may bind, so ties are identical rows and
            // the sequences must match.
            let modifier = rng
                .pick(&[
                    "",
                    " ORDER BY ?t ?u ?x ?z ?o ?s ?y ?r ?p",
                    " ORDER BY DESC(?t) ?u ?x ?z ?o ?s ?y ?r ?p",
                ])
                .to_string();
            let text = format!("SELECT * WHERE {{ {pattern} }}{modifier}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "runs natively: {text}");
            let options = QueryOptions::default();
            let ordered = !modifier.is_empty();
            let native = rows(
                evaluate_query(&snapshot, &query, &options).unwrap(),
                ordered,
            );
            let expected = rows(reference(&snapshot, &query, &options).unwrap(), ordered);
            if native != expected {
                let at = native.iter().zip(&expected).position(|(a, b)| a != b);
                panic!(
                    "dataset {dataset_case}, query {query_case}: {text}\n{} rows against {}; \
                     first difference at {at:?}:\n  native:    {:?}\n  reference: {:?}",
                    native.len(),
                    expected.len(),
                    at.map(|i| &native[i]),
                    at.map(|i| &expected[i]),
                );
            }
            checked += 1;
            with_solutions += usize::from(!expected.is_empty());
        }
    }
    assert_eq!(checked, 60 * 40);
    assert!(
        covered(checked, with_solutions),
        "{with_solutions} of {checked} with solutions"
    );
}

/// Edges with properties as RDF 1.2 reifiers (the property-graph mapping) against the
/// reference: hops whose triple terms the joins compose from the edge or take apart into
/// it (`triple_joins`), edges without their base triple, several reifiers of one edge,
/// literal objects, nested triple terms, parts bound by `VALUES` (a node the store lacks
/// included), `OPTIONAL` and `EXISTS`, and `SUBJECT`/`OBJECT`/`TRIPLE` on ids in `BIND`
/// and `FILTER`. Enough queries must join through a triple term to say so.
#[test]
fn seeded_reified_edges_hop_through_triple_terms_as_the_reference() {
    let mut rng = Rng::seeded(20_261_013);
    let reifies = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>";
    let reifies_node = NamedNode::new_unchecked(&reifies[1..reifies.len() - 1]);
    let mut checked = 0;
    let mut with_solutions = 0;
    let mut linked = 0;
    let covered = |checked: usize, with_solutions: usize| with_solutions > checked / 3;
    for dataset_case in 0.. {
        if !draws_on(dataset_case, 40, covered(checked, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let mut insert = |s: NamedNode, p: NamedNode, o: Term| {
            tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
        };
        for i in 0..8 {
            if rng.below(3) != 0 {
                let name = Literal::new_simple_literal(format!("n{i}"));
                insert(ex(&format!("n{i}")), ex("name"), name.into());
            }
        }
        for edge in 0..10 + rng.below(30) {
            let a = ex(&format!("n{}", rng.below(8)));
            let p = ex(rng.pick(&["knows", "likes"]));
            let b: Term = match rng.below(6) {
                0 => Literal::new_simple_literal(format!("v{}", rng.below(3))).into(),
                _ => ex(&format!("n{}", rng.below(8))).into(),
            };
            if rng.below(5) != 0 {
                insert(a.clone(), p.clone(), b.clone());
            }
            let triple = nrese_rdf::Triple::new(a, p, b);
            for k in 0..rng.below(3) {
                let r = ex(&format!("r{edge}_{k}"));
                insert(r.clone(), reifies_node.clone(), triple.clone().into());
                let since = Literal::new_typed_literal(rng.below(5).to_string(), xsd::INTEGER);
                insert(r.clone(), ex("since"), since.into());
                if rng.below(3) == 0 {
                    let source = ex(&format!("src{}", rng.below(2)));
                    insert(r, ex("source"), source.into());
                }
            }
            // A statement about the edge, itself reified.
            if rng.below(5) == 0 {
                let witness = ex(&format!("n{}", rng.below(8)));
                let says = nrese_rdf::Triple::new(witness, ex("says"), triple);
                insert(ex(&format!("w{edge}")), reifies_node.clone(), says.into());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..30 {
            let pattern = match rng.below(12) {
                0 => format!("?a ?p ?b . ?r {reifies} <<( ?a ?p ?b )>> . ?r <{EX}since> ?s ."),
                1 => format!(
                    "<{EX}n1> <{EX}knows> ?b . ?r {reifies} <<( <{EX}n1> <{EX}knows> ?b )>> . \
                     ?r <{EX}since> ?s ."
                ),
                2 => format!(
                    "?r <{EX}since> {} . ?r {reifies} <<( ?a <{EX}knows> ?b )>> . \
                     ?a <{EX}knows> ?b .",
                    rng.below(5)
                ),
                3 => format!(
                    "?a <{EX}knows> ?b . ?r1 {reifies} <<( ?a <{EX}knows> ?b )>> . \
                     ?b <{EX}knows> ?c . ?r2 {reifies} <<( ?b <{EX}knows> ?c )>> . \
                     ?r2 <{EX}since> ?s ."
                ),
                4 => format!("?r {reifies} <<( <{EX}n2> ?p ?b )>> . ?r <{EX}since> ?s ."),
                5 => format!("?r {reifies} <<( ?a <{EX}knows> ?b )>> . ?a <{EX}name> ?n ."),
                6 => format!(
                    "?w {reifies} <<( ?x <{EX}says> <<( ?a ?p ?b )>> )>> . ?a ?p ?b . \
                     ?x <{EX}name> ?n ."
                ),
                7 => format!(
                    "VALUES ?b {{ <{EX}n1> <{EX}n3> <{EX}nowhere> }} ?a <{EX}knows> ?b . \
                     ?r {reifies} <<( ?a <{EX}knows> ?b )>> ."
                ),
                8 => format!(
                    "?a <{EX}likes> ?b . OPTIONAL {{ ?r {reifies} <<( ?a <{EX}likes> ?b )>> . \
                     ?r <{EX}source> ?src }}"
                ),
                9 => format!(
                    "?a <{EX}knows> ?b . FILTER({} EXISTS {{ ?r {reifies} <<( ?a <{EX}knows> ?b )>> }})",
                    rng.pick(&["", "NOT"])
                ),
                10 => format!(
                    "?r {reifies} ?t . BIND(SUBJECT(?t) AS ?a) BIND(OBJECT(?t) AS ?b) \
                     ?a <{EX}knows> ?b . FILTER(sameTerm(?t, TRIPLE(?a, <{EX}knows>, ?b)))"
                ),
                _ => format!(
                    "?r {reifies} ?t . ?a ?p ?b . FILTER(sameTerm(?t, TRIPLE(?a, ?p, ?b)) {})",
                    rng.pick(&["", "&& isIRI(?b)", "|| sameTerm(SUBJECT(?t), ?b)"])
                ),
            };
            let (projection, modifier) = match rng.below(3) {
                0 => ("(COUNT(*) AS ?count)", ""),
                1 => ("*", " ORDER BY ?a ?b ?c ?p ?r ?r1 ?r2 ?s ?n ?w ?x ?t ?src"),
                _ => ("*", ""),
            };
            let text = format!("SELECT {projection} WHERE {{ {pattern} }}{modifier}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "runs natively: {text}");
            let options = QueryOptions::default();
            let ordered = !modifier.is_empty();
            let native = rows(
                evaluate_query(&snapshot, &query, &options).unwrap(),
                ordered,
            );
            let expected = rows(reference(&snapshot, &query, &options).unwrap(), ordered);
            assert_eq!(
                native, expected,
                "dataset {dataset_case}, query {query_case}: {text}"
            );
            let explained = explain_query(&snapshot, &query, &options).unwrap();
            linked += usize::from(
                explained
                    .steps
                    .iter()
                    .any(|step| step.operator == "triple term join"),
            );
            checked += 1;
            // A count of none is no solution.
            with_solutions += usize::from(expected.iter().any(|row| !row.starts_with("\"0\"^^")));
        }
    }
    assert!(
        covered(checked, with_solutions),
        "{with_solutions} of {checked} with solutions"
    );
    assert!(linked > checked / 5, "{linked} of {checked} through a link");
}

/// GROUP BY over a cross product (`Context::group_crossed`), grouped in chunks of one row
/// of the keyed side: keys from a subquery or a pattern (repeated keys stay in one chunk),
/// NOT EXISTS and comparisons across the sides, an OPTIONAL on the other side, and the
/// aggregates of the one-pass totals (`numeric_pass`) and of the general path. Equal to the
/// reference evaluator.
#[test]
fn seeded_grouped_cross_products_equal_the_reference() {
    let mut rng = Rng::seeded(20_261_002);
    let (mut checked, mut with_solutions) = (0, 0);
    let covered = |checked: usize, with_solutions: usize| with_solutions * 2 > checked;
    for dataset_case in 0.. {
        if !draws_on(dataset_case, 40, covered(checked, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..40 {
            let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
            let keyed = match rng.below(3) {
                0 => format!("{{ SELECT DISTINCT ?k {{ ?k {} ?x }} }}", p(&mut rng)),
                1 => format!("?k {} ?x .", p(&mut rng)),
                _ => format!("{{ SELECT ?k ?x {{ ?k {} ?x }} }}", p(&mut rng)),
            };
            let keys = if keyed.contains("DISTINCT") || rng.below(2) == 0 {
                "?k"
            } else {
                "?k ?x"
            };
            // In a group of its own: a join of the two sides.
            let optional = match rng.below(2) {
                0 => format!(" OPTIONAL {{ ?y {} ?w }}", p(&mut rng)),
                _ => String::new(),
            };
            let other = format!("{{ ?y {} ?v .{optional} }}", p(&mut rng));
            let mut filters = String::new();
            if rng.below(2) == 0 {
                filters.push_str(&format!(" FILTER NOT EXISTS {{ ?y {} ?k }}", p(&mut rng)));
            }
            if rng.below(3) == 0 {
                filters.push_str(" FILTER(?v != ?k)");
            }
            let mut aggregates = Vec::new();
            for (i, aggregate) in [
                "COUNT(*)",
                "COUNT(?w)",
                "SUM(?v)",
                "AVG(?v)",
                "AVG(<http://www.w3.org/2001/XMLSchema#double>(?v))",
                "SUM(STRLEN(STR(?v)))",
                "MIN(?v)",
                "COUNT(DISTINCT ?v)",
            ]
            .iter()
            .enumerate()
            {
                if rng.below(3) == 0 || (i == 3 && aggregates.is_empty()) {
                    aggregates.push(format!("({aggregate} AS ?a{i})"));
                }
            }
            let text = format!(
                "SELECT {keys} {} WHERE {{ {keyed} {other}{filters} }} GROUP BY {keys}",
                aggregates.join(" ")
            );
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let context = format!("dataset {dataset_case}, query {query_case}: {text}");
            let open = has_extremes(&text);
            let chunked = QueryOptions {
                cross_chunk_rows: Some(1 + rng.below(3) as usize),
                ..QueryOptions::default()
            };
            let native = rows_up_to_equal_values(
                evaluate_query(&snapshot, &query, &chunked).unwrap(),
                false,
                open,
            );
            let expected = rows_up_to_equal_values(
                reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
                open,
            );
            assert_same_rows(&native, &expected, &context);
            checked += 1;
            with_solutions += usize::from(!native.is_empty());
        }
    }
    assert!(
        covered(checked, with_solutions),
        "only {with_solutions} of {checked} queries have solutions"
    );
}

/// `FILTER(?x = ?y)` and `sameTerm` between two patterns that share no variable
/// (`native/equijoin.rs`): joined on the two variables, IRIs and blank nodes by id, other
/// terms by value against the other side's (equal numbers with different ids: `1`,
/// `"01"^^xsd:integer`, `"1"^^xsd:int`). Equal to the reference evaluator.
#[test]
fn seeded_equalities_across_patterns_equal_the_reference() {
    let mut rng = Rng::seeded(20_261_005);
    let (mut checked, mut with_solutions) = (0, 0);
    let covered = |checked: usize, with_solutions: usize| with_solutions * 2 > checked;
    for dataset_case in 0.. {
        if !draws_on(dataset_case, 40, covered(checked, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..40 {
            let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
            let (left, right) = (p(&mut rng), p(&mut rng));
            // The compared variables in object or subject positions.
            let (x, y) = match rng.below(3) {
                0 => ("?x", "?y"),
                1 => ("?a", "?y"),
                _ => ("?x", "?b"),
            };
            let test = match rng.below(3) {
                0 => format!("sameTerm({x}, {y})"),
                1 => format!("{y} = {x}"),
                _ => format!("{x} = {y}"),
            };
            let extra = match rng.below(3) {
                0 => format!(" ?b {} ?z .", p(&mut rng)),
                1 => " FILTER(?a != ?b)".to_owned(),
                _ => String::new(),
            };
            let text = format!(
                "SELECT * WHERE {{ ?a {left} ?x . ?b {right} ?y .{extra} FILTER({test}) }}"
            );
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let context = format!("dataset {dataset_case}, query {query_case}: {text}");
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            let expected = rows(
                reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            assert_same_rows(&native, &expected, &context);
            checked += 1;
            with_solutions += usize::from(!native.is_empty());
        }
    }
    assert!(
        covered(checked, with_solutions),
        "only {with_solutions} of {checked} queries have solutions"
    );
}

/// GROUP BY over a basic graph pattern in morsels (`native/stream.rs`), forced with morsels
/// of one to three rows of the first pattern: partial counts, sums, extremes, samples and
/// averages merged across morsels, with filters (EXISTS too) and without keys. Equal to the
/// reference evaluator.
#[test]
fn seeded_streamed_groups_equal_the_reference() {
    let mut rng = Rng::seeded(20_261_006);
    let (mut checked, mut with_solutions) = (0, 0);
    let covered = |checked: usize, with_solutions: usize| with_solutions * 2 > checked;
    for dataset_case in 0.. {
        if !draws_on(dataset_case, 40, covered(checked, with_solutions)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for query_case in 0..40 {
            let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
            let mut pattern = format!("?a {} ?b . ?a {} ?c .", p(&mut rng), p(&mut rng));
            if rng.below(2) == 0 {
                pattern.push_str(&format!(" ?c {} ?d .", p(&mut rng)));
            }
            match rng.below(4) {
                0 => pattern.push_str(" FILTER(?b != ?c)"),
                1 => pattern.push_str(&format!(" FILTER NOT EXISTS {{ ?b {} ?a }}", p(&mut rng))),
                2 => pattern.push_str(" FILTER(isLiteral(?c))"),
                _ => {}
            }
            let keys = *rng.pick(&["", "?a", "?b", "?a ?b"]);
            let mut aggregates = Vec::new();
            for (i, aggregate) in [
                "COUNT(*)",
                "COUNT(?c)",
                "SUM(?c)",
                "AVG(?c)",
                "MIN(?c)",
                "MAX(?b)",
                "SAMPLE(?a)",
                "AVG(<http://www.w3.org/2001/XMLSchema#double>(?c))",
            ]
            .iter()
            .enumerate()
            {
                if rng.below(3) == 0 || (i == 0 && aggregates.is_empty()) {
                    aggregates.push(format!("({aggregate} AS ?x{i})"));
                }
            }
            let group_by = match keys {
                "" => String::new(),
                keys => format!(" GROUP BY {keys}"),
            };
            let text = format!(
                "SELECT {keys} {} WHERE {{ {pattern} }}{group_by}",
                aggregates.join(" ")
            );
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(runs_natively(&query), "{text}");
            let context = format!("dataset {dataset_case}, query {query_case}: {text}");
            let streamed = QueryOptions {
                stream_rows: Some(1 + rng.below(3) as usize),
                ..QueryOptions::default()
            };
            // SAMPLE may pick any value of its group: compare the rest.
            let sampled = text.contains("SAMPLE");
            let open = has_extremes(&text) || sampled;
            let native = rows_up_to_equal_values(
                evaluate_query(&snapshot, &query, &streamed).unwrap(),
                false,
                open,
            );
            let expected = rows_up_to_equal_values(
                reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
                open,
            );
            if sampled {
                assert_eq!(native.len(), expected.len(), "{context}");
            } else {
                assert_same_rows(&native, &expected, &context);
            }
            checked += 1;
            with_solutions += usize::from(!native.is_empty());
        }
    }
    assert!(
        covered(checked, with_solutions),
        "only {with_solutions} of {checked} queries have solutions"
    );
}

/// A GROUP BY whose join outgrows the query's memory limit answers in morsels instead of
/// failing (W6): 400 × 400 rows crossed and counted within 4 MiB.
#[test]
fn groups_over_joins_larger_than_memory_answer() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..400 {
        for (p, o) in [("p0", i), ("p1", i % 7)] {
            tx.insert(
                Quad::new(
                    ex(&format!("s{i}")),
                    ex(p),
                    Literal::new_typed_literal(o.to_string(), xsd::INTEGER),
                    GraphName::DefaultGraph,
                )
                .as_ref(),
            );
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let text = format!(
        "SELECT ?y (COUNT(*) AS ?n) (SUM(?x) AS ?s) WHERE {{ ?a <{EX}p0> ?x . ?b <{EX}p1> ?y }} GROUP BY ?y"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let limited = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(4 << 20), None),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    let native = rows(evaluate_query(&snapshot, &query, &limited).unwrap(), false);
    let expected = rows(
        reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
        false,
    );
    assert_eq!(native.len(), 7);
    assert_same_rows(&native, &expected, &text);
}

/// `ORDER BY ?a ?b LIMIT k` where the k-th and the next value of `?a` are different terms
/// of one value (`"0"` and `"00"`): the cut keeps what the full sort puts first (found by
/// the fuzz campaign, seed 19). The order is total over terms (seed 2329), so `"0"` comes
/// before `"00"` whatever `?b` says.
#[test]
fn a_limit_cutting_through_equal_values_keeps_the_next_key() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let integer = |lexical: &str| Literal::new_typed_literal(lexical, xsd::INTEGER);
    for (s, a, b) in [
        ("x1", "7", "p0"),
        ("x2", "5", "p0"),
        ("x3", "0", "p3"),
        ("x4", "00", "p2"),
        ("x5", "-1", "p0"),
    ] {
        tx.insert(Quad::new(ex(s), ex("a"), integer(a), GraphName::DefaultGraph).as_ref());
        tx.insert(Quad::new(ex(s), ex("b"), ex(b), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for (direction, limit) in [("DESC", 3), ("ASC", 2)] {
        let text = format!(
            "SELECT ?a ?b WHERE {{ ?s <{EX}a> ?a ; <{EX}b> ?b }} ORDER BY {direction}(?a) ?b LIMIT {limit}"
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        assert!(runs_natively(&query));
        let native = rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            true,
        );
        let expected = rows(
            reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
            true,
        );
        assert_eq!(native, expected, "{text}");
        let full = text.replace(&format!(" LIMIT {limit}"), "");
        let full = SparqlParser::new().parse_query(&full).unwrap();
        let sorted = rows(
            evaluate_query(&snapshot, &full, &QueryOptions::default()).unwrap(),
            true,
        );
        assert_eq!(
            native,
            sorted[..limit],
            "{text}: the full sort's first rows"
        );
    }
}

/// A path with both ends bound has as many solutions as its bag holds the pair: an
/// alternative both sides of which hold counts twice, a sequence once per middle node
/// (SPARQL 1.1 §18.4; found by the fuzz campaign, seed 1036).
#[test]
fn a_path_between_two_constants_keeps_its_multiplicity() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (s, p, o) in [
        ("a", "p", "b"),
        ("a", "q", "b"),
        ("a", "p", "m1"),
        ("a", "p", "m2"),
        ("m1", "q", "b"),
        ("m2", "q", "b"),
    ] {
        tx.insert(Quad::new(ex(s), ex(p), ex(o), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for (path, count) in [
        (format!("<{EX}p>|<{EX}q>"), 2),
        (format!("<{EX}p>/<{EX}q>"), 2),
        (format!("(<{EX}p>|<{EX}q>)+"), 1),
        (format!("!(<{EX}r>)"), 2),
        (format!("^(<{EX}p>|<{EX}q>)"), 0),
    ] {
        let text = format!("SELECT * WHERE {{ <{EX}a> {path} <{EX}b> }}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        assert!(runs_natively(&query));
        let native = rows(
            evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        let expected = rows(
            reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
            false,
        );
        assert_eq!(native.len(), count, "{text}");
        assert_same_rows(&native, &expected, &text);
    }
}

/// `ORDER BY ?d LIMIT k` cutting between two literals of one value and one canonical
/// form ("1" and "01"): every evaluation takes the same one first, with and without
/// `DISTINCT`, so what joins on the kept term downstream agrees (found by the fuzz
/// campaign, seed 2329).
#[test]
fn a_limit_between_terms_of_one_canonical_form_keeps_the_same_one() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let integer = |lexical: &str| Literal::new_typed_literal(lexical, xsd::INTEGER);
    for (s, d) in [("e4", "1"), ("e4", "01"), ("e3", "5"), ("e2", "7")] {
        tx.insert(Quad::new(ex(s), ex("p2"), integer(d), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for form in ["DISTINCT", ""] {
        for limit in [1, 2, 3] {
            let text = format!(
                "SELECT {form} ?a ?d WHERE {{ ?a <{EX}p2> ?d }} ORDER BY DESC(?a) ?d LIMIT {limit}"
            );
            let query = SparqlParser::new().parse_query(&text).unwrap();
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                true,
            );
            let expected = rows(
                reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
                true,
            );
            assert_eq!(native, expected, "{text}");
            assert!(native[0].contains("\"01\""), "{text}: {native:?}");
        }
    }
}

/// Integers of one value and different datatypes (`"6"^^xsd:nonNegativeInteger`,
/// `"6"^^xsd:integer`) are ordered by datatype in the total order: the fast path for inline
/// integers, which ranks by value, must not decide between them (found by the fuzz
/// campaign, seed 2458).
#[test]
fn integers_of_one_value_and_two_datatypes_sort_as_the_full_order() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let typed = |lexical: &str, datatype| Literal::new_typed_literal(lexical, datatype);
    for (s, o) in [
        ("e1", typed("6", xsd::INTEGER)),
        ("e3", typed("6", xsd::NON_NEGATIVE_INTEGER)),
        ("e0", typed("7", xsd::INTEGER)),
        ("e2", typed("3", xsd::INTEGER)),
    ] {
        tx.insert(Quad::new(ex(s), ex("p"), o, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for direction in ["ASC", "DESC"] {
        let full = format!("SELECT ?a ?b WHERE {{ ?a <{EX}p> ?b }} ORDER BY {direction}(?b) ?a");
        let all = rows(
            evaluate_query(
                &snapshot,
                &SparqlParser::new().parse_query(&full).unwrap(),
                &QueryOptions::default(),
            )
            .unwrap(),
            true,
        );
        for limit in 1..=4 {
            let text = format!("{full} LIMIT {limit}");
            let query = SparqlParser::new().parse_query(&text).unwrap();
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                true,
            );
            let expected = rows(
                reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
                true,
            );
            assert_eq!(native, expected, "{text}");
            assert_eq!(native, all[..limit], "{text}");
        }
    }
}

/// A path whose ends are both bound by the patterns before it is followed from the end
/// with fewer distinct values: here backwards from ten ends instead of forwards from
/// 2,000 starts, with the same answer.
#[test]
fn a_path_bound_at_both_ends_is_followed_from_the_smaller_end() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..2_000u32 {
        let node = ex(&format!("n{i}"));
        let quads = [
            Some(Quad::new(
                node.clone(),
                ex("in"),
                ex("set"),
                GraphName::DefaultGraph,
            )),
            (i % 4 != 3).then(|| {
                Quad::new(
                    node.clone(),
                    ex("next"),
                    ex(&format!("n{}", i + 1)),
                    GraphName::DefaultGraph,
                )
            }),
            (i % 4 == 3 && i < 40)
                .then(|| Quad::new(node.clone(), ex("end"), ex("yes"), GraphName::DefaultGraph)),
        ];
        for quad in quads.iter().flatten() {
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let text = format!(
        "SELECT ?a ?b WHERE {{ {{ ?a <{EX}in> ?s . ?b <{EX}end> ?e }} ?a <{EX}next>+ ?b }}"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let native = rows(
        evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
        false,
    );
    let expected = rows(
        reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
        false,
    );
    assert_eq!(
        native.len(),
        30,
        "three predecessors for each of the ten ends"
    );
    assert_same_rows(&native, &expected, &text);
    let explanation = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    let path = explanation
        .steps
        .iter()
        .find(|step| step.operator == "path")
        .expect("a path step");
    assert!(
        path.detail.contains("from 10 bound values"),
        "{}",
        path.detail
    );
}

/// Long operator chains (found by fuzzing, `nrese-fuzz`): a chain is a tree as deep as it
/// is long, and evaluating, printing and dropping it recurse on its depth, so 1,500 `1 +`
/// overflowed a 2 MiB thread and took the process down. `||` and `&&` chains are balanced
/// (log n deep) and any length works; arithmetic chains count against the nesting limit.
/// Each chain prints as text that reads back the same. Printed for SPARQL 1.1, each `!` before
/// another takes brackets, a second level, so a chain of `!` reads back up to half the limit.
#[test]
fn long_operator_chains_neither_overflow_nor_print_unreadably() {
    let stack = if cfg!(debug_assertions) {
        16 << 20
    } else {
        2 << 20
    };
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(|| {
            let engine = Engine::new(EngineConfig::default()).unwrap();
            let snapshot = engine.snapshot();
            let parser = SparqlParser::new();
            let alternatives = (0..10_000)
                .map(|i| format!("?x = {i}"))
                .collect::<Vec<_>>()
                .join(" || ");
            let text = format!("SELECT * {{ VALUES ?x {{ 9999 10000 }} FILTER({alternatives}) }}");
            let query = parser.parse_query(&text).unwrap();
            let answers = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            assert_eq!(answers.len(), 1);
            let printed = query.to_string();
            assert_eq!(parser.parse_query(&printed).unwrap().to_string(), printed);
            let arithmetic = format!("SELECT ({} AS ?y) {{}}", vec!["1"; 200].join(" + "));
            let error = parser.parse_query(&arithmetic).unwrap_err();
            assert!(error.message().contains("nested deeper"), "{error}");
            let negations = format!("SELECT ({}true AS ?y) {{}}", "!".repeat(60));
            let printed = parser.parse_query(&negations).unwrap().to_string();
            assert!(printed.contains(&"!(".repeat(59)), "{printed}");
            assert_eq!(parser.parse_query(&printed).unwrap().to_string(), printed);
        })
        .unwrap()
        .join()
        .unwrap();
}

/// The early group of eager aggregation must pay for itself: with one offer per product (the shape of DBpedia's
/// career stations, one goal count each), aggregating the offers by product first reduces
/// nothing, and the plan stays as written (dbpedia-core q12 got 3× slower without the
/// statistics' say, 3 October 2026). The answers are the same either way.
#[test]
fn groups_over_joins_stay_where_the_early_group_reduces_nothing() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let add = |tx: &mut nrese_engine::Transaction, s: String, p: &str, o: Term| {
        tx.insert(Quad::new(ex(&s), ex(p), o, GraphName::DefaultGraph).as_ref());
    };
    for product in 0..60 {
        add(
            &mut tx,
            format!("product{product}"),
            "team",
            ex(&format!("t{}", product % 9)).into(),
        );
        add(
            &mut tx,
            format!("offer{product}"),
            "product",
            ex(&format!("product{product}")).into(),
        );
        add(
            &mut tx,
            format!("offer{product}"),
            "price",
            Literal::new_typed_literal(format!("{product}"), xsd::INTEGER).into(),
        );
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let oracle = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    let text = format!(
        "PREFIX : <{EX}> SELECT ?team (SUM(?price) AS ?total) WHERE {{ ?product :team ?team . ?offer :product ?product ; :price ?price }} GROUP BY ?team"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let explained = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert!(
        !explained.rewrites.contains(&"eager-aggregation"),
        "{:?}",
        explained.rewrites
    );
    let native = rows(
        evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
        false,
    );
    let expected = rows(reference(&snapshot, &query, &oracle).unwrap(), false);
    assert_eq!(native, expected);
    assert_eq!(native.len(), 9);
}

/// A value of an offer for [`seeded_eager_aggregation_equals_the_reference_on_random_groups`]:
/// numbers of each type (exact in binary, so sums don't depend on their order), a
/// non-canonical integer and a derived one, durations of both summable types, and terms
/// that are no numbers. `kinds` narrows the draw, so that many groups are all numbers or
/// all durations and their sums and averages are bound.
fn eager_value(rng: &mut Rng, kinds: u64) -> Term {
    let n = rng.below(9);
    let typed = |lexical: String, datatype| Literal::new_typed_literal(lexical, datatype).into();
    match (kinds, rng.below(12)) {
        (0, _) => typed(n.to_string(), xsd::INTEGER),
        (1, k) => match k % 6 {
            0 | 1 => typed(n.to_string(), xsd::INTEGER),
            2 => typed(format!("{n}.5"), xsd::DECIMAL),
            3 => typed(format!("{n}.25"), xsd::FLOAT),
            4 => typed(format!("{n}.75E0"), xsd::DOUBLE),
            _ => typed(format!("0{n}"), xsd::INT),
        },
        (2, k) => match k % 2 {
            0 => typed(format!("PT{n}H"), xsd::DAY_TIME_DURATION),
            _ => typed(format!("P{n}DT30M"), xsd::DAY_TIME_DURATION),
        },
        (_, 0) => typed(format!("P{n}M"), xsd::YEAR_MONTH_DURATION),
        (_, 1) => typed(format!("PT{n}M"), xsd::DAY_TIME_DURATION),
        (_, 2) => Literal::new_simple_literal(format!("s{n}")).into(),
        (_, 3) => Literal::new_language_tagged_literal_unchecked(format!("t{n}"), "en").into(),
        (_, 4) => ex(&format!("e{n}")).into(),
        (_, 5) => typed(format!("200{}-01-01", n % 3), xsd::DATE),
        (_, 6) => typed(format!("0{n}"), xsd::INTEGER),
        (_, 7) => typed(format!("{n}.5"), xsd::DECIMAL),
        (_, 8) => typed(format!("{n}.75E0"), xsd::DOUBLE),
        _ => typed(n.to_string(), xsd::INTEGER),
    }
}

/// Eager aggregation, differentially: random groups over the join of products (with one
/// or two key properties) and their offers (none to four, one or two values each, some
/// without a second value: unbound under OPTIONAL), with every aggregate the rewrite takes
/// (COUNT, SUM, AVG, MIN, MAX, DISTINCT extremes) over values, expressions that fail on
/// some (`?v * 2` on strings and dates, a cast) and unbound values, mixed with one it
/// doesn't take (COUNT DISTINCT). Each query is answered three ways, which must agree: the
/// reference evaluator on the query as written, the executor with its own rewrites (the
/// early group where the statistics say it pays), and the executor on the plan with the
/// early group forced. The values' sums are exact in every numeric type, so the answers
/// are compared term for term; extremes by value (`MIN` of `"07"` and `"7"` may give
/// either).
#[test]
fn seeded_eager_aggregation_equals_the_reference_on_random_groups() {
    let mut rng = Rng::seeded(20_261_005);
    let (mut checked, mut rewritten, mut bound) = (0, 0, 0);
    let covered = |checked: usize, rewritten: usize, bound: usize| {
        rewritten * 2 > checked && bound * 2 > checked
    };
    for drawn in 0.. {
        if !draws_on(drawn, 40, covered(checked, rewritten, bound)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let kinds = rng.below(4);
        let add = |tx: &mut nrese_engine::Transaction, s: String, p: &str, o: Term| {
            tx.insert(Quad::new(ex(&s), ex(p), o, GraphName::DefaultGraph).as_ref());
        };
        for product in 0..2 + rng.below(12) {
            for _ in 0..1 + rng.below(2) {
                let key = ex(&format!("k{}", rng.below(4)));
                add(&mut tx, format!("product{product}"), "key", key.into());
            }
            if rng.below(3) > 0 {
                let other = Literal::new_typed_literal(rng.below(2).to_string(), xsd::INTEGER);
                add(&mut tx, format!("product{product}"), "other", other.into());
            }
            for offer in 0..rng.below(5) {
                let offer = format!("offer{product}_{offer}");
                let product = ex(&format!("product{product}"));
                add(&mut tx, offer.clone(), "product", product.into());
                for _ in 0..1 + rng.below(2) {
                    let value = eager_value(&mut rng, kinds);
                    add(&mut tx, offer.clone(), "v", value);
                }
                if rng.below(2) == 0 {
                    let value = eager_value(&mut rng, kinds);
                    add(&mut tx, offer.clone(), "w", value);
                }
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for _ in 0..30 {
            let argument = *rng.pick(&[
                "?v",
                "?v",
                "?w",
                "(?v * 2)",
                "COALESCE(?w, ?v)",
                "<http://www.w3.org/2001/XMLSchema#double>(?v)",
                "STRLEN(STR(?v))",
            ]);
            let aggregates: Vec<String> = (0..1 + rng.below(3))
                .map(|i| {
                    let function = *rng.pick(&[
                        "COUNT(*)",
                        "COUNT(ARG)",
                        "SUM(ARG)",
                        "AVG(ARG)",
                        "AVG(ARG)",
                        "MIN(ARG)",
                        "MAX(ARG)",
                        "MIN(DISTINCT ARG)",
                        "MAX(DISTINCT ARG)",
                        "COUNT(DISTINCT ARG)",
                    ]);
                    format!("({} AS ?x{i})", function.replace("ARG", argument))
                })
                .collect();
            let keys = *rng.pick(&["?k", "?k", "?k ?o2"]);
            let products = match keys {
                "?k ?o2" => "?p <EXkey> ?k ; <EXother> ?o2 .",
                _ => "?p <EXkey> ?k .",
            };
            let side = match rng.below(3) {
                0 => "?o <EXproduct> ?p ; <EXv> ?v . ?o <EXw> ?w",
                _ => "?o <EXproduct> ?p ; <EXv> ?v OPTIONAL { ?o <EXw> ?w }",
            };
            let modifier = *rng.pick(&["", "", " HAVING (COUNT(*) > 1)", " ORDER BY ?k"]);
            let text = format!(
                "SELECT {keys} {} WHERE {{ {products} {{ {side} }} }} GROUP BY {keys}{modifier}",
                aggregates.join(" ")
            )
            .replace("<EX", &format!("<{EX}"));
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let nrese_sparql_syntax::Query::Select { pattern, .. } = &query else {
                unreachable!("a select")
            };
            let joined = nrese_sparql::plan::rewrite(pattern);
            let forced = nrese_sparql::plan::eager_aggregation(&joined);
            let decomposable = !text.contains("COUNT(DISTINCT");
            assert_eq!(forced != joined, decomposable, "{text}");
            rewritten += usize::from(decomposable);
            let forced = nrese_sparql_syntax::Query::Select {
                dataset: None,
                pattern: forced,
                base_iri: None,
            };
            let as_written = QueryOptions {
                as_written: true,
                ..QueryOptions::default()
            };
            let expected = rows_up_to_equal_values(
                reference(&snapshot, &query, &as_written).unwrap(),
                false,
                true,
            );
            let native = rows_up_to_equal_values(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
                true,
            );
            assert_eq!(native, expected, "{text}");
            let early = rows_up_to_equal_values(
                evaluate_query(&snapshot, &forced, &as_written).unwrap(),
                false,
                true,
            );
            assert_eq!(early, expected, "the early group forced: {text}\n{forced}");
            checked += 1;
            bound += usize::from(expected.iter().any(|row| {
                row.split('\t')
                    .skip(keys.split(' ').count())
                    .any(|cell| cell != "UNDEF")
            }));
        }
    }
    // The comparison must cover the rewrite, and answers that aren't all unbound.
    assert!(
        covered(checked, rewritten, bound),
        "{rewritten} of {checked} rewritten, {bound} with bound aggregates"
    );
}

/// Paths ordered with the triple patterns they are joined to (`path_joins`), on random
/// graphs: one to three patterns and one or two paths (closures, sequences, inverses,
/// alternatives, `?`), with constant or shared ends and filters, against the reference
/// evaluator. Most queries must take the planned route (EXPLAIN's "paths ordered with
/// patterns"), with the path first in some and later in others.
#[test]
fn seeded_paths_ordered_with_patterns_equal_the_reference() {
    let mut rng = Rng::seeded(20_261_006);
    let (mut checked, mut planned, mut path_first) = (0, 0, 0);
    let covered = |checked: usize, planned: usize, path_first: usize| {
        planned * 2 > checked && path_first * 10 > planned
    };
    for drawn in 0.. {
        if !draws_on(drawn, 40, covered(checked, planned, path_first)) {
            break;
        }
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let nodes = 4 + rng.below(30);
        for _ in 0..10 + rng.below(120) {
            let object: Term = match rng.below(8) {
                0 => Literal::new_typed_literal(rng.below(5).to_string(), xsd::INTEGER).into(),
                _ => ex(&format!("e{}", rng.below(nodes))).into(),
            };
            let quad = Quad::new(
                ex(&format!("e{}", rng.below(nodes))),
                ex(&format!("p{}", rng.below(4))),
                object,
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        for _ in 0..25 {
            let p = |rng: &mut Rng| format!("<{EX}p{}>", rng.below(4));
            let node = |rng: &mut Rng| format!("<{EX}e{}>", rng.below(6));
            let end = |rng: &mut Rng| match rng.below(3) {
                0 => node(rng),
                _ => rng.pick(&["?a", "?b", "?c"]).to_string(),
            };
            let mut parts: Vec<String> = Vec::new();
            for _ in 0..1 + rng.below(3) {
                let (s, o) = (rng.pick(&["?a", "?b"]).to_string(), end(&mut rng));
                parts.push(format!("{s} {} {o} .", p(&mut rng)));
            }
            for _ in 0..1 + rng.below(2) {
                let path = match rng.below(7) {
                    0 => format!("{}+", p(&mut rng)),
                    1 => format!("{}*", p(&mut rng)),
                    2 => format!("{}/{}", p(&mut rng), p(&mut rng)),
                    3 => format!("^{}", p(&mut rng)),
                    4 => format!("({}|{})+", p(&mut rng), p(&mut rng)),
                    5 => format!("{}?", p(&mut rng)),
                    _ => format!("(^{})*", p(&mut rng)),
                };
                parts.push(format!("{} {path} {} .", end(&mut rng), end(&mut rng)));
            }
            if rng.below(3) == 0 {
                parts.push(format!("FILTER(?a != {})", node(&mut rng)));
            }
            for i in (1..parts.len()).rev() {
                let j = rng.below(i as u64 + 1) as usize;
                parts.swap(i, j);
            }
            let text = format!("SELECT * WHERE {{ {} }}", parts.join(" "));
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let native = rows(
                evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            let expected = rows(
                reference(&snapshot, &query, &QueryOptions::default()).unwrap(),
                false,
            );
            assert_eq!(native, expected, "{text}");
            let explained = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
            if let Some(step) = explained
                .steps
                .iter()
                .find(|s| s.operator == "paths ordered with patterns")
            {
                planned += 1;
                let first = step.detail.split(", then ").next().unwrap_or("");
                path_first += usize::from(
                    first.contains(&format!("<{EX}p"))
                        && !first.ends_with('.')
                        && first
                            .split(' ')
                            .nth(1)
                            .is_some_and(|p| p.contains(['+', '*', '/', '^', '?', '|'])),
                );
            }
            plan_query(&snapshot, &query, &QueryOptions::default()).unwrap();
            checked += 1;
        }
    }
    assert!(
        covered(checked, planned, path_first),
        "{planned} of {checked} planned with their paths, a path first in {path_first}"
    );
}

/// Row counts, alone or per key, of one pattern under a FILTER on its key are counted per
/// key from the index (`key count`): the same answers as the reference, on dates with
/// timezones at the range's edges, non-canonical and invalid forms, numbers of every kind,
/// strings, IRIs and blank nodes, keys held in several graphs and by several subjects, a
/// FILTER that errors on some keys, ranges with no key, and several counts at once.
#[test]
fn counts_under_a_key_filter_equal_the_reference() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let typed = |lexical: &str, datatype| Term::from(Literal::new_typed_literal(lexical, datatype));
    let values: Vec<Term> = vec![
        typed("1450-01-01", xsd::DATE),
        typed("1450-01-01+14:00", xsd::DATE),
        typed("1449-12-31-14:00", xsd::DATE),
        typed("1455-06-01", xsd::DATE),
        typed("01455-06-01", xsd::DATE),
        typed("1459-12-31Z", xsd::DATE),
        typed("1460-01-01", xsd::DATE),
        typed("1460-01-01-14:00", xsd::DATE),
        typed("1455-06-01T12:00:00", xsd::DATE_TIME),
        typed("not a date", xsd::DATE),
        typed("5", xsd::INTEGER),
        typed("05", xsd::INTEGER),
        typed("7.5", xsd::DECIMAL),
        typed("9.0E0", xsd::DOUBLE),
        typed("12", xsd::INT),
        Term::from(Literal::new_simple_literal("1455-06-01")),
        Term::from(Literal::new_language_tagged_literal_unchecked("x", "en")),
        Term::from(ex("thing")),
        Term::from(nrese_rdf::BlankNode::new("b1").unwrap()),
    ];
    for (i, value) in values.iter().enumerate() {
        for copy in 0..=i % 3 {
            let graph = match copy {
                1 => GraphName::NamedNode(ex("g")),
                _ => GraphName::DefaultGraph,
            };
            let subject = ex(&format!("p{i}-{copy}"));
            tx.insert(Quad::new(subject, ex("born"), value.clone(), graph).as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let date = |d: &str| format!("\"{d}\"^^<http://www.w3.org/2001/XMLSchema#date>");
    let filters = [
        format!(
            "?d >= {} && ?d < {}",
            date("1450-01-01"),
            date("1460-01-01")
        ),
        format!(
            "?d > {} && ?d <= {}",
            date("1449-12-31"),
            date("1460-01-01")
        ),
        format!("?d = {}", date("1455-06-01")),
        format!("?d > {}", date("3000-01-01")),
        "?d >= 5 && ?d < 10".to_string(),
        "?d = 5".to_string(),
        "STRSTARTS(STR(?d), \"14\")".to_string(),
        "isIRI(?d) || isBlank(?d)".to_string(),
        "BOUND(?d) && LANG(?d) = \"\"".to_string(),
        "?d > \"1455\"".to_string(),
    ];
    let options = QueryOptions::default();
    for filter in &filters {
        for select in [
            "SELECT (COUNT(*) AS ?n)",
            "SELECT (COUNT(*) AS ?n) (COUNT(?p) AS ?m)",
            "SELECT ?d (COUNT(*) AS ?n)",
            "SELECT ?d (COUNT(?p) AS ?n) (COUNT(*) AS ?m)",
        ] {
            let group = if select.starts_with("SELECT ?d") {
                " GROUP BY ?d"
            } else {
                ""
            };
            let text = format!("{select} WHERE {{ ?p <{EX}born> ?d FILTER({filter}) }}{group}");
            let query = SparqlParser::new()
                .parse_query(&text)
                .unwrap_or_else(|e| panic!("{e}: {text}"));
            let operators: Vec<String> = explain_query(&snapshot, &query, &options)
                .unwrap()
                .steps
                .into_iter()
                .map(|step| step.operator)
                .collect();
            let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
            let expected = rows(reference(&snapshot, &query, &options).unwrap(), false);
            assert_same_rows(&native, &expected, &text);
            // A text test takes the dictionary's route instead (the test after this one).
            let text_test = filter.starts_with("STRSTARTS");
            assert_eq!(
                operators.iter().any(|o| o == "key count"),
                !text_test,
                "{text}: key count among {operators:?}"
            );
        }
    }
    // Not the key's alone: the general path, with the same answers.
    for text in [
        format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ ?p <{EX}born> ?d FILTER(?d = 5 || ?p = <{EX}p10-0>) }}"
        ),
        format!(
            "SELECT ?p (COUNT(*) AS ?n) WHERE {{ ?p <{EX}born> ?d FILTER(?d = 5) }} GROUP BY ?p"
        ),
        format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ ?p <{EX}born> ?d FILTER(?d = 5 && RAND() < 2) }}"
        ),
    ] {
        let query = SparqlParser::new()
            .parse_query(&text)
            .unwrap_or_else(|e| panic!("{e}: {text}"));
        let operators: Vec<String> = explain_query(&snapshot, &query, &options)
            .unwrap()
            .steps
            .into_iter()
            .map(|step| step.operator)
            .collect();
        let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
        let expected = rows(reference(&snapshot, &query, &options).unwrap(), false);
        assert_same_rows(&native, &expected, &text);
        assert!(
            !operators.iter().any(|o| o == "key count"),
            "{text}: a key count among {operators:?}"
        );
    }
}

/// Spec: a count under a text test on its key (`CONTAINS`, `STRSTARTS`) takes the
/// dictionary's route, as on any pattern large enough for the dictionary pass: the pass
/// finds the few terms with the text, the scan reads their rows ("dictionary string
/// test"), and no key's text is tested apart ("key count"). A language test alone, which
/// most terms pass, keeps the key count, as does a text test the dictionary route can't
/// take (on the subject). The answers are the reference's.
#[test]
fn text_tests_on_a_counted_key_go_to_the_dictionary() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let mut names: Vec<Literal> = (0..200)
        .map(|i| {
            Literal::new_language_tagged_literal_unchecked(format!("user {i} w{}", i % 50), "en")
        })
        .collect();
    names.push(Literal::new_simple_literal("w42 untagged"));
    names.push(Literal::new_simple_literal("user 7 untagged"));
    for (i, name) in names.into_iter().enumerate() {
        let quad = Quad::new(
            ex(&format!("u{i}")),
            ex("name"),
            name,
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    for (filter, route, count) in [
        ("CONTAINS(?name, \"w42\")", "dictionary string test", 5),
        ("STRSTARTS(?name, \"user 7\")", "dictionary string test", 12),
        ("LANG(?name) = \"en\"", "key count", 200),
        // The subject: no dictionary route for it (`bgp` hints objects only).
        (
            "STRSTARTS(STR(?u), \"http://example.com/u1\")",
            "key count",
            111,
        ),
    ] {
        let text =
            format!("SELECT (COUNT(*) AS ?n) WHERE {{ ?u <{EX}name> ?name FILTER({filter}) }}");
        let query = SparqlParser::new()
            .parse_query(&text)
            .unwrap_or_else(|e| panic!("{e}: {text}"));
        let operators: Vec<String> = explain_query(&snapshot, &query, &options)
            .unwrap()
            .steps
            .into_iter()
            .map(|step| step.operator)
            .collect();
        let native = rows(evaluate_query(&snapshot, &query, &options).unwrap(), false);
        let expected = rows(reference(&snapshot, &query, &options).unwrap(), false);
        assert_same_rows(&native, &expected, &text);
        let n = Term::from(Literal::new_typed_literal(count.to_string(), xsd::INTEGER));
        assert_eq!(native, [n.to_string()], "{text}");
        let other = ["dictionary string test", "key count"]
            .into_iter()
            .find(|o| *o != route);
        assert!(
            operators.iter().any(|o| o == route)
                && !operators.iter().any(|o| Some(o.as_str()) == other),
            "{text}: {route} expected among {operators:?}"
        );
    }
}
