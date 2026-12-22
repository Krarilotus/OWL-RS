//! Long and deep queries on the server's stack (ADR-0012): parsed, planned, explained and
//! evaluated with the result cache on a thread of 2 MiB (tokio's threads, which run the
//! server's queries), each query answers or is refused with the nesting error; none aborts
//! the process. Sequences (UNION, joined groups, `&&`, `||`, path sequences and
//! alternatives, BIND runs, SELECT lists) are n-ary or balanced, so thousands of them
//! answer; what nests (OPTIONAL, MINUS, LATERAL and a BIND after a triple each wrapping the
//! group before them, groups, subqueries, EXISTS, GRAPH, arithmetic) answers up to the
//! nesting limit and is refused past it.
//!
//! Large basic graph patterns plan and answer, and are refused once cancelled; that their
//! planning observes the query's cancellation midway is counted in planning steps
//! (`native::plan`'s tests).

use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, NamedNode, Quad};
use nrese_sparql::{
    CancellationToken, QueryEvaluationError, QueryOptions, QueryResults, Resources, ResultCache,
    UpdateOptions, apply_update, evaluate_query, explain_query, plan_query,
};
use nrese_sparql_syntax::{DEFAULT_MAX_NESTING, Query, SparqlParser};

/// The stack the server's queries run on (tokio's blocking threads).
const STACK: usize = 2 << 20;

/// Shapes whose length is not depth.
const LONG: [&str; 10] = [
    "union",
    "groups",
    "and",
    "or",
    "sequence",
    "alternative",
    "values",
    "bind",
    "select",
    "filters-search",
];

/// Shapes whose length is depth.
const NESTED: [&str; 12] = [
    "bind-triples",
    "optional",
    "minus",
    "lateral",
    "groups-nested",
    "optional-nested",
    "union-nested",
    "exists-nested",
    "graph-nested",
    "subquery-nested",
    "parentheses",
    "sum",
];

fn p(i: usize) -> String {
    format!("<http://e/p{}>", i % 7)
}

