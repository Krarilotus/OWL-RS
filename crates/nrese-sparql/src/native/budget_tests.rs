//! What reads of a merged default graph hold against what they charge, under this test
//! binary's counting allocator ([`nrese_exec::measure`]).

use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_exec::measure::{alone, measure, measure_within};
use nrese_exec::{Envelope, SharedBudget};
use nrese_rdf::{GraphName, NamedNode, Quad};
use nrese_sparql_syntax::SparqlParser;
use nrese_sparql_syntax::algebra::PropertyPathExpression;

/// Spec: retaining an alias reserves at least its copied literal payload, once (F1).
#[test]
fn e1_followup_alias_retention_is_charged_once() {
    let engine = store([]);
    let payload = "x".repeat(65_536);
    let term: Term = nrese_rdf::Triple::new(
        node("s"),
        node("p"),
        nrese_rdf::Literal::from(payload.as_str()),
    )
    .into();
    let mut tx = engine.transaction();
    tx.insert(Quad::new(node("r"), node("p"), term.clone(), GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let ctx = Context::new(&snapshot, &options, None, None);
    let id = ctx.id(&term).ok().unwrap();
    let alias = internal::class_constant(id);
    let before = ctx.budget.used();
    ctx.register_alias(alias.as_str(), id);
    let after = ctx.budget.used();
    assert!(
        after - before >= payload.len(),
        "retained triple copy must draw from the budget"
    );
    ctx.register_alias(alias.as_str(), id);
    assert_eq!(ctx.budget.used(), after, "same alias retains no new value");
    let options = QueryOptions {
        resources: crate::Resources {
            memory: Envelope::new(Some(payload.len() - 1), None),
            ..crate::Resources::default()
        },
        ..QueryOptions::default()
    };
    let limited = Context::new(&snapshot, &options, None, None);
    assert!(
        limited.check().is_ok(),
        "reader state fits before the alias"
    );
    limited.register_alias(alias.as_str(), id);
    assert!(limited.check().is_err(), "the copied payload cannot fit");
    assert!(
        limited.aliases.borrow().is_empty(),
        "nothing kept on refusal"
    );
    let query = SparqlParser::new()
        .parse_query("SELECT * WHERE {}")
        .unwrap();
    assert!(
        native_pattern(&query, &options, &limited, false).is_err(),
        "preparation must propagate the alias refusal too"
    );
}

fn node(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("urn:{local}"))
}

/// A store of `quads`, without background maintenance: no compaction or checkpoint runs on a
/// thread of its own while a measurement does (every thread counts).
fn store(quads: impl IntoIterator<Item = (String, &'static str, String, &'static str)>) -> Engine {
    let config = EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    };
    let engine = Engine::new(config).unwrap();
    let mut tx = engine.transaction();
    for (s, p, o, g) in quads {
        tx.insert(Quad::new(node(&s), node(p), node(&o), node(g)).as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// A query's options with `graphs` as its default graph (their merge), under `memory`.
fn merging(graphs: &[&str], memory: Envelope) -> QueryOptions {
    let mut dataset = crate::results::QueryDatasetSpecification::new();
    dataset.set_default_graph(
        graphs
            .iter()
            .map(|g| GraphName::NamedNode(node(g)))
            .collect(),
    );
    let mut options = QueryOptions {
        dataset: Some(dataset),
        ..QueryOptions::default()
    };
    options.resources.memory = memory;
    options
}

fn triple(s: &str, p: &str, o: &str) -> TriplePattern {
    TriplePattern {
        subject: TermPattern::Variable(Variable::new_unchecked(s)),
        predicate: NamedNodePattern::NamedNode(node(p)),
        object: TermPattern::Variable(Variable::new_unchecked(o)),
    }
}

/// What an operator holds uncharged whatever its rows: its plan's bookkeeping (the
/// pattern's variables and scan pattern, the positions of each variable, a row buffer, the
/// tables' column lists, the measured input's variable list), made per call, not per row.
/// Uncharged by design (the executor charges rows); bounded here so that it stays small
/// (19 Oct: 324 bytes for the streamed LIMIT, 553 for the index join). A bound for these
/// fixed plans: the bookkeeping grows with the query's size (its patterns), not its data,
/// which the planner's own budget is to cover.
const PLAN_BOOKKEEPING_BYTES: usize = 640;

/// What a column of an operator's input adds to its bookkeeping, per call: its variable, its
/// header in the input's, the output's and each running chunk's column lists, a row slot
/// (19 Oct: about 122 bytes a column, the same at two chunks and at sixteen).
const COLUMN_BOOKKEEPING_BYTES: usize = 128;

/// 100 statements in two listed graphs under one-byte
/// request and server budgets, `LIMIT 100` refused with nothing left charged. And
/// measured, beyond the engine's own scan or probes, with the inputs made inside the
/// measurement: a streamed LIMIT over the merge holds exactly as much uncharged for 10,000
/// rows as for one, and an index join into it as much for a key's 5,000 matches, each in
/// three graphs (sorted, deduplicated and copied), as for one; that much is no more than
/// the plan's bookkeeping. Nothing that grows with the rows is held uncharged.
#[test]
fn merged_graph_reads_hold_no_more_than_they_charge() {
    if !alone() {
        return;
    }
    let engine = store(
        (0..100).flat_map(|i| ["g0", "g1"].map(|g| (format!("s{i}"), "p", "target".to_owned(), g))),
    );
    let query = SparqlParser::new()
        .parse_query("SELECT * FROM <urn:g0> FROM <urn:g1> WHERE { ?s <urn:p> ?o } LIMIT 100")
        .unwrap();
    let shared = SharedBudget::new(1);
    let mut options = QueryOptions::default();
    options.resources.memory = Envelope::new(Some(1), Some(shared.clone()));
    let snapshot = engine.snapshot();
    let refused = crate::evaluate_query(&snapshot, &query, &options);
    assert!(
        matches!(refused, Err(QueryEvaluationError::MemoryLimit(_))),
        "accepted: {:?}",
        refused.map(|_| ())
    );
    assert_eq!((shared.used(), shared.peak()), (0, 0));

    // What a streamed LIMIT holds uncharged beyond the engine's scan, for `rows` rows
    // projected on `projection` (none: every variable).
    let streamed = |rows: usize, projection: &[&str]| -> usize {
        let engine = store(
            (0..rows)
                .flat_map(|i| ["g0", "g1"].map(|g| (format!("s{i}"), "p", format!("o{i}"), g))),
        );
        let snapshot = engine.snapshot();
        let envelope = Envelope::unlimited();
        let ctx = Context::new(
            &snapshot,
            &merging(&["g0", "g1"], envelope.clone()),
            None,
            None,
        );
        let mut pattern = GraphPattern::Bgp {
            patterns: vec![triple("s", "p", "o")],
        };
        if !projection.is_empty() {
            pattern = GraphPattern::Project {
                inner: Box::new(pattern),
                variables: projection
                    .iter()
                    .map(|v| Variable::new_unchecked(*v))
                    .collect(),
            };
        }
        let scan = ctx.scan_pattern(&triple("s", "p", "o")).unwrap();
        let engine_scan = measure(|| {
            snapshot
                .scan_sorted_in(ctx.model, &scan.quad_pattern(), scan.permutation_for(None))
                .unwrap()
                .count()
        })
        .1;
        let (solutions, excess) = measure_within(&envelope, || {
            ctx.limited_scan(&pattern, rows)
                .ok()
                .flatten()
                .expect("the rows")
        });
        assert_eq!(solutions.table.len(), rows);
        excess.saturating_sub(engine_scan)
    };
    // What an index join holds uncharged beyond the engine's probes, for `rows` input rows
    // `width` columns wide (one key, one match in each of two graphs), in the order the
    // index reads or not: sorted first, then probed in parallel chunks past two chunks' rows.
    // The least of three measurements: the thread pool's own bookkeeping now and then
    // allocates a little while one runs (144 bytes, at either size); what grows with the
    // rows shows in every one.
    let probed_rows = |rows: usize, ordered: bool, width: usize| -> usize {
        let engine = store(["g0", "g1"].map(|g| ("hub".to_owned(), "q", "o".to_owned(), g)));
        let snapshot = engine.snapshot();
        let envelope = Envelope::unlimited();
        let options = merging(&["g0", "g1"], envelope.clone());
        let ctx = Context::new(&snapshot, &options, None, None);
        let hub = snapshot.lookup(node("hub").as_ref().into()).unwrap();
        let scan = ctx.scan_pattern(&triple("b", "q", "c")).unwrap();
        let mut bound = scan.clone();
        bound.slots[0] = Slot::Const(hub);
        let engine_probes = measure(|| {
            let mut cursor = snapshot.probe_cursor(ctx.model);
            let mut quads = 0;
            cursor.for_each(&bound.quad_pattern(), |_| quads += 1);
            quads
        })
        .1;
        let shared = [Variable::new_unchecked("b")];
        let vars: Vec<Variable> = (0..width)
            .map(|i| match i {
                0 => shared[0].clone(),
                _ => Variable::new_unchecked(format!("v{i}")),
            })
            .collect();
        let row = vec![hub.raw(); width];
        (0..3)
            .map(|_| {
                let (joined, excess) = measure_within(&envelope, || {
                    // The input made and charged inside the measurement, charged before it
                    // is made.
                    let mut held = Reservation::new(&*ctx.budget);
                    held.charge(rows * width * 8).unwrap();
                    let mut table = IdTable::with_capacity(width, rows);
                    for _ in 0..rows {
                        table.push_row(&row);
                    }
                    held.transfer();
                    let left = Solutions {
                        vars: vars.clone(),
                        table,
                        ordered,
                    };
                    ctx.probe_join(left, &scan, u64::MAX, &shared)
                        .ok()
                        .expect("the join")
                });
                assert_eq!(joined.table.len(), rows);
                ctx.consumed(joined);
                excess.saturating_sub(engine_probes)
            })
            .min()
            .expect("three")
    };
    // What an index join holds uncharged beyond the engine's probes, for a key's `fanout`
    // matches in each of three graphs.
    let probed = |fanout: usize| -> usize {
        let engine =
            store((0..fanout).flat_map(|i| {
                ["g0", "g1", "g2"].map(|g| ("hub".to_owned(), "q", format!("o{i}"), g))
            }));
        let snapshot = engine.snapshot();
        let envelope = Envelope::unlimited();
        let options = merging(&["g0", "g1", "g2"], envelope.clone());
        let ctx = Context::new(&snapshot, &options, None, None);
        let hub = snapshot.lookup(node("hub").as_ref().into()).unwrap();
        // `?b ?q ?c`: two values a match, sorted and copied through the probe's scratch.
        let pattern = TriplePattern {
            predicate: NamedNodePattern::Variable(Variable::new_unchecked("q")),
            ..triple("b", "q", "c")
        };
        let scan = ctx.scan_pattern(&pattern).unwrap();
        let mut bound = scan.clone();
        bound.slots[0] = Slot::Const(hub);
        let engine_probes = measure(|| {
            let mut cursor = snapshot.probe_cursor(ctx.model);
            let mut quads = 0;
            cursor.for_each(&bound.quad_pattern(), |_| quads += 1);
            quads
        })
        .1;
        let shared = [Variable::new_unchecked("b")];
        let (joined, excess) = measure_within(&envelope, || {
            // The input made and charged inside the measurement.
            let left = ctx
                .produced(Solutions {
                    vars: shared.to_vec(),
                    table: IdTable::from_rows(1, std::iter::once(&[hub.raw()][..])),
                    ordered: false,
                })
                .ok()
                .expect("charged");
            ctx.probe_join(left, &scan, u64::MAX, &shared)
                .ok()
                .expect("the join")
        });
        assert_eq!(joined.table.len(), fanout);
        excess.saturating_sub(engine_probes)
    };
    // Each row scales one dimension that grows with the data: the rows a LIMIT streams
    // (plain, and projected on unbound variables: columns made per row), a key's matches,
    // and an index join's input rows, kept in order or sorted first, and 32 columns wide
    // (two chunks against sixteen, both on the parallel path). Each is bounded by its
    // plan's bookkeeping.
    let unbound = ["s", "o", "missing0", "missing1"];
    for (operator, one, many, columns) in [
        ("streamed LIMIT", streamed(1, &[]), streamed(10_000, &[]), 0),
        (
            "streamed LIMIT, unbound projected",
            streamed(2_000, &unbound),
            streamed(10_000, &unbound),
            0,
        ),
        ("index join", probed(1), probed(5_000), 0),
        (
            "index join, input in order",
            probed_rows(8_192, true, 1),
            probed_rows(65_536, true, 1),
            0,
        ),
        (
            "index join, input sorted",
            probed_rows(8_192, false, 1),
            probed_rows(65_536, false, 1),
            0,
        ),
        (
            "index join, wide input",
            probed_rows(8_192, true, 32),
            probed_rows(65_536, true, 32),
            32,
        ),
    ] {
        assert_eq!(many, one, "{operator}: uncharged bytes grow with the rows");
        let bound = PLAN_BOOKKEEPING_BYTES + columns * COLUMN_BOOKKEEPING_BYTES;
        assert!(
            one <= bound,
            "{operator}: {one} uncharged bytes, more than the plan's bookkeeping"
        );
    }
}

/// Guard (PR #84's timing): one solution without
/// bindings counts nothing, so making and consuming it, as an empty group does once per row
/// of a substituted EXISTS, never draws on the query's budget: its peak stays where it was.
/// Two such rows count one id, charged where they are made and released where they are
/// consumed.
#[test]
fn a_solution_without_bindings_draws_nothing_from_the_budget() {
    let engine = store([]);
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let ctx = Context::new(&snapshot, &options, None, None);
    // What the evaluation holds from its start (its reads' state); nothing charged and
    // released before, so a charge now would raise the peak.
    let held = ctx.budget.used();
    assert_eq!(ctx.budget.peak(), held, "a fresh evaluation");
    for _ in 0..3 {
        let unit = ctx.unit().ok().expect("one solution");
        ctx.consumed(unit);
    }
    assert_eq!((ctx.budget.used(), ctx.budget.peak()), (held, held));
    let two = ctx
        .produced(Solutions {
            vars: Vec::new(),
            table: IdTable::from_rows(0, [&[][..], &[][..]]),
            ordered: false,
        })
        .ok()
        .expect("room");
    assert_eq!(ctx.budget.used(), held + 8);
    ctx.consumed(two);
    assert_eq!(ctx.budget.used(), held);
}

/// Spec: what a table is charged is what its
/// consumer releases. One solution without bindings counts nothing, so an operator that gives
/// such a row a column, in place or in a table it makes of it, charges that column, or
/// consuming its answer releases another holder's charge: a projection's UNDEF column, a
/// union's widening, GRAPH ?g's column, a BIND's column, LATERAL's put-in column, and
/// SERVICE ?e's endpoint column (that one on any width). Each pattern is
/// evaluated with another holder's charge on the query's budget; after its answer is
/// consumed the budget holds at least that much again. Every term the cases name is
/// stored, so no computed term's kept charge covers a release.
#[test]
fn a_column_given_to_a_row_without_columns_is_charged() {
    use crate::{ServiceCall, ServiceClient, ServiceResults, Services};
    use nrese_sparql_syntax::Query;

    /// An endpoint whose every answer is five rows of one variable, a stored term.
    struct Five;
    impl ServiceClient for Five {
        fn select(
            &self,
            _endpoint: &str,
            _query: &str,
            _call: ServiceCall<'_>,
        ) -> Result<ServiceResults, QueryEvaluationError> {
            let x = Term::from(node("a"));
            Ok(ServiceResults {
                variables: vec![Variable::new_unchecked("x")],
                rows: vec![vec![Some(x)]; 5],
            })
        }
    }

    let engine =
        store((0..3).map(|g| ("a".to_owned(), "r", "b".to_owned(), ["g0", "g1", "g2"][g])));
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        services: Some(Services(Arc::new(Five))),
        ..QueryOptions::default()
    };
    let cases = [
        ("a projection's UNDEF column", "SELECT ?u WHERE { }"),
        (
            "a union's widening",
            "SELECT * WHERE { { } UNION { VALUES ?u { <urn:a> } } }",
        ),
        ("GRAPH ?g's column", "SELECT * WHERE { GRAPH ?g { } }"),
        ("a BIND's column", "SELECT * WHERE { BIND(<urn:a> AS ?u) }"),
        (
            "LATERAL's put-in column",
            "SELECT * WHERE { VALUES ?s { <urn:a> <urn:b> } LATERAL { FILTER(?s = ?s) } }",
        ),
        (
            "SERVICE ?e's endpoint column",
            "SELECT * WHERE { VALUES ?e { <urn:b> } SERVICE ?e { ?a ?b ?x } }",
        ),
    ];
    // Every case's verdict, not only the first failing one's.
    let mut failures = Vec::new();
    for (case, text) in cases {
        let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
            panic!("{case}: a SELECT")
        };
        let ctx = Context::new(&snapshot, &options, None, None);
        let mut other = Reservation::new(&*ctx.budget);
        other.charge(1 << 20).unwrap();
        let before = ctx.budget.used();
        match ctx.eval(&pattern) {
            Ok(answer) if answer.table.is_empty() => {
                failures.push(format!("{case}: no rows, nothing tested"));
            }
            Ok(answer) => ctx.consumed(answer),
            Err(_) => failures.push(format!("{case}: refused")),
        }
        let after = ctx.budget.used();
        if after < before {
            failures.push(format!(
                "{case}: consuming the answer released {} bytes of another holder's charge",
                before - after
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

/// Spec: under a 4 KiB envelope no grant holds spare, so CONSTRUCT's two grants (the
/// copies it keeps to emit a triple once, and the triples) charge exactly and answer its
/// one triple, never refused for spare.
#[test]
fn construct_under_a_small_envelope_is_never_refused_for_spare() {
    let engine = store([]);
    let snapshot = engine.snapshot();
    let query = SparqlParser::new()
        .parse_query("CONSTRUCT { <urn:s> <urn:p> <urn:o> } WHERE { }")
        .unwrap();
    let mut options = QueryOptions::default();
    options.resources.memory = Envelope::new(Some(4 << 10), None);
    let answer = crate::evaluate_query(&snapshot, &query, &options);
    assert!(answer.is_ok(), "refused: {:?}", answer.err());
    assert!(!options.resources.memory.refused());
}

/// A store of default-graph statements `urn:s urn:p urn:o`, without background maintenance.
fn default_store(statements: impl IntoIterator<Item = (String, String, String)>) -> Engine {
    let config = EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    };
    let engine = Engine::new(config).unwrap();
    let mut tx = engine.transaction();
    for (s, p, o) in statements {
        let quad = Quad::new(node(&s), node(&p), node(&o), GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// A path's end: `?name` a variable, else the IRI `urn:name`.
fn end(text: &str) -> TermPattern {
    match text.strip_prefix('?') {
        Some(name) => TermPattern::Variable(Variable::new_unchecked(name)),
        None => TermPattern::NamedNode(node(text)),
    }
}

fn link(p: &str) -> PropertyPathExpression {
    PropertyPathExpression::NamedNode(node(p))
}

/// A path pattern: its subject, path and object ([`end`]).
type PathTerms<'a> = (&'a str, &'a PropertyPathExpression, &'a str);

/// A path pattern that owns its path, for a case to return.
type PathCase = (&'static str, PropertyPathExpression, &'static str);

/// `subject path object` over `engine`'s default graph under a request limit of `limit`
/// bytes (`None`: unlimited): its rows or the refusal, and the most it held beyond its charge
/// at any moment ([`measure_within`]: a charge released while its memory lives counts there).
fn path_held(
    engine: &Engine,
    (subject, path, object): PathTerms<'_>,
    limit: Option<usize>,
) -> (Result<usize, String>, usize) {
    let snapshot = engine.snapshot();
    let mut options = QueryOptions::default();
    options.resources.memory = Envelope::new(limit, None);
    let ctx = Context::new(&snapshot, &options, None, None);
    let (subject, object) = (end(subject), end(object));
    measure_within(&options.resources.memory, || {
        ctx.path(&subject, path, &object)
            .map(|solutions| solutions.table.len())
            .map_err(|error| format!("{:?}", QueryEvaluationError::from(error)))
    })
}

/// Guard: a path's buffers hold no more than they are charged at any moment, so a query
/// sharing the server's budget can never take the room of memory that still lives. Each
/// case runs at `rows` and at `more` rows, and the most it held beyond its charge may not
/// grow by a byte a row it adds: what grows with the rows is charged throughout (what doesn't
/// is the plan's bookkeeping, the same at both sizes).
/// `case` makes the store for a size and names the path pattern, `limit` the request's limit
/// at that size.
fn holds_nothing_uncharged_per_row(
    name: &str,
    (rows, more): (usize, usize),
    case: impl Fn(usize) -> (Engine, PathCase),
    limit: impl Fn(usize) -> Option<usize>,
    answer: impl Fn(Result<usize, String>, usize) -> Result<(), String>,
) -> Result<(), String> {
    let held = |n: usize| {
        let (engine, (subject, path, object)) = case(n);
        let (rows, excess) = path_held(&engine, (subject, &path, object), limit(n));
        answer(rows, n).map_err(|wrong| format!("{name} at {n} rows: {wrong}"))?;
        Ok::<_, String>(excess)
    };
    let (few, many) = (held(rows)?, held(more)?);
    eprintln!("{name}: {few} bytes beyond its charge at {rows} rows, {many} at {more}");
    match many.saturating_sub(few) < more - rows {
        true => Ok(()),
        false => Err(format!(
            "{name}: held {few} bytes beyond its charge at {rows} rows, {many} at {more}"
        )),
    }
}

/// The answer must be `n` rows.
fn rows_of(rows: Result<usize, String>, n: usize) -> Result<(), String> {
    match rows {
        Ok(rows) if rows == n => Ok(()),
        other => Err(format!("answered {other:?}, not {n} rows")),
    }
}

/// Spec: every row-sized buffer of a path is charged while it lives, through the move into
/// its table and through a refusal.
/// Cases, each at two sizes:
/// - `<h> (p|missing) ?y` over 2^k + 1 statements (T1): the union's vector has room for 2^(k+1)
///   ends; moved into its column, its whole capacity stays charged (it was released down to
///   its length, then charged again, at 2510b6e0).
/// - `?x (p|missing) ?y` (T2): the pairs' columns are made beside the pairs, whose charge
///   goes only once they are freed.
/// - T2 under a limit of its answer's two columns alone, n ids each (T3), which the pairs
///   and their columns can't fit together: refused, wherever the refusal comes (the union's
///   growth or a column), and every buffer freed before its charge is released.
/// - `<h> p/q ?y` (T4, a sequence from a node), `?x p/q ?y` (T5, every pair), `?x p/(q/r) ?y`
///   (T6, a step that isn't a link), `<h> p/q <b>` (T7, both ends bound: the ways counted): a
///   step's input is freed before its charge goes.
#[test]
fn a_paths_buffers_are_charged_while_they_live() {
    if !alone() {
        return;
    }
    let either = || PropertyPathExpression::Alternative(vec![link("p"), link("missing")]);
    let fanned =
        |n: usize| default_store((0..n).map(|i| ("h".to_owned(), "p".to_owned(), format!("n{i}"))));
    let unlimited = |_| None;
    let refused = |rows: Result<usize, String>, _| match rows {
        Err(refusal) if refusal.contains("MemoryLimit") => Ok(()),
        other => Err(format!("answered {other:?}, not refused")),
    };
    // A sequence `p/q` whose middle nodes are `m<i>`: from `h` (T4), or from `x<i>` (T5).
    let chain = |n: usize, shared_start: bool| {
        default_store((0..n).flat_map(|i| {
            let start = match shared_start {
                true => "h".to_owned(),
                false => format!("x{i}"),
            };
            [
                (start, "p".to_owned(), format!("m{i}")),
                (format!("m{i}"), "q".to_owned(), format!("y{i}")),
            ]
        }))
    };
    let sequence = |steps: Vec<PropertyPathExpression>| PropertyPathExpression::Sequence(steps);
    let (wide, narrow) = ((32_769, 65_537), (4_097, 8_193));
    let failures: Vec<String> = [
        holds_nothing_uncharged_per_row(
            "T1 <h> (p|missing) ?y",
            wide,
            |n| (fanned(n), ("h", either(), "?y")),
            unlimited,
            rows_of,
        ),
        holds_nothing_uncharged_per_row(
            "T2 ?x (p|missing) ?y",
            wide,
            |n| (fanned(n), ("?x", either(), "?y")),
            unlimited,
            rows_of,
        ),
        holds_nothing_uncharged_per_row(
            "T3 ?x (p|missing) ?y refused under its columns' bytes",
            wide,
            |n| (fanned(n), ("?x", either(), "?y")),
            |n: usize| Some(2 * n * 8),
            refused,
        ),
        holds_nothing_uncharged_per_row(
            "T4 <h> p/q ?y",
            narrow,
            |n| {
                (
                    chain(n, true),
                    ("h", sequence(vec![link("p"), link("q")]), "?y"),
                )
            },
            unlimited,
            rows_of,
        ),
        holds_nothing_uncharged_per_row(
            "T5 ?x p/q ?y",
            narrow,
            |n| {
                (
                    chain(n, false),
                    ("?x", sequence(vec![link("p"), link("q")]), "?y"),
                )
            },
            unlimited,
            rows_of,
        ),
        holds_nothing_uncharged_per_row(
            "T6 ?x p/(q/r) ?y",
            narrow,
            |n| {
                let engine = default_store(
                    std::iter::once(("a".to_owned(), "p".to_owned(), "m".to_owned())).chain(
                        (0..n).flat_map(|i| {
                            [
                                ("m".to_owned(), "q".to_owned(), format!("x{i}")),
                                (format!("x{i}"), "r".to_owned(), format!("y{i}")),
                            ]
                        }),
                    ),
                );
                let inner = sequence(vec![link("q"), link("r")]);
                (engine, ("?x", sequence(vec![link("p"), inner]), "?y"))
            },
            unlimited,
            rows_of,
        ),
        holds_nothing_uncharged_per_row(
            "T7 <h> p/q <b>",
            narrow,
            |n| {
                let engine = default_store((0..n).flat_map(|i| {
                    [
                        ("h".to_owned(), "p".to_owned(), format!("m{i}")),
                        (format!("m{i}"), "q".to_owned(), "b".to_owned()),
                    ]
                }));
                (engine, ("h", sequence(vec![link("p"), link("q")]), "b"))
            },
            unlimited,
            rows_of,
        ),
    ]
    .into_iter()
    .filter_map(Result::err)
    .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Spec: a path with both ends
/// bound answers as many solutions as it connects the ends ways, a table without columns of
/// that many rows, charged before its rows are made. Over `a p a`, 64 steps of `(p|p)`
/// connect `a` to `a` 2^64 ways, saturated to `usize::MAX`: refused at once, within its
/// deadline. Made row by row and charged afterwards, they ran for good.
#[test]
fn a_both_bound_paths_rows_are_charged_before_they_are_made() {
    let (answered, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let engine = default_store([("a".to_owned(), "p".to_owned(), "a".to_owned())]);
        let snapshot = engine.snapshot();
        let options = QueryOptions::default();
        let ctx = Context::new(&snapshot, &options, None, None);
        let step = PropertyPathExpression::Alternative(vec![link("p"), link("p")]);
        let path = PropertyPathExpression::Sequence(vec![step; 64]);
        let solutions = ctx
            .path(&end("a"), &path, &end("a"))
            .map(|solutions| solutions.table.len())
            .map_err(|error| format!("{:?}", QueryEvaluationError::from(error)));
        let _ = answered.send(solutions);
    });
    let solutions = answer
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("answered within 30 s");
    assert!(
        matches!(&solutions, Err(refusal) if refusal.contains("MemoryLimit")),
        "{solutions:?}"
    );
}

/// `urn:n0 p urn:n1 p … urn:n<n-1>`, closed into a cycle where `cycle`: a cycle is one
/// strongly connected component whose closure has n² pairs; a chain is n components whose
/// reach sets hold n(n+1)/2 ids, its closure n(n-1)/2 pairs.
fn linked(n: usize, cycle: bool) -> Engine {
    let last = if cycle { n } else { n - 1 };
    default_store((0..last).map(|i| (format!("n{i}"), "p".to_owned(), format!("n{}", (i + 1) % n))))
}

fn plus(p: &str) -> PropertyPathExpression {
    PropertyPathExpression::OneOrMore(Box::new(link(p)))
}

/// `query` over `engine` under a request limit of `limit` bytes: its rows or the refusal, and
/// the most its evaluation held at once ([`measure`]).
fn query_held(engine: &Engine, query: &str, limit: usize) -> (Result<usize, String>, usize) {
    let snapshot = engine.snapshot();
    let query = SparqlParser::new().parse_query(query).unwrap();
    let mut options = QueryOptions::default();
    options.resources.memory = Envelope::new(Some(limit), None);
    measure(
        || match crate::evaluate_query(&snapshot, &query, &options) {
            Ok(crate::QueryResults::Solutions(mut rows)) => rows
                .try_fold(0, |n, row| row.map(|_| n + 1))
                .map_err(|error| format!("{error:?}")),
            Ok(_) => Err("not solutions".to_owned()),
            Err(error) => Err(format!("{error:?}")),
        },
    )
}

/// Spec: a closure's quadratic structures are charged before they are allocated,
/// so a request whose limit they don't fit is refused while it holds little.
/// Under a 1 MiB limit:
/// - `?s p+ ?o` over a 1,024-node cycle: 1,048,576 pairs, 16 MiB of them;
/// - over a 2,048-node chain: its reach sets, 2,098,176 ids (8 MiB), before its 2,096,128
///   pairs;
/// - `?s p+ ?o` from 4,097 bound starts (past the 4,096 a closure probes the index from), each
///   leading into a 1,024-node cycle: 4,097 × 1,025 pairs from the bound values' closure.
///
/// Each must be refused before holding a quarter of what it refuses (4 MiB, 2 MiB, 16 MiB).
#[test]
fn a_closures_quadratic_parts_are_refused_before_they_are_allocated() {
    if !alone() {
        return;
    }
    const LIMIT: usize = 1 << 20;
    let pairs_query = "SELECT ?s ?o WHERE { ?s <urn:p>+ ?o }";
    let starts = default_store(
        (0..1024)
            .map(|i| {
                (
                    format!("n{i}"),
                    "p".to_owned(),
                    format!("n{}", (i + 1) % 1024),
                )
            })
            .chain((0..4097).flat_map(|i| {
                [
                    (format!("s{i}"), "p".to_owned(), "n0".to_owned()),
                    (format!("s{i}"), "t".to_owned(), "c".to_owned()),
                ]
            })),
    );
    let bound_query = "SELECT ?s ?o WHERE { ?s <urn:t> <urn:c> . ?s <urn:p>+ ?o }";
    let cases = [
        (
            "a 1,024-node cycle",
            linked(1024, true),
            pairs_query,
            (1 << 20) * 16,
        ),
        (
            "a 2,048-node chain",
            linked(2048, false),
            pairs_query,
            2_098_176 * 4,
        ),
        ("4,097 bound starts", starts, bound_query, 4097 * 1025 * 16),
    ];
    let failures: Vec<String> = cases
        .into_iter()
        .filter_map(|(name, engine, query, refused_bytes)| {
            let (rows, held) = query_held(&engine, query, LIMIT);
            eprintln!("{name}: {rows:?}, held {held} bytes at most");
            let refused = matches!(&rows, Err(refusal) if refusal.contains("MemoryLimit"));
            match refused && held < refused_bytes / 4 {
                true => None,
                false => Some(format!(
                    "{name}: {rows:?} holding {held} bytes, a quarter of what it refuses {}",
                    refused_bytes / 4
                )),
            }
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Spec (as above, and #169's invariant): a closure's buffers are charged while they live:
/// what `?s p+ ?o` holds beyond its charge at any moment is the same for a cycle of 256 nodes
/// and of 512 (65,536 and 262,144 pairs), and for a chain of 512 and 1,024 (its reach sets).
/// Charged on arrival, after they were made, the pairs and the reach sets were held uncharged.
#[test]
fn a_closures_buffers_are_charged_while_they_live() {
    if !alone() {
        return;
    }
    let unlimited = |_| None;
    let failures: Vec<String> = [
        holds_nothing_uncharged_per_row(
            "?s p+ ?o over a cycle",
            (256, 512),
            |n| (linked(n, true), ("?s", plus("p"), "?o")),
            unlimited,
            |rows, n| rows_of(rows, n * n),
        ),
        holds_nothing_uncharged_per_row(
            "?s p+ ?o over a chain",
            (512, 1024),
            |n| (linked(n, false), ("?s", plus("p"), "?o")),
            unlimited,
            |rows, n| rows_of(rows, n * (n - 1) / 2),
        ),
    ]
    .into_iter()
    .filter_map(Result::err)
    .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Spec: a closure searched from a bound end
/// charges what it holds while it searches (the nodes seen, the order, the frontiers), so a
/// request whose limit they don't fit is refused while it holds little. Over a 131,072-node
/// chain under a 1 MiB limit, the search reaches every node:
/// - `<n0> p+ ?o`, forwards;
/// - `?s p+ <n131071>`, backwards;
/// - `?s t c . ?s p+ ?o`, one bound start in a join (the bound values' search per start).
///
/// Each must be refused while holding less than 2 MiB: the order of 131,072 ids alone is 1 MiB,
/// and a set of the nodes seen more. Searched uncharged and charged on arrival, both were held
/// before the refusal.
///
/// The store's planner statistics, which the first join planned on a store builds and keeps
/// for every later query (about 5 MB over this chain), are the store's, not the search's: a
/// join is planned once before the cases are measured.
#[test]
fn a_search_from_a_bound_end_is_charged_while_it_searches() {
    if !alone() {
        return;
    }
    const LIMIT: usize = 1 << 20;
    const N: usize = 1 << 17;
    let engine = default_store(
        (0..N - 1)
            .map(|i| (format!("n{i}"), "p".to_owned(), format!("n{}", i + 1)))
            .chain([
                ("s".to_owned(), "p".to_owned(), "n0".to_owned()),
                ("s".to_owned(), "t".to_owned(), "c".to_owned()),
            ]),
    );
    let join = "SELECT ?s ?o WHERE { ?s <urn:t> <urn:c> . ?s <urn:p>+ ?o }";
    let _ = query_held(&engine, join, LIMIT);
    let last = format!("SELECT ?s WHERE {{ ?s <urn:p>+ <urn:n{}> }}", N - 1);
    let cases = [
        (
            "forwards from a bound start",
            "SELECT ?o WHERE { <urn:n0> <urn:p>+ ?o }",
        ),
        ("backwards from a bound end", last.as_str()),
        ("one bound start in a join", join),
    ];
    let failures: Vec<String> = cases
        .into_iter()
        .filter_map(|(name, query)| {
            let (rows, held) = query_held(&engine, query, LIMIT);
            eprintln!("{name}: {rows:?}, held {held} bytes at most");
            let refused = matches!(&rows, Err(refusal) if refusal.contains("MemoryLimit"));
            match refused && held < 2 * LIMIT {
                true => None,
                false => Some(format!(
                    "{name}: {rows:?} holding {held} bytes, not refused under {}",
                    2 * LIMIT
                )),
            }
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Spec (D16-579): a LIMIT over several patterns joins its first pattern's rows in morsels
/// until enough come out. Once its answer is consumed, the query's budget holds what it held
/// before, as after any other pattern: every table charged on the way was released with it.
/// A charge kept past its table would refuse the query's later work for memory that is free.
#[test]
fn a_limit_over_several_patterns_leaves_nothing_charged() {
    use nrese_sparql_syntax::Query;
    // Far more first-pattern rows than one morsel (`MIN_MORSEL`), each with a partner, so the
    // first morsel's rows alone meet the limit and the rest are never joined.
    const ROWS: usize = 10_000;
    let engine = default_store((0..ROWS).flat_map(|i| {
        [
            (format!("s{i}"), "p".to_owned(), format!("o{i}")),
            (format!("s{i}"), "q".to_owned(), format!("x{i}")),
        ]
    }));
    let snapshot = engine.snapshot();
    // By probes too, where the first morsel's first rows are read alone: enough of them, and
    // (no `?o` has an `?x`) none, so that the whole pattern is read after them.
    for (index_joins, joined, given) in [
        (None, "?s", 10),
        (Some(true), "?s", 10),
        (Some(true), "?o", 0),
    ] {
        let options = QueryOptions {
            index_joins,
            ..QueryOptions::default()
        };
        let text = format!("SELECT * WHERE {{ ?s <urn:p> ?o . {joined} <urn:q> ?x }} LIMIT 10");
        let Query::Select { pattern, .. } = SparqlParser::new().parse_query(&text).unwrap() else {
            panic!("a SELECT")
        };
        let ctx = Context::new(&snapshot, &options, None, None);
        let before = ctx.budget.used();
        let answer = ctx.eval(&pattern).ok().expect("room");
        assert_eq!(answer.table.len(), given, "{text}: the limit's rows");
        ctx.consumed(answer);
        let held = ctx.budget.used() as i64 - before as i64;
        assert_eq!(
            held,
            0,
            "{text}: after the LIMIT's answer was consumed the budget still holds {held} bytes; \
             it should hold 0 (the first pattern's {ROWS} rows of two columns are {} bytes)",
            ROWS * 2 * 8
        );
    }
}

/// Spec: a small LIMIT whose first rows bring too few reads the first pattern whole with nothing
/// of them held but the rows they gave. That read takes twice the pattern's bytes for a moment
/// (asserted and inferred statements, merged); with room for that and little more the query
/// answers. Here the first subject has 4,000 partners, none of which its filter keeps, and the
/// ten rows come from subjects behind the first 64.
#[test]
fn a_limit_that_reads_the_whole_after_its_first_rows_has_let_them_go() {
    use nrese_sparql_syntax::Query;
    const ROWS: usize = 20_000;
    let mut statements = vec![];
    for i in 0..ROWS {
        statements.push((format!("s{i}"), "p", format!("a{i}")));
    }
    for i in 0..4_000 {
        statements.push(("s0".to_owned(), "q", format!("b{i}")));
    }
    for i in 65..75 {
        statements.push((format!("s{i}"), "q", format!("a{i}")));
    }
    for i in 0..ROWS {
        statements.push((format!("z{i}"), "q", "b".to_owned()));
    }
    let engine = default_store([]);
    let mut tx = engine.transaction();
    for (i, (s, p, o)) in statements.iter().enumerate() {
        // Half of the first pattern is inferred.
        if *p == "p" && i % 2 == 1 {
            let [s, p, o] =
                [s.as_str(), *p, o.as_str()].map(|name| tx.intern(node(name).as_ref().into()));
            assert!(tx.insert_inferred(nrese_engine::EncodedTriple::new(s, p, o)));
        } else {
            let quad = Quad::new(node(s), node(p), node(o), GraphName::DefaultGraph);
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    engine.compact();
    let snapshot = engine.snapshot();
    let text = "SELECT * WHERE { ?s <urn:p> ?a . ?s <urn:q> ?b FILTER(sameTerm(?a, ?b)) } LIMIT 10";
    let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
        panic!("a SELECT")
    };
    let whole = 2 * ROWS * 2 * 8;
    let limit = own_bytes(&snapshot) + whole + (32 << 10);
    let mut options = QueryOptions {
        index_joins: Some(true),
        ..QueryOptions::default()
    };
    options.resources.memory = Envelope::new(Some(limit), None);
    let ctx = Context::new(&snapshot, &options, None, None);
    let found = match ctx.eval(&pattern).map_err(QueryEvaluationError::from) {
        Ok(answer) => Ok(answer.table.len()),
        Err(error) => Err(error.to_string()),
    };
    assert_eq!(found, Ok(10), "within {limit} bytes");
}

/// Spec: a join under a LIMIT whose first pattern has asserted and inferred statements that memory
/// has no room to merge reads them row by row, in stages, each from where the last one ended. The
/// answer is the one given with room, in its order; once it is consumed, nothing stays charged.
///
/// - Input: 40,000 statements `s p a`, in turn asserted and inferred; every hundredth subject has a
///   partner, and 120 rows are wanted. All the statements' rows are 640,000 bytes; the budget has
///   560,000.
/// - Expected: 120 rows, the same as with room. With room one scan gives all 40,000 statements;
///   without, several give fewer.
#[test]
fn a_limit_reads_in_stages_what_memory_has_no_room_to_merge() {
    use nrese_sparql_syntax::Query;
    const ROWS: usize = 40_000;
    let engine = default_store([]);
    let mut tx = engine.transaction();
    for i in 0..ROWS {
        let [s, p, o] = [format!("s{i}"), "p".to_owned(), format!("a{i}")]
            .map(|name| tx.intern(node(&name).as_ref().into()));
        let one = nrese_engine::EncodedTriple::new(s, p, o);
        assert!(match i % 2 {
            0 => tx.insert_encoded(one.in_default_graph()),
            _ => tx.insert_inferred(one),
        });
    }
    let partners = (0..ROWS).step_by(100).map(|i| format!("s{i}"));
    for s in partners.chain((0..2 * ROWS).map(|i| format!("z{i}"))) {
        let quad = Quad::new(node(&s), node("q"), node("b"), GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine.compact();
    let snapshot = engine.snapshot();
    let text = "SELECT * WHERE { ?s <urn:p> ?a . ?s <urn:q> ?b } LIMIT 120";
    let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
        panic!("a SELECT")
    };
    let read = |limit: Option<usize>| {
        let mut options = QueryOptions {
            index_joins: Some(true),
            ..QueryOptions::default()
        };
        options.resources.memory = Envelope::new(limit, None);
        let mut ctx = Context::new(&snapshot, &options, None, None);
        ctx.trace = Some(RefCell::default());
        let before = ctx.budget.used();
        let answer = ctx.eval(&pattern).map_err(QueryEvaluationError::from);
        let answer = answer.unwrap_or_else(|error| panic!("within {limit:?} bytes: {error}"));
        let columns: Vec<Vec<u64>> = answer.table.columns().iter().map(|c| c.to_vec()).collect();
        ctx.consumed(answer);
        // Planning's counts stay for the query.
        let left = ctx.budget.used() - before - ctx.distinct_counts.borrow().charged();
        assert_eq!(left, 0, "left charged within {limit:?}");
        let steps = ctx.trace.take().expect("traced").into_inner();
        let scans = steps.iter().filter(|s| s.operator == "scan");
        let scans = scans.filter(|s| s.detail.contains("urn:p"));
        (columns, scans.map(|s| s.rows).collect::<Vec<u64>>())
    };
    let (answer, whole) = read(None);
    assert_eq!((answer[0].len(), &whole[..]), (120, &[ROWS as u64][..]));
    let (staged, stages) = read(Some(own_bytes(&snapshot) + 560_000));
    assert!(
        stages.len() > 1 && stages.iter().sum::<u64>() < ROWS as u64,
        "read in stages: {stages:?}"
    );
    assert!(staged == answer, "other rows in stages of {stages:?}");
}

/// Spec: of what a morsel's joins bring, a LIMIT keeps the rows it still wants, and copies no
/// others into its answer. The first 64 subjects have no partner, so the first rows bring none; the
/// next 960 have 54 each, 51,840 rows for ten wanted. The budget has room for joining them, by
/// doubling, but not for a copy of them all beside them.
#[test]
fn a_limit_over_several_patterns_copies_only_the_rows_it_wants() {
    use nrese_sparql_syntax::Query;
    let first = (0..2_000).map(|i| (format!("s{i}"), "p".to_owned(), format!("a{i}")));
    let partners = (64..1_024)
        .flat_map(|i| (0..54).map(move |j| (format!("s{i}"), "q".to_owned(), format!("b{j}"))));
    let engine = default_store(first.chain(partners));
    engine.compact();
    let snapshot = engine.snapshot();
    let text = "SELECT * WHERE { ?s <urn:p> ?a . ?s <urn:q> ?b } LIMIT 10";
    let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
        panic!("a SELECT")
    };
    let limit = own_bytes(&snapshot) + 2_630_000;
    let mut options = QueryOptions {
        index_joins: Some(true),
        ..QueryOptions::default()
    };
    options.resources.memory = Envelope::new(Some(limit), None);
    let ctx = Context::new(&snapshot, &options, None, None);
    let found = match ctx.eval(&pattern).map_err(QueryEvaluationError::from) {
        Ok(answer) => Ok(answer.table.len()),
        Err(error) => Err(error.to_string()),
    };
    assert_eq!(found, Ok(10), "within {limit} bytes");
}

/// The rows `text` finds in `snapshot` within `room` bytes beside the context's own, or why not;
/// `probed`: with every join by lookups, so that the first rows are joined alone.
fn found_within(
    snapshot: &Snapshot,
    text: &str,
    room: usize,
    probed: bool,
) -> Result<usize, String> {
    let query = SparqlParser::new().parse_query(text).unwrap();
    let nrese_sparql_syntax::Query::Select { pattern, .. } = query else {
        panic!("a SELECT")
    };
    let mut options = QueryOptions {
        equality_early_expansion: true,
        index_joins: probed.then_some(true),
        ..QueryOptions::default()
    };
    options.resources.memory = Envelope::new(Some(own_bytes(snapshot) + room), None);
    let ctx = Context::new(snapshot, &options, None, None);
    match ctx.eval(&pattern).map_err(QueryEvaluationError::from) {
        Ok(answer) => Ok(answer.table.len()),
        Err(error) => Err(error.to_string()),
    }
}

/// Spec: a filter on the first pattern doesn't change which of its rows a LIMIT joins at once: the
/// rows that it leaves go through the joins 1,024 at a time, wherever a stage of the read ends.
///
/// - Input: 8,192 subjects, the first 64 dropped by the filter, or 54 of them, so that ten of the
///   first rows are left and joined alone. Of those left the first nine and the 2,048th have one
///   partner each, the 2,049th 50,000. The budget has no room for its rows.
/// - Expected: ten rows, from the first 2,048.
#[test]
fn a_filtered_limit_joins_no_more_rows_at_once_than_a_whole_read() {
    for (dropped, probed) in [(64, false), (54, true)] {
        let first = (0..8_192).map(|i| match i < dropped {
            true => (format!("s{i}"), "p".to_owned(), "drop".to_owned()),
            false => (format!("s{i}"), "p".to_owned(), format!("a{i}")),
        });
        let one = (dropped..dropped + 9).chain([dropped + 2_047]);
        let one = one.map(|i| (format!("s{i}"), "q".to_owned(), "b".to_owned()));
        let last = format!("s{}", dropped + 2_048);
        let many = (0..50_000).map(|j| (last.clone(), "q".to_owned(), format!("b{j}")));
        let engine = default_store(first.chain(one).chain(many));
        engine.compact();
        let text = "SELECT * WHERE { ?s <urn:p> ?a . ?s <urn:q> ?b FILTER(!sameTerm(?a, <urn:drop>)) } LIMIT 10";
        let found = found_within(&engine.snapshot(), text, 1_000_000, probed);
        assert_eq!(found, Ok(10), "{dropped} dropped");
    }
}

/// Spec: rows read for a LIMIT's join are held once while it runs.
///
/// - Input: 8,192 statements, 1,024 of them loops, each of whose subjects has one partner. The budget
///   has room for the loops' rows, and for the join over them, but not for a copy of them beside it.
/// - Expected: ten rows.
#[test]
fn a_limit_joins_the_rows_it_read_without_a_copy_beside_them() {
    let first = (0..8_192).map(|i| match i < 1_024 {
        true => (format!("s{i}"), "p".to_owned(), format!("s{i}")),
        false => (format!("s{i}"), "p".to_owned(), "o".to_owned()),
    });
    let partners = (0..1_024).map(|i| (format!("s{i}"), "q".to_owned(), "b".to_owned()));
    let others = (0..40_000).map(|i| (format!("z{i}"), "q".to_owned(), "b".to_owned()));
    let engine = default_store(first.chain(partners).chain(others));
    engine.compact();
    let text = "SELECT * WHERE { ?s <urn:p> ?s . ?s <urn:q> ?b } LIMIT 10";
    let found = found_within(&engine.snapshot(), text, 45_000, false);
    assert_eq!(found, Ok(10));
}

/// Spec: a LIMIT's joins run without the memory of the read before them, also where that read
/// expands equal names, whose merge holds a key for each: 16,384 names of one thing, 512 KiB.
///
/// - Input: `s p` each of the names, `s q` 64 others. The budget has room for the names' rows and
///   for a join over them, not for the merge beside it.
/// - Expected: ten rows.
#[test]
fn a_limit_over_equal_names_joins_without_their_merge() {
    let names = 16_384;
    let first = (0..names).map(|i| ("s".to_owned(), "p".to_owned(), format!("a{i}")));
    let partners = (0..64).map(|j| ("s".to_owned(), "q".to_owned(), format!("b{j}")));
    let others = (0..40_000).map(|i| (format!("z{i}"), "q".to_owned(), "b".to_owned()));
    let engine = default_store(first.chain(partners).chain(others));
    let mut tx = engine.transaction();
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let link = tx.intern(same_as.as_ref().into());
    let own = tx.intern(node("a0").as_ref().into());
    for i in 1..names {
        let alias = tx.intern(node(&format!("a{i}")).as_ref().into());
        assert!(tx.insert_inferred(nrese_engine::EncodedTriple::new(alias, link, own)));
    }
    tx.commit().unwrap();
    engine.compact();
    let snapshot = engine.snapshot().with_equality(Some(link));
    let text = "SELECT * WHERE { ?s <urn:p> ?a . ?s <urn:q> ?b } LIMIT 10";
    assert_eq!(found_within(&snapshot, text, 3_500_000, false), Ok(10));
}

/// Spec: a query that has room for its evaluation answers, whatever room the key of its part in
/// the result cache would take beside it: the request doesn't hold that key. Its pattern holds a
/// literal of 200,000 bytes, and the scan takes 65,536 bytes for a chunk of its rows. So also as
/// the first read of a transaction's pending state, which has a cache of its own.
#[test]
fn the_key_of_a_part_takes_no_room_from_its_evaluation() {
    const LONG: usize = 200_000;
    let engine = default_store((0..10).map(|i| (format!("s{i}"), "p".to_owned(), format!("o{i}"))));
    let snapshot = engine.snapshot();
    let filter = format!("?s <urn:p> ?o FILTER(?o != \"{}\")", "x".repeat(LONG));
    let mut refused = Vec::new();
    for form in [
        format!("ASK {{ {filter} }}"),
        format!("SELECT * {{ {filter} }} LIMIT 1"),
    ] {
        let query = SparqlParser::new().parse_query(&form).unwrap();
        for (at, spare) in (0..64).step_by(8).chain((0..64).step_by(8)).enumerate() {
            // Each second time over, a version nobody has read yet.
            let pending = (at >= 8).then(|| {
                let mut tx = engine.transaction();
                let (s, p, o) = (node(&format!("t{at}")), node("p"), node("o"));
                tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
                tx.pending_snapshot()
            });
            let snapshot = pending.as_ref().unwrap_or(&snapshot);
            let limit = own_bytes(snapshot) + 2 * LONG + (spare << 10);
            let mut options = QueryOptions {
                result_cache: Some(Arc::new(crate::ResultCache::new(1 << 26))),
                ..QueryOptions::default()
            };
            options.resources.memory = Envelope::new(Some(limit), None);
            if let Err(error) = crate::evaluate_query(snapshot, &query, &options) {
                let state = if at < 8 { "published" } else { "pending" };
                refused.push(format!(
                    "{}, {state}, {spare} KiB spare: {error}",
                    &form[..6]
                ));
            }
            assert!(!options.resources.memory.refused(), "{spare} KiB spare");
        }
    }
    assert!(refused.is_empty(), "{refused:#?}");
}

/// Spec: a cross product below a GROUP BY is grouped in chunks, within memory that has no room for
/// the product. Two runs of BINDs that each compare a pre-bound variable's value share no variable
/// by that, whether they label a blank node or not: 300 groups of 300, by chunks of 1,000 rows.
#[test]
fn runs_that_compare_a_value_share_nothing_below_a_group_by() {
    const NODES: usize = 300;
    let loops = |i: usize| (format!("s{i}"), "p".to_owned(), format!("s{i}"));
    let engine = default_store((0..NODES).map(loops));
    engine.compact();
    let snapshot = engine.snapshot();
    for bind in ["IF(isBlank(BNODE('k')), 1, 0)", "1"] {
        let side = |v: &str| format!("{{ ?{v} <urn:p> ?{v} BIND({bind} AS ?x) }}");
        let text = format!(
            "SELECT ?i (COUNT(DISTINCT *) AS ?n) WHERE {{ {} {} }} GROUP BY ?i",
            side("i"),
            side("j")
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let one = (
            Variable::new_unchecked("x"),
            Term::from(nrese_rdf::Literal::from(1)),
        );
        let mut options = QueryOptions {
            pre_bound: Some(Arc::new(HashMap::from([one]))),
            cross_chunk_rows: Some(1_000),
            ..QueryOptions::default()
        };
        options.resources.memory = Envelope::new(Some(own_bytes(&snapshot) + (1 << 20)), None);
        let crate::QueryResults::Solutions(solutions) =
            crate::evaluate_query(&snapshot, &query, &options).expect("room for the chunks")
        else {
            panic!("a SELECT")
        };
        let counts: Vec<String> = solutions
            .map(|s| s.unwrap().get("n").unwrap().to_string())
            .collect();
        let all = Term::from(nrese_rdf::Literal::from(NODES as i64)).to_string();
        assert_eq!(counts, vec![all; NODES], "{text}");
    }
}

/// Spec (SEP-0006): LATERAL evaluates its right side for each solution of its left, so for none not
/// at all. In an EXISTS inside a run that compares a value put in, a run of its own compares one that
/// never fits, for the same variable or another: the product behind it, which the memory has no room
/// for, is not made.
#[test]
fn a_run_inside_a_run_compares_its_own_value() {
    const NODES: usize = 300;
    let loops = |i: usize| (format!("s{i}"), "p".to_owned(), format!("s{i}"));
    let engine = default_store((0..NODES).map(loops));
    engine.compact();
    let snapshot = engine.snapshot();
    for inner in ["x", "z"] {
        let text = format!(
            "SELECT ?v ?ok WHERE {{ VALUES ?v {{ 0 1 }} BIND(?v AS ?x) BIND(BNODE('k') AS ?a) \
             BIND(EXISTS {{ BIND(0 AS ?{inner}) BIND(BNODE('k') AS ?b) \
             LATERAL {{ ?i <urn:p> ?i . ?j <urn:p> ?j }} }} AS ?ok) }}"
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let one = |name: &str| {
            let one = Term::from(nrese_rdf::Literal::from(1));
            (Variable::new_unchecked(name), one)
        };
        let mut options = QueryOptions {
            pre_bound: Some(Arc::new(HashMap::from([one("x"), one("z")]))),
            ..QueryOptions::default()
        };
        options.resources.memory = Envelope::new(Some(own_bytes(&snapshot) + (1 << 20)), None);
        let crate::QueryResults::Solutions(solutions) =
            crate::evaluate_query(&snapshot, &query, &options).expect("no product is made")
        else {
            panic!("a SELECT")
        };
        let rows: Vec<[String; 2]> = solutions
            .map(|s| s.unwrap())
            .map(|s| ["v", "ok"].map(|name| s.get(name).unwrap().to_string()))
            .collect();
        let expected = [nrese_rdf::Literal::from(1), nrese_rdf::Literal::from(false)];
        assert_eq!(rows, [expected.map(|value| value.to_string())], "{text}");
    }
}

/// Spec: an ASK's pattern is copied where values are put in, and the copy, held while it is
/// evaluated, is charged; without values nothing is copied, nor charged. Here the pattern holds a
/// literal of 64 KiB.
#[test]
fn an_ask_with_values_put_in_is_charged_for_its_copy() {
    const LONG: usize = 1 << 16;
    let engine = default_store([("s".to_owned(), "p".to_owned(), "o".to_owned())]);
    let snapshot = engine.snapshot();
    let text = format!(
        "ASK {{ ?this <urn:p> ?v FILTER(?v != \"{}\") }}",
        "x".repeat(LONG)
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let charged = |pre_bound| {
        let options = QueryOptions {
            pre_bound,
            ..QueryOptions::default()
        };
        let ctx = Context::new(&snapshot, &options, None, None);
        let before = ctx.budget.used();
        let prepared = native_pattern(&query, &options, &ctx, false).unwrap();
        let after = ctx.budget.used();
        drop(prepared);
        after - before
    };
    assert_eq!(charged(None), 0, "the query's own pattern");
    let this = (Variable::new_unchecked("this"), Term::from(node("s")));
    let with_value = charged(Some(Arc::new(HashMap::from([this]))));
    assert!(with_value >= LONG, "{with_value} bytes for the copy");
}

/// Spec: one solution answers an ASK, and the evaluation stops at it: within memory that has no
/// room for all solutions it answers, evaluated or written, without a result cache and with one,
/// which then holds no more than that solution: the same pattern's SELECT still gives them all.
#[test]
fn an_ask_answers_without_room_for_all_solutions() {
    const SUBJECTS: usize = 5_000;
    let first = (0..SUBJECTS).map(|i| (format!("s{i}"), "p".to_owned(), format!("a{i}")));
    let partners = (0..SUBJECTS)
        .flat_map(|i| (0..20).map(move |j| (format!("s{i}"), "q".to_owned(), format!("b{j}"))));
    let engine = default_store(first.chain(partners));
    engine.compact();
    let snapshot = engine.snapshot();
    let limit = own_bytes(&snapshot) + (3 << 19);
    for body in [
        "?s <urn:p> ?a . ?s <urn:q> ?b",
        "?s <urn:p> ?a OPTIONAL { ?s <urn:q> ?b }",
        "?s <urn:q> ?b BIND(CONCAT(STR(?s), STR(?b)) AS ?t)",
        "{ ?s <urn:q> ?b BIND(STR(?s) AS ?t) } UNION { ?s <urn:q> ?b BIND(STR(?b) AS ?t) }",
    ] {
        let query = |form: &str| {
            let text = format!("{form} {{ {body} }}");
            SparqlParser::new().parse_query(&text).unwrap()
        };
        let (ask, select) = (query("ASK"), query("SELECT *"));
        let cache = crate::ResultCache::new(1 << 26).admitting_all();
        for cache in [None, Some(Arc::new(cache))] {
            let mut options = QueryOptions {
                result_cache: cache,
                ..QueryOptions::default()
            };
            options.resources.memory = Envelope::new(Some(limit), None);
            assert!(
                crate::evaluate_query(&snapshot, &select, &options).is_err(),
                "no room for all: {body}"
            );
            let answer = crate::evaluate_query(&snapshot, &ask, &options);
            assert!(
                matches!(answer, Ok(crate::QueryResults::Boolean(true))),
                "evaluated: {body}: {:?}",
                answer.err()
            );
            let mut out = Vec::new();
            let json = crate::ResultsFormat::Json;
            let written = crate::write_results(&snapshot, &ask, &options, json, None, &mut out);
            assert!(matches!(written, Some(Ok(()))), "written: {body}");
            assert!(String::from_utf8_lossy(&out).contains("true"), "{body}");
            options.resources.memory = Envelope::new(None, None);
            let crate::QueryResults::Solutions(all) =
                crate::evaluate_query(&snapshot, &select, &options).expect("room")
            else {
                panic!("a SELECT")
            };
            assert!(all.count() >= 20 * SUBJECTS, "all solutions: {body}");
        }
    }
}

/// Spec (D16-579): the same LIMIT's morsels hold no more than they are charged at any moment
/// ([`measure_within`]), so the query's budget never reads below the memory it holds. Its
/// joins meet only three rows, under the limit, so every first-pattern row goes through a
/// morsel; run at two sizes, the most held beyond its charge may not grow by a byte a
/// first-pattern row adds.
#[test]
fn a_limit_over_several_patterns_holds_nothing_uncharged_per_row() {
    use nrese_sparql_syntax::Query;
    if !alone() {
        return;
    }
    let text = "SELECT * WHERE { ?s <urn:p> ?o . ?o <urn:q> ?x } LIMIT 10";
    let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
        panic!("a SELECT")
    };
    let held = |n: usize| {
        // `s<i> p o<i>`, and `y<i> q x<i>`, but `o<i> q x<i>` for three of them.
        let engine = default_store((0..n).flat_map(|i| {
            let linked = if i < 3 {
                format!("o{i}")
            } else {
                format!("y{i}")
            };
            [
                (format!("s{i}"), "p".to_owned(), format!("o{i}")),
                (linked, "q".to_owned(), format!("x{i}")),
            ]
        }));
        let snapshot = engine.snapshot();
        let options = QueryOptions::default();
        let ctx = Context::new(&snapshot, &options, None, None);
        let (rows, excess) = measure_within(&options.resources.memory, || {
            ctx.eval(&pattern).ok().map(|answer| {
                let rows = answer.table.len();
                ctx.consumed(answer);
                rows
            })
        });
        assert_eq!(rows, Some(3), "at {n} rows: the joins meet three rows");
        excess
    };
    let (rows, more) = (10_000, 40_000);
    let (few, many) = (held(rows), held(more));
    assert!(
        many.saturating_sub(few) < more - rows,
        "held {few} bytes beyond its charge at {rows} first-pattern rows, {many} at {more}: \
         {} bytes a row more than the budget reads",
        many.saturating_sub(few) / (more - rows)
    );
}

/// Spec (D16-579): the same LIMIT under a limit that refuses its first morsel's charge answers
/// that refusal, and leaves the query's budget where it started: the first table and the parts
/// made so far are released. Answered, it leaves the budget where it started too. Limits are
/// tried from nothing beyond the reader's state up, so one falls where the first table fits
/// and its first morsel doesn't. (A refusal elsewhere, inside an operator, ends the query with
/// that operator's own exit, and the query's budget gives the rest back when it drops.)
#[test]
fn a_limit_over_several_patterns_refused_at_a_morsel_leaves_nothing_charged() {
    use nrese_sparql_syntax::Query;
    const ROWS: usize = 4 * MIN_MORSEL;
    let engine = default_store((0..ROWS).flat_map(|i| {
        [
            (format!("s{i}"), "p".to_owned(), format!("o{i}")),
            (format!("s{i}"), "q".to_owned(), format!("x{i}")),
        ]
    }));
    let snapshot = engine.snapshot();
    let text = "SELECT * WHERE { ?s <urn:p> ?o . ?s <urn:q> ?x } LIMIT 10";
    let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
        panic!("a SELECT")
    };
    // The first morsel: `MIN_MORSEL` rows of the first pattern, each of its columns charged alone.
    let morsel = MIN_MORSEL * 8;
    let own = own_bytes(&snapshot);
    let (mut refused, mut at_morsel, mut failures) = (Vec::new(), 0, Vec::new());
    // From nothing beyond the reader's state to room for every table eight times over.
    for limit in (own..own + 8 * ROWS * 2 * 8).step_by(1024) {
        let mut options = QueryOptions::default();
        options.resources.memory = Envelope::new(Some(limit), None);
        let ctx = Context::new(&snapshot, &options, None, None);
        let before = ctx.budget.used();
        let checked = match ctx.eval(&pattern).map_err(QueryEvaluationError::from) {
            Ok(answer) => {
                ctx.consumed(answer);
                true
            }
            Err(QueryEvaluationError::MemoryLimit(exceeded)) => {
                refused.push(exceeded.requested);
                at_morsel += usize::from(exceeded.requested == morsel);
                exceeded.requested == morsel
            }
            Err(other) => {
                failures.push(format!("at {limit} bytes: {other:?}, not a refusal"));
                false
            }
        };
        let held = ctx.budget.used() as i64 - before as i64;
        if checked && held != 0 {
            failures.push(format!(
                "at {limit} bytes the budget holds {held} bytes after"
            ));
        }
    }
    refused.sort_unstable();
    refused.dedup();
    assert!(
        at_morsel > 0,
        "no limit refused the first morsel's {morsel} bytes; refused: {refused:?}"
    );
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

/// Spec: LIMIT 0 over several patterns, the first with more rows than one morsel, answers no
/// rows with the query's variables, as a client asking for a query's variables sends it.
/// (With no morsel joined there were no parts to take the variables from: a panic.)
#[test]
fn a_limit_of_zero_over_several_patterns_answers_no_rows() {
    use nrese_sparql_syntax::Query;
    let engine = default_store((0..2 * MIN_MORSEL).flat_map(|i| {
        [
            (format!("s{i}"), "p".to_owned(), format!("o{i}")),
            (format!("s{i}"), "q".to_owned(), format!("x{i}")),
        ]
    }));
    let snapshot = engine.snapshot();
    let text = "SELECT * WHERE { ?s <urn:p> ?o . ?s <urn:q> ?x } LIMIT 0";
    let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
        panic!("a SELECT")
    };
    let options = QueryOptions::default();
    let ctx = Context::new(&snapshot, &options, None, None);
    let answer = ctx.eval(&pattern).ok().expect("room");
    let mut vars: Vec<&str> = answer.vars.iter().map(Variable::as_str).collect();
    vars.sort_unstable();
    assert_eq!(vars, ["o", "s", "x"], "the query's variables");
    assert_eq!(answer.table.len(), 0);
    ctx.consumed(answer);
}

/// Spec (SEP-0006; the drawing package's review, C): a LATERAL whose right side draws runs
/// once per left row, and keeps nothing per row beyond what it charges: what it holds
/// uncharged is the same for 500 and 8,000 left rows. With no room for its row column it is
/// refused before any right side runs. The right side draws and keeps no row, so the final
/// join is empty: a join's output, made before it is charged, is no part of what is measured.
#[test]
fn a_drawing_lateral_holds_nothing_per_row_beyond_its_charge() {
    if !alone() {
        return;
    }
    let engine = store([]);
    let snapshot = engine.snapshot();
    let text = "SELECT * WHERE { FILTER(RAND() < 0) }";
    let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
        panic!("a SELECT")
    };
    let right = match pattern {
        GraphPattern::Project { inner, .. } => *inner,
        other => other,
    };
    let run = |rows: usize, memory: Envelope| {
        let options = QueryOptions {
            resources: crate::Resources {
                memory: memory.clone(),
                ..crate::Resources::default()
            },
            ..QueryOptions::default()
        };
        let ctx = Context::new(&snapshot, &options, None, None);
        let left = ctx
            .produced(Solutions {
                vars: vec![Variable::new_unchecked("i")],
                table: IdTable::from_columns(vec![(0..rows as u64).collect()]),
                ordered: false,
            })
            .ok()
            .expect("room for the left rows");
        let (answer, excess) = measure_within(&memory, || ctx.lateral(left, &right));
        let answer = answer.map(|joined| {
            let rows = joined.table.len();
            ctx.consumed(joined);
            rows
        });
        (answer, excess)
    };
    let excess = |rows: usize| {
        let (answer, excess) = run(rows, Envelope::unlimited());
        assert_eq!(answer.ok(), Some(0), "no right row is kept");
        excess
    };
    let (small, large) = (excess(500), excess(8_000));
    eprintln!("uncharged at most: {small} bytes at 500 left rows, {large} at 8,000");
    assert!(
        large <= small + 16 * 1024,
        "uncharged bytes grow with the left rows: {small} at 500, {large} at 8,000"
    );
    // Room for the context and the left rows, not for their row column.
    let rows = 8_000;
    let room = own_bytes(&snapshot) + rows * 8 + rows * 4;
    let (answer, _) = run(rows, Envelope::new(Some(room), None));
    assert!(
        matches!(
            answer,
            Err(NativeError::Evaluation(QueryEvaluationError::MemoryLimit(
                _
            )))
        ),
        "refused before any right side runs"
    );
}

/// Spec: rows are numbered up to the row index's largest: one row more isn't sorted, so its
/// `EXISTS` or `MINUS` is evaluated instead of looked up.
#[cfg(target_pointer_width = "64")]
#[test]
fn more_rows_than_row_numbers_are_not_looked_up() {
    let most = u32::MAX as usize;
    assert!(exists::sortable(0) && exists::sortable(most));
    assert!(!exists::sortable(most + 1));
}

/// Spec: under any budget a `MINUS` or an `EXISTS` that looks its rows' values up gives its
/// whole answer or refuses for memory, and holds nothing after either.
#[test]
fn looks_answer_whole_or_refuse_for_memory() {
    let engine = store([]);
    let mut tx = engine.transaction();
    for i in 0..2000 {
        let quad = Quad::new(
            node(&format!("s{i}")),
            node("p"),
            node("o"),
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let values: String = (0..20).map(|i| format!("<urn:s{}> ", i * 200)).collect();
    for (form, rows) in [("MINUS", 10), ("FILTER EXISTS", 10)] {
        let text = format!("SELECT ?x {{ VALUES ?x {{ {values} }} {form} {{ ?x <urn:p> ?o }} }}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let (mut refused, mut answered) = (0, 0);
        for bytes in (0..16_384).step_by(64) {
            let shared = SharedBudget::new(1 << 20);
            let mut options = QueryOptions::default();
            options.resources.memory = Envelope::new(Some(bytes), Some(shared.clone()));
            match typed_results::evaluate(snapshot.clone(), &query, &options) {
                Ok(typed_results::TypedResults::Solutions(table)) => {
                    assert_eq!(table.len(), rows, "{bytes} bytes: {text}");
                    answered += 1;
                }
                Ok(_) => panic!("a SELECT: {text}"),
                Err(QueryEvaluationError::MemoryLimit(_)) => refused += 1,
                Err(other) => panic!("{bytes} bytes: {other}: {text}"),
            }
            assert_eq!(shared.used(), 0, "{bytes} bytes: {text}");
        }
        assert!(
            refused > 0 && answered > 0,
            "{refused} refused, {answered} answered: {text}"
        );
    }
}