/// A query of `shape`, `n` long or deep.
fn query(shape: &str, n: usize) -> String {
    let repeat = |f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
    let joined = |f: &dyn Fn(usize) -> String, by: &str| (0..n).map(f).collect::<Vec<_>>().join(by);
    match shape {
        "union" => format!(
            "SELECT * WHERE {{ {} }}",
            joined(&|i| format!("{{ ?s {} ?o }}", p(i)), " UNION ")
        ),
        "groups" => format!(
            "SELECT ?s WHERE {{ {} }} LIMIT 1",
            repeat(&|i| format!("{{ ?s {} ?o{i} FILTER(?s != <http://e/x{i}>) }} ", p(i)))
        ),
        "and" => format!(
            "SELECT * WHERE {{ ?s ?q ?o FILTER({}) }}",
            joined(&|i| format!("?o != {i}"), " && ")
        ),
        "or" => format!(
            "SELECT * WHERE {{ ?s ?q ?o FILTER({}) }}",
            joined(&|i| format!("?o = {i}"), " || ")
        ),
        // Optional, so that it stays a path: a sequence alone is spelled out as a chain of
        // triple patterns, which is long but not deep.
        "sequence" => format!("SELECT * WHERE {{ ?s ({})? ?o }}", joined(&p, "/")),
        "alternative" => format!("SELECT * WHERE {{ ?s {} ?o }}", joined(&p, "|")),
        "values" => format!(
            "SELECT * WHERE {{ ?s ?q ?o VALUES ?q {{ {} }} }}",
            joined(&p, " ")
        ),
        "bind" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!("BIND({i} AS ?b{i}) "))
        ),
        "select" => format!(
            "SELECT ?s {} WHERE {{ ?s ?q ?o }}",
            repeat(&|i| format!("(?o AS ?o{i}) "))
        ),
        "bind-triples" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!("BIND({i} AS ?b{i}) ?s {} ?o{i} . ", p(i)))
        ),
        "optional" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!("OPTIONAL {{ ?s {} ?o{i} }} ", p(i)))
        ),
        "minus" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!("MINUS {{ ?s {} ?x{i} }} ", p(i)))
        ),
        "lateral" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!(
                "LATERAL {{ SELECT ?s ?l{i} WHERE {{ ?s {} ?l{i} }} LIMIT 1 }} ",
                p(i)
            ))
        ),
        "groups-nested" => format!(
            "SELECT * WHERE {} ?s ?q ?o {}",
            "{ ".repeat(n),
            "} ".repeat(n)
        ),
        "optional-nested" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            "OPTIONAL { ?s ?q ?o ".repeat(n) + &"} ".repeat(n)
        ),
        // Each nested group begins with a BIND, so the OPTIONAL in it follows a BIND.
        "optional-bind-nested" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {}{} }}",
            repeat(&|i| format!("OPTIONAL {{ BIND({i} AS ?b{i}) ?s ?q ?o ")),
            "} ".repeat(n)
        ),
        "union-nested" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            "{ ?s ?q ?o } UNION { ?s ?q ?o ".repeat(n) + &"} ".repeat(n)
        ),
        "exists-nested" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            "FILTER EXISTS { ?s ?q ?o ".repeat(n) + &"} ".repeat(n)
        ),
        "graph-nested" => format!(
            "SELECT * WHERE {{ {} ?s ?q ?o {} }}",
            "GRAPH ?g { ".repeat(n),
            "} ".repeat(n)
        ),
        "subquery-nested" => format!(
            "SELECT * WHERE {{ {} ?s ?q ?o {} }}",
            "{ SELECT * WHERE { ".repeat(n),
            "} } ".repeat(n)
        ),
        "parentheses" => format!(
            "SELECT * WHERE {{ ?s ?q ?o FILTER({}?o{}) }}",
            "(".repeat(n),
            ")".repeat(n)
        ),
        // A path spelled out as a chain of triple patterns through fresh blank nodes.
        "chain" => format!("SELECT * WHERE {{ ?s {} ?o }}", joined(&p, "/")),
        "star" => format!(
            "SELECT * WHERE {{ {} }}",
            repeat(&|i| format!("?s {} ?o{i} . ", p(i)))
        ),
        // Patterns with one variable each, on the same one: their common values counted.
        "checks" => format!(
            "SELECT * WHERE {{ {} }}",
            repeat(&|i| format!("?s {} <http://e/s{}> . ", p(i), i % 5))
        ),
        "triple-terms" => format!(
            "SELECT * WHERE {{ ?s ?q ?o . {} }}",
            repeat(&|i| format!("?s {} <<( ?a{i} {} ?o )>> . ", p(i), p(i + 1)))
        ),
        "sum" => format!(
            "SELECT * WHERE {{ ?s ?q ?o BIND(1{} AS ?sum) }}",
            " + 1".repeat(n)
        ),
        // Filters outside a subquery with a vector search, which all stay on top of its group.
        "filters-search" => format!(
            "SELECT * WHERE {{ {{ SELECT ?s ?o WHERE {{ ?s ?q ?o SERVICE <urn:nrese:vector:search> {{ ?o <urn:nrese:vector:near> \"[1]\" }} }} }} {} }}",
            repeat(&|i| format!("FILTER(?s != <http://e/x{i}>) "))
        ),
        // Sibling SERVICE clauses beside a pattern, in one group.
        "services" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            "SERVICE SILENT <http://e/remote> { ?s ?q ?o } ".repeat(n)
        ),
        other => panic!("no shape {other}"),
    }
}

/// Five subjects, each with an edge of each of seven predicates.
fn engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let node = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
    for s in 0..5 {
        for i in 0..7 {
            tx.insert(
                Quad::new(
                    node(format!("s{s}")),
                    node(format!("p{i}")),
                    node(format!("s{}", (s + i) % 5)),
                    GraphName::DefaultGraph,
                )
                .as_ref(),
            );
        }
    }
    tx.commit().unwrap();
    engine
}

/// `f` on a thread of `stack` bytes. A stack overflow aborts the process.
fn on_stack<T: Send>(stack: usize, f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn_scoped(scope, f)
            .expect("a thread")
            .join()
            .expect("no panic")
    })
}

/// What `text` came to through `parser`, the planner, EXPLAIN and evaluation with the
/// result cache: `Ok` the rows it answered, `Err` the syntax error that refused it.
fn run(engine: &Engine, parser: &SparqlParser, text: &str) -> Result<usize, String> {
    let query = parser.parse_query(text).map_err(|e| e.to_string())?;
    Ok(rows(engine, &query))
}

/// The rows `query` answers, through the planner, EXPLAIN and evaluation with the result
/// cache.
fn rows(engine: &Engine, query: &nrese_sparql_syntax::Query) -> usize {
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        result_cache: Some(Arc::new(ResultCache::new(1 << 20))),
        ..QueryOptions::default()
    };
    plan_query(&snapshot, query, &options).expect("planned");
    explain_query(&snapshot, query, &options).expect("explained");
    match evaluate_query(&snapshot, query, &options).expect("evaluated") {
        QueryResults::Solutions(solutions) => {
            let mut rows = 0;
            for solution in solutions {
                solution.expect("a row");
                rows += 1;
            }
            rows
        }
        _ => 0,
    }
}

/// The largest `n` that `accepts`, which holds up to a bound and not past it (0 if it
/// doesn't hold for 1): the deepest query of a shape a parser accepts.
pub(crate) fn largest(accepts: impl Fn(usize) -> bool) -> usize {
    let (mut accepted, mut refused) = (0, 1);
    while accepts(refused) {
        (accepted, refused) = (refused, refused * 2);
    }
    while refused - accepted > 1 {
        let middle = (accepted + refused) / 2;
        match accepts(middle) {
            true => accepted = middle,
            false => refused = middle,
        }
    }
    accepted
}

/// The deepest `shape` the parser accepts (the limit, as near as the shape's steps allow).
fn deepest(shape: &str) -> usize {
    let parser = SparqlParser::new();
    largest(|n| parser.parse_query(&query(shape, n)).is_ok())
}

#[test]
fn long_queries_answer_and_deep_ones_up_to_the_limit() {
    let engine = engine();
    let parser = SparqlParser::new();
    for shape in LONG {
        let answered = on_stack(STACK, || run(&engine, &parser, &query(shape, 5_000)));
        assert!(answered.is_ok(), "{shape} of 5,000: {answered:?}");
    }
    assert_eq!(
        on_stack(STACK, || run(&engine, &parser, &query("union", 5_000))),
        Ok(5_000 * 5),
        "each arm's five rows"
    );
    for shape in NESTED {
        let n = deepest(shape);
        assert!(n >= 8, "{shape}: only {n} deep accepted");
        let at_limit = on_stack(STACK, || run(&engine, &parser, &query(shape, n)));
        assert!(at_limit.is_ok(), "{shape} of {n}: {at_limit:?}");
        let past = on_stack(STACK, || run(&engine, &parser, &query(shape, 5_000)));
        assert!(
            past.as_ref()
                .is_err_and(|e| e.contains("nested deeper than")),
            "{shape} of 5,000: {past:?}"
        );
    }
}

/// Spec (ADR-0012): what nests answers up to the nesting limit on the server's stack and is
/// refused past it, and the process doesn't abort. Here the nesting is OPTIONALs whose
/// groups each begin with a BIND, so that each level's OPTIONAL is read after a BIND.
#[test]
fn optionals_in_groups_beginning_with_a_bind_nest_to_the_limit() {
    let engine = engine();
    let parser = SparqlParser::new();
    let shape = "optional-bind-nested";
    let n = deepest(shape);
    assert!(n >= 8, "only {n} deep accepted");
    let at_limit = on_stack(STACK, || run(&engine, &parser, &query(shape, n)));
    assert!(at_limit.is_ok(), "{n} deep: {at_limit:?}");
    let past = on_stack(STACK, || run(&engine, &parser, &query(shape, 5_000)));
    assert!(
        past.as_ref()
            .is_err_and(|e| e.contains("nested deeper than")),
        "5,000 deep: {past:?}"
    );
}

#[test]
fn an_update_of_a_long_union_applies() {
    let engine = engine();
    let text = format!(
        "INSERT {{ ?s <http://e/seen> true }} WHERE {{ {} }}",
        (0..5_000)
            .map(|i| format!("{{ ?s {} ?o }}", p(i)))
            .collect::<Vec<_>>()
            .join(" UNION ")
    );
    on_stack(STACK, || {
        let update = SparqlParser::new().parse_update(&text).expect("parsed");
        let mut tx = engine.transaction();
        apply_update(&mut tx, &update, &UpdateOptions::default()).expect("applied");
        tx.commit().expect("committed");
    });
    assert_eq!(
        run(
            &engine,
            &SparqlParser::new(),
            "SELECT * WHERE { ?s <http://e/seen> true }"
        ),
        Ok(5)
    );
}

/// A small thread's stack: a quarter of the server's, below what a deep pass would need.
const SMALL: usize = 512 << 10;

/// Spec: a SERVICE that isn't called (federation is off here) is, under SILENT, one
/// solution without bindings (SPARQL 1.1 Federated Query §4), so beside a pattern it leaves
/// the pattern's rows. Sibling SERVICE clauses in one group are a sequence, not nesting: two
/// and 2,000 of them answer the pattern's 35 rows on a small stack.
#[test]
fn sibling_service_clauses_join_in_constant_stack() {
    let engine = engine();
    let parser = SparqlParser::new();
    for n in [2, 2_000] {
        let answered = on_stack(SMALL, || run(&engine, &parser, &query("services", n)));
        assert_eq!(answered, Ok(35), "{n} sibling SERVICE clauses");
    }
}

/// A grouped query on each subject: `n` SELECT aliases, each the one before plus one, the
/// first the length of the subject's IRI.
fn chained_select(n: usize) -> String {
    let aliases: String = (1..n)
        .map(|i| format!(" (?a{} + 1 AS ?a{i})", i - 1))
        .collect();
    format!("SELECT ?s (STRLEN(STR(?s)) AS ?a0){aliases} WHERE {{ ?s ?q ?o }} GROUP BY ?s")
}

/// [`chained_select`] with `HAVING (having)`.
fn chained_aliases(n: usize, having: &str) -> String {
    format!("{} HAVING ({having})", chained_select(n))
}

/// Spec: a HAVING may name a SELECT alias, and reads it as the alias's expression written
/// out (`compat`, as Jena and QLever read it), each alias in it written out in turn. Each
/// alias is the one before plus one, so written out each nests one level deeper than the one
/// before, and the last nests deepest. The longest chain whose end a HAVING reads, written
/// out, within the parser's limit (`DEFAULT_MAX_NESTING`, the written-out text's own depth),
/// is read: on the server's stack a HAVING asking its end for just less than its value keeps
/// every group, and one asking for more keeps none; one alias more is refused, with a
/// refusal that says the aliases make it so, though the parser reads the text. A HAVING on
/// the first alias beside many of them keeps every group. (Read as standard, an alias is
/// unbound in HAVING and no group passes.)
#[test]
fn having_on_chained_aliases_answers_up_to_the_limit() {
    let engine = engine();
    let read = |n: usize, above: usize| {
        let text = chained_aliases(n, &format!("?a{} > {above}", n - 1));
        nrese_sparql::compat::parse_query(&text, None).map_err(|e| e.to_string())
    };
    let far = 4 * DEFAULT_MAX_NESTING;
    assert!(read(far, 0).is_err(), "{far} aliases read");
    // The boundary from the query written out, not from the rewrite: the HAVING on the end
    // of `n` aliases with each alias written out as the expression it names, read by a
    // parser without the limit, nests as deep as the algebra the rewrite builds.
    let written_depth = |n: usize| {
        let mut end = "STRLEN(STR(?s))".to_owned();
        for _ in 1..n {
            end = format!("({end} + 1)");
        }
        let text = format!("{} HAVING ({end} > 0)", chained_select(n));
        let parser = SparqlParser::new().with_max_nesting(usize::MAX);
        let Query::Select { pattern, .. } = parser.parse_query(&text).expect("written out") else {
            unreachable!("a SELECT")
        };
        pattern.depth()
    };
    let n = largest(|n| written_depth(n) <= DEFAULT_MAX_NESTING);
    assert!(n > 100, "only {n} aliases within the limit written out");
    assert!(
        read(n, 0).is_ok(),
        "{n} aliases, at the limit written out, refused"
    );
    let answer = |above: usize| on_stack(STACK, || rows(&engine, &read(n, above).expect("read")));
    assert_eq!(answer(9 + n), 5);
    assert_eq!(answer(10 + n), 0);
    let past = chained_aliases(n + 1, &format!("?a{n} > 0"));
    SparqlParser::new()
        .parse_query(&past)
        .expect("the parser reads it");
    let refused = read(n + 1, 0).expect_err("refused");
    assert!(
        refused.contains("SELECT aliases this HAVING names")
            && refused.contains(&format!("nested deeper than {DEFAULT_MAX_NESTING} levels")),
        "{refused}"
    );
    let first = on_stack(SMALL, || {
        let text = chained_aliases(3_000, "?a0 > 10");
        rows(
            &engine,
            &nrese_sparql::compat::parse_query(&text, None).expect("read"),
        )
    });
    assert_eq!(first, 5);
}

/// Spec: a HAVING's conditions are a list, not nesting, whichever of them read a SELECT
/// alias. On a small stack, a condition on an alias beside many conditions that read none,
/// and many conditions on an alias, keep every group.
#[test]
fn a_having_s_conditions_answer_in_constant_stack_beside_an_alias() {
    let engine = engine();
    let answer = |text: String| {
        on_stack(SMALL, || {
            let query = nrese_sparql::compat::parse_query(&text, None).expect("parsed");
            rows(&engine, &query)
        })
    };
    let many = 20_000;
    let plain = " (true)".repeat(many);
    assert_eq!(
        answer(chained_aliases(2, &format!("?a1 > 0){plain} (true"))),
        5
    );
    let on_alias = " (?a1 > 0)".repeat(many);
    assert_eq!(
        answer(chained_aliases(2, &format!("true){on_alias} (true"))),
        5
    );
}

/// Spec: a HAVING may read the end of a chain of SELECT aliases, each naming the one
/// before it, that starts at a drawing call: it reads the call written out where it
/// stands. A chain of names is a list, not nesting: on a small stack, a HAVING on its end
/// keeps every group.
#[test]
fn having_on_a_chain_of_named_aliases_answers_in_constant_stack() {
    let engine = engine();
    let n = 5_000;
    let names: String = (1..n).map(|i| format!(" (?a{} AS ?a{i})", i - 1)).collect();
    let text = format!(
        "SELECT ?s (STRUUID() AS ?a0){names} WHERE {{ ?s ?q ?o }} GROUP BY ?s HAVING (STRLEN(?a{}) > 0)",
        n - 1
    );
    let answered = on_stack(SMALL, || {
        let query = nrese_sparql::compat::parse_query(&text, None).expect("parsed");
        rows(&engine, &query)
    });
    assert_eq!(answered, 5);
}

/// `n` grouped subqueries, each in the one before, each on the subjects with a HAVING on a
/// drawing alias, a plain one and the key; the innermost binds a sum of `terms` ones.
fn nested_havings(n: usize, terms: usize) -> String {
    let mut inner = format!("BIND({} AS ?sum)", vec!["1"; terms].join(" + "));
    for k in 0..n {
        inner = format!(
            "{{ SELECT ?s (BNODE() AS ?b{k}) (1 AS ?n{k}) WHERE {{ ?s ?q ?o {inner} }} GROUP BY ?s HAVING (?s != <http://e/x>) (isBlank(?b{k})) (?n{k} = 1) }}"
        );
    }
    format!("SELECT ?s WHERE {{ {inner} }}")
}

/// [`nested_havings`] with the subjects matched only in the innermost subquery, and the
/// outermost query grouped itself.
fn linear_havings(n: usize, terms: usize) -> String {
    let ones = vec!["1"; terms].join(" + ");
    havings_around(n, format!("?s ?q ?o BIND({ones} AS ?sum)"))
}

/// `n` grouped queries, each in the one before, the innermost on `inner`, each with a
/// HAVING on a drawing alias, a plain one and the key.
fn havings_around(n: usize, mut inner: String) -> String {
    for k in 0..n {
        if k > 0 {
            inner = format!("{{ {inner} }}");
        }
        inner = format!(
            "SELECT ?s (BNODE() AS ?b{k}) (1 AS ?n{k}) WHERE {{ {inner} }} GROUP BY ?s HAVING (?s != <http://e/x>) (isBlank(?b{k})) (?n{k} = 1)"
        );
    }
    inner
}

/// How many grouped queries [`exists_havings`] nests inside `EXISTS`: the rewrite writes a
/// copy of each such alias, with what is in it, where its HAVING reads it.
const EXISTS_HAVINGS: usize = 10;

/// A shape of nested HAVINGs, by how many and how many terms innermost.
type Shape = fn(usize, usize) -> String;

/// [`linear_havings`] around grouped queries on one subject, each with a HAVING on an
/// alias that doesn't draw: whether the one before, inside `EXISTS`, has a row; each with
/// a trailing `VALUES` of the subject. The innermost binds a sum of `terms` ones.
fn exists_havings(n: usize, terms: usize) -> String {
    let ones = vec!["1"; terms].join(" + ");
    let one = "BIND(<http://e/s0> AS ?s)";
    let mut inner = format!("SELECT ?s WHERE {{ {one} BIND({ones} AS ?sum) }}");
    for k in 0..EXISTS_HAVINGS {
        inner = format!(
            "SELECT ?s (EXISTS {{ {inner} }} AS ?e{k}) WHERE {{ {one} }} GROUP BY ?s HAVING (?e{k}) VALUES ?s {{ <http://e/s0> }}"
        );
    }
    havings_around(n, format!("{{ {inner} }}"))
}

/// Spec: a HAVING on SELECT aliases is read with each alias written out (`compat`), and a
/// query that nests so no deeper than the parser's limit is answered on the server's stack;
/// one term more is refused. Grouped queries nested as deep as that, with a sum up to the
/// limit innermost, answer each of their subjects: subqueries, each with a HAVING on a
/// drawing alias, a plain one and the key ([`nested_havings`]); the same with the subjects
/// matched only innermost ([`linear_havings`]); and those around HAVINGs on an alias that
/// holds the query before in `EXISTS`, beside a trailing `VALUES` ([`exists_havings`]),
/// where each such alias written out nests deeper than where it was named.
#[test]
fn nested_havings_on_aliases_answer_up_to_the_limit() {
    let engine = engine();
    let read =
        |text: String| nrese_sparql::compat::parse_query(&text, None).map_err(|e| e.to_string());
    let shapes: [(&str, Shape, usize); 3] = [
        ("nested", nested_havings, 5),
        ("linear", linear_havings, 5),
        ("exists", exists_havings, 1),
    ];
    for (name, shape, subjects) in shapes {
        let n = largest(|n| read(shape(n, 1)).is_ok());
        assert!(n > 1, "{name}: only {n} nested");
        let terms = largest(|terms| read(shape(n, terms)).is_ok());
        let read = |terms: usize| read(shape(n, terms));
        let (depth, answered) = on_stack(STACK, || {
            let query = read(terms).expect("read");
            let Query::Select { pattern, .. } = &query else {
                unreachable!("a SELECT")
            };
            (pattern.depth(), rows(&engine, &query))
        });
        println!("{name}: {n} nested, {terms} terms, read {depth} deep");
        assert!(depth <= DEFAULT_MAX_NESTING, "{name}: read {depth} deep");
        assert_eq!(answered, subjects, "{name}: read {depth} deep");
        let past = on_stack(STACK, || read(terms + 1).map(|_| ()));
        assert!(
            past.as_ref()
                .is_err_and(|e| e.contains("nested deeper than")),
            "{name}: one term more: {past:?}"
        );
    }
}

/// How long the large patterns below may take together before the test calls them hung: a
/// bound that contains a planner unable to finish, not a measurement.
const HANG: Duration = Duration::from_secs(120);

/// Large basic graph patterns (a path of 1,000 steps spelled out as triple patterns, stars
/// of 1,000 patterns, of 1,000 single-variable checks and of 250 triple terms) plan and
/// answer, and a query cancelled before it starts is refused. That planning stops at the
/// step its query is cancelled, which is what failed here on 12 October 2026, is counted
/// in steps, not by a clock: `native::plan`'s
/// `large_patterns_stop_planning_at_the_step_they_are_cancelled`.
#[test]
fn large_patterns_plan_and_answer_and_are_refused_once_cancelled() {
    let (done, finished) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        let engine = engine();
        let snapshot = engine.snapshot();
        for (shape, n) in [
            ("chain", 1_000),
            ("star", 1_000),
            ("checks", 1_000),
            ("triple-terms", 250),
        ] {
            let query = SparqlParser::new().parse_query(&query(shape, n)).unwrap();
            let token = CancellationToken::new();
            let options = QueryOptions {
                resources: Resources {
                    cancellation: Some(token.clone()),
                    ..Resources::default()
                },
                ..QueryOptions::default()
            };
            let outcome =
                plan_query(&snapshot, &query, &options).and_then(|_| {
                    match evaluate_query(&snapshot, &query, &options)? {
                        QueryResults::Solutions(solutions) => {
                            for solution in solutions {
                                solution?;
                            }
                            Ok(())
                        }
                        _ => Ok(()),
                    }
                });
            assert!(outcome.is_ok(), "{shape} of {n}: {outcome:?}");
            token.cancel();
            assert!(
                matches!(
                    plan_query(&snapshot, &query, &options),
                    Err(QueryEvaluationError::Cancelled)
                ),
                "{shape} of {n}: planned once cancelled"
            );
        }
        let _ = done.send(());
    });
    match finished.recv_timeout(HANG) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("still planning after {HANG:?}: hung"),
        _ => {
            if let Err(panic) = worker.join() {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

/// The probe's child: `NRESE_STACK_PROBE=shape,n,bytes` runs that query with no nesting
/// limit on a thread of that stack. It returns, or the overflow aborts it.
#[test]
#[ignore = "run by stack_per_level"]
fn stack_probe() {
    let Ok(spec) = std::env::var("NRESE_STACK_PROBE") else {
        return;
    };
    let [shape, n, bytes] = spec.split(',').collect::<Vec<_>>()[..] else {
        panic!("shape,n,bytes: {spec}");
    };
    let (n, bytes) = (n.parse().unwrap(), bytes.parse().unwrap());
    let engine = engine();
    let parser = SparqlParser::new().with_max_nesting(usize::MAX);
    on_stack(bytes, || run(&engine, &parser, &query(shape, n))).expect("answered");
}

/// The stack a query takes, by shape and length, and so the bytes a level of nesting
/// takes in the deepest pass: what the nesting limit is calibrated by (ADR-0012). Each
/// measurement is the smallest stack (to 1 KiB) that [`stack_probe`] answers on, in a
/// process of its own. Run in the profile to calibrate, e.g.
/// `cargo test --release -p nrese-sparql --test it depth_tests::stack_per_level -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement"]
fn stack_per_level() {
    let fits = |shape: &str, n: usize, bytes: usize| {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "depth_tests::stack_probe", "--ignored", "-q"])
            .env("NRESE_STACK_PROBE", format!("{shape},{n},{bytes}"))
            .output()
            .unwrap()
            .status
            .success()
    };
    let smallest = |shape: &str, n: usize| {
        let (mut low, mut high) = (16 << 10, 64 << 10);
        while !fits(shape, n, high) {
            (low, high) = (high, high * 2);
            assert!(high <= 1 << 30, "{shape} of {n} needs over 1 GiB");
        }
        while high - low > 1 << 10 {
            let middle = (low + high) / 2;
            if fits(shape, n, middle) {
                high = middle;
            } else {
                low = middle;
            }
        }
        high
    };
    // Nested: at the deepest the parser accepts (n), and at 4 n with the limit lifted.
    println!("n at the limit, KiB at n and at 4 n, bytes per step:");
    for shape in NESTED {
        let n = deepest(shape);
        let (a, b) = (smallest(shape, n), smallest(shape, 4 * n));
        println!(
            "  {shape}: {n} {} {} {}",
            a >> 10,
            b >> 10,
            b.saturating_sub(a) / (3 * n)
        );
    }
    println!("KiB at 500 and 2,000:");
    for shape in LONG {
        println!(
            "  {shape}: {} {}",
            smallest(shape, 500) >> 10,
            smallest(shape, 2_000) >> 10
        );
    }
}
