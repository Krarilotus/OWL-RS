//! `EXISTS`, `NOT EXISTS` and `MINUS` of few rows against a large pattern: the pattern is
//! looked up at the rows' values, not evaluated whole. What the answers are is SPARQL 1.1's
//! (§18.6 `exists`, §18.5 `Minus`); what is read is EXPLAIN's.

use std::sync::Arc;

use nrese_engine::{EncodedTriple, Engine, EngineConfig, InferredSubset};
use nrese_rdf::{GraphName, NamedNode, Quad, Variable};
use nrese_sparql::{
    GraphAccess, PlanStep, QueryOptions, QueryResults, ReadView, evaluate_query, explain_query,
};
use nrese_sparql_syntax::{Query, SparqlParser};

const EX: &str = "http://example.com/";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

/// `s p o` in the default graph, each a local name.
fn quad(statement: &str) -> Quad {
    let names: Vec<&str> = statement.split(' ').collect();
    let [s, p, o] = names[..] else {
        panic!("{statement}")
    };
    Quad::new(ex(s), ex(p), ex(o), GraphName::DefaultGraph)
}

fn engine(statements: impl IntoIterator<Item = String>) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for statement in statements {
        tx.insert(quad(&statement).as_ref());
    }
    tx.commit().unwrap();
    engine
}

fn parse(text: &str) -> Query {
    SparqlParser::new()
        .parse_query(&format!("PREFIX : <{EX}> {text}"))
        .unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// The rows of `text` in the order they come, the terms of each without their namespace.
fn rows<V: ReadView>(view: &V, text: &str, options: &QueryOptions) -> Vec<String> {
    let QueryResults::Solutions(solutions) = evaluate_query(view, &parse(text), options).unwrap()
    else {
        panic!("a SELECT: {text}")
    };
    let variables = solutions.variables().to_vec();
    solutions
        .map(|solution| {
            let solution = solution.unwrap();
            let term = |v: &Variable| solution.get(v).map_or("-".to_owned(), ToString::to_string);
            let row: Vec<String> = variables.iter().map(term).collect();
            row.join(" ").replace(EX, "").replace(['<', '>'], "")
        })
        .collect()
}

fn sorted(mut rows: Vec<String>) -> Vec<String> {
    rows.sort();
    rows
}

/// How `text` ran, and the most rows one of its steps gave.
fn read(engine: &Engine, text: &str) -> (u64, Vec<PlanStep>) {
    let plan = explain_query(&engine.snapshot(), &parse(text), &QueryOptions::default()).unwrap();
    let most = plan.steps.iter().map(|s| s.rows).max().unwrap_or(0);
    (most, plan.steps)
}

/// The forms of one question, `outer` with and without a solution of `inner`: EXISTS and
/// NOT EXISTS as a filter, MINUS, and EXISTS inside an expression and in a BIND.
fn forms(outer: &str, inner: &str) -> [(String, bool); 5] {
    [
        (format!("{outer} FILTER EXISTS {{ {inner} }}"), true),
        (format!("{outer} FILTER NOT EXISTS {{ {inner} }}"), false),
        (format!("{outer} MINUS {{ {inner} }}"), false),
        (
            format!("{outer} FILTER(?x = :none || EXISTS {{ {inner} }})"),
            true,
        ),
        (
            format!("{outer} BIND(EXISTS {{ {inner} }} AS ?e) FILTER(!?e)"),
            false,
        ),
    ]
}

/// Asserts every form of `outer` and `inner` ([`forms`]) over `?x`: `with` the values that
/// have a solution, `without` the others.
fn assert_split<V: ReadView>(
    view: &V,
    (outer, inner): (&str, &str),
    options: &QueryOptions,
    with: &[&str],
    without: &[&str],
) {
    for (body, holds) in forms(outer, inner) {
        let text = format!("SELECT ?x {{ {body} }}");
        let expected = if holds { with } else { without };
        assert_eq!(sorted(rows(view, &text, options)), expected, "{text}");
    }
}

/// Spec: two rows ask, so no step reads more of the 1,001 statements than the two values
/// need, for one triple pattern and for several that meet in the value asked for.
#[test]
fn few_rows_read_only_what_they_ask_for() {
    let people = (0..=1000).flat_map(|i| [format!("x{i} email m{i}"), format!("x{i} phone n{i}")]);
    let asked = ["a knows x7", "a knows nobody"].map(str::to_owned);
    let engine = engine(asked.into_iter().chain(people));
    for inner in ["?x :email ?m", "?x :email ?m ; :phone ?n"] {
        let outer = ":a :knows ?x";
        assert_split(
            &engine.snapshot(),
            (outer, inner),
            &QueryOptions::default(),
            &["x7"],
            &["nobody"],
        );
        for (body, _) in forms(outer, inner) {
            let (most, steps) = read(&engine, &format!("SELECT ?x {{ {body} }}"));
            assert!(most <= 2, "{body}: {most} rows in one step\n{steps:#?}");
        }
    }
}

/// Spec: a value that very many statements hold is asked about once, not once per
/// statement: one row asks for a class with 2,000 members, among 21 classes.
#[test]
fn a_value_with_many_matches_is_asked_about_once() {
    let members = (0..2000).map(|i| format!("s{i} type big"));
    let others = (0..20).map(|i| format!("t{i} type class{i}"));
    let asked = ["a is big", "a is empty"].map(str::to_owned);
    let engine = engine(asked.into_iter().chain(members).chain(others));
    let (outer, inner) = (":a :is ?x", "?s :type ?x");
    assert_split(
        &engine.snapshot(),
        (outer, inner),
        &QueryOptions::default(),
        &["big"],
        &["empty"],
    );
    for (body, _) in forms(outer, inner) {
        let (most, steps) = read(&engine, &format!("SELECT ?x {{ {body} }}"));
        assert!(most <= 2, "{body}: {most} rows in one step\n{steps:#?}");
    }
}

/// Spec: where the pattern has far fewer values than the rows ask for (3 against 100), the
/// values between two of them are passed over, not asked for one by one.
#[test]
fn values_the_pattern_does_not_have_are_passed_over() {
    let asked = (0..100).map(|i| format!("a is class{i}"));
    let members = (0..12_000).map(|i| format!("s{i} type class{}", 20 + 30 * (i % 3)));
    let engine = engine(asked.chain(members));
    let text = "SELECT ?x { :a :is ?x FILTER EXISTS { ?s :type ?x } }";
    let found = sorted(rows(&engine.snapshot(), text, &QueryOptions::default()));
    assert_eq!(found, ["class20", "class50", "class80"]);
    let (_, steps) = read(&engine, text);
    let detail = (steps.iter().find(|s| s.operator == "index look"))
        .map(|s| s.detail.clone())
        .unwrap_or_else(|| panic!("the pattern is looked up: {steps:#?}"));
    let looked: usize = (detail.split_whitespace().rev().nth(1))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("the number of values looked up: {detail}"));
    assert!(looked <= 7, "3 found, at most 4 gaps: {detail}");
}

/// Spec: a look sees what a scan sees. A deleted statement doesn't answer, nor hide the
/// value's living one or the next value's; one that came with a later commit, is inferred or
/// is still pending in the transaction that asks does. The values asked for alternate with
/// others that match, so a wrong next value would pass over one.
#[test]
fn a_look_sees_deletions_later_commits_inferences_and_pending_statements() {
    let names = [
        "never", "dead", "alive", "later", "inferred", "pending", "last",
    ];
    // Every name asked for has its id between two fillers'.
    let mut statements: Vec<String> = Vec::new();
    for (i, name) in names.iter().enumerate() {
        statements.push(format!("f{i} p o0"));
        statements.push(format!("a knows {name}"));
    }
    statements.extend((names.len()..1000).map(|i| format!("f{i} p o0")));
    statements.extend(["dead p o1", "alive p o1", "alive p o2", "last p o1"].map(str::to_owned));
    let engine = engine(statements);
    let mut tx = engine.transaction();
    for gone in ["dead p o1", "alive p o1", "f3 p o0"] {
        assert!(tx.remove(quad(gone).as_ref()), "{gone}");
    }
    tx.insert(quad("later p o1").as_ref());
    let [s, p, o] = ["inferred", "p", "o1"].map(|n| tx.intern(ex(n).as_ref().into()));
    assert!(tx.insert_inferred(EncodedTriple::new(s, p, o)));
    tx.commit().unwrap();

    let question = (":a :knows ?x", "?x :p ?o");
    let both_ways = [None, Some(true), Some(false)].map(|index_joins| QueryOptions {
        index_joins,
        ..QueryOptions::default()
    });
    for options in &both_ways {
        let with = ["alive", "inferred", "last", "later"];
        let without = ["dead", "never", "pending"];
        assert_split(&engine.snapshot(), question, options, &with, &without);
        // A reader who may not see the inferred statement.
        let hidden = InferredSubset::Without(vec![EncodedTriple::new(s, p, o).in_default_graph()]);
        let restricted = engine.snapshot().with_inferred_subset(hidden);
        let without = ["dead", "inferred", "never", "pending"];
        assert_split(
            &restricted,
            question,
            options,
            &["alive", "last", "later"],
            &without,
        );
    }
    let mut tx = engine.transaction();
    tx.insert(quad("pending p o1").as_ref());
    assert!(tx.remove(quad("later p o1").as_ref()));
    for options in &both_ways {
        let with = ["alive", "inferred", "last", "pending"];
        let without = ["dead", "later", "never"];
        assert_split(&tx, question, options, &with, &without);
    }
}

/// Spec: a value that can't stand where the pattern has it (a literal as a subject) or that
/// the store doesn't know has no solution, and is no error; an unbound one is compatible
/// with any.
#[test]
fn literals_unknown_terms_and_unbound_values() {
    let engine = engine((0..1000).map(|i| format!("x{i} p x{i}")));
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let inner = "?x :p ?o";
    let values = "VALUES ?x { :x7 \"x7\" 7 :unknown }";
    let without = ["\"7\"^^http://www.w3.org/2001/XMLSchema#integer", "\"x7\""];
    let without = [without[0], without[1], "unknown"];
    assert_split(&snapshot, (values, inner), &options, &["x7"], &without);
    let made = "{ BIND(IRI(CONCAT(STR(:x), \"7\")) AS ?x) } UNION { BIND(IRI(CONCAT(STR(:x), \"y\")) AS ?x) }";
    assert_split(&snapshot, (made, inner), &options, &["x7"], &["xy"]);
    let text = "SELECT ?x { VALUES ?x { :unknown UNDEF } FILTER EXISTS { ?x :p ?o } }";
    assert_eq!(rows(&snapshot, text, &options), ["-"]);
}

/// Spec: every row is kept or dropped by its own value, in the order the rows had, each as
/// often as it stood there.
#[test]
fn repeated_rows_keep_their_number_and_their_order() {
    let known = ["x9", "x3", "nobody", "x5"].map(|x| format!("a knows {x}"));
    let engine = engine(
        known
            .into_iter()
            .chain((0..1000).map(|i| format!("x{i} p o"))),
    );
    let twice = "{ SELECT ?x { { :a :knows ?x } UNION { :a :knows ?x } } ORDER BY DESC(STR(?x)) }";
    for (body, holds) in forms(twice, "?x :p ?o") {
        let expected: &[&str] = match holds {
            true => &["x9", "x9", "x5", "x5", "x3", "x3"],
            false => &["nobody", "nobody"],
        };
        let text = format!("SELECT ?x {{ {body} }}");
        let found = rows(&engine.snapshot(), &text, &QueryOptions::default());
        assert_eq!(found, expected, "{text}");
    }
}

/// Spec: `FROM <g>` and `GRAPH <g>` read the graph they name: a value that only the store's
/// default graph has a statement for has none there.
#[test]
fn a_named_graph_is_asked_about_its_own_statements() {
    let asked = ["a knows both", "a knows outside"].map(str::to_owned);
    let known = ["both p o", "outside p o"].map(str::to_owned);
    let fill = (0..1000).map(|i| format!("f{i} p o"));
    let engine = engine(asked.iter().cloned().chain(known).chain(fill.clone()));
    let mut tx = engine.transaction();
    for statement in asked.into_iter().chain(["both p o".to_owned()]).chain(fill) {
        let Quad {
            subject,
            predicate,
            object,
            ..
        } = quad(&statement);
        tx.insert(Quad::new(subject, predicate, object, ex("g")).as_ref());
    }
    tx.commit().unwrap();
    for (body, holds) in forms(":a :knows ?x", "?x :p ?o") {
        for text in [
            format!("SELECT ?x FROM :g {{ {body} }}"),
            format!("SELECT ?x {{ GRAPH :g {{ {body} }} }}"),
        ] {
            let found = rows(&engine.snapshot(), &text, &QueryOptions::default());
            assert_eq!(found, [if holds { "both" } else { "outside" }], "{text}");
        }
    }
}

/// Spec: triple patterns that share more than the value asked for hold only together: a
/// variable that two of them have, or one has twice, is one term.
#[test]
fn patterns_that_share_another_variable_hold_together() {
    let fill = (0..1000).flat_map(|i| [format!("f{i} p f{i}"), format!("f{i} q f{i}")]);
    // `half` comes before the others, and `q` has more statements than `p`: it is found in
    // the first pattern read and missed in the second.
    let asked = ["half", "apart", "same"].map(|x| format!("a knows {x}"));
    let mut statements: Vec<String> = asked.into();
    statements.extend(["half p o1", "apart p o1", "apart q o2", "same p o1"].map(str::to_owned));
    statements.extend(["same q o1", "a uses p", "a uses nothing"].map(str::to_owned));
    statements.extend((0..10).map(|i| format!("g{i} q g{i}")));
    let engine = engine(statements.into_iter().chain(fill));
    let options = QueryOptions {
        index_joins: Some(true),
        ..QueryOptions::default()
    };
    let snapshot = engine.snapshot();
    let outer = ":a :knows ?x";
    let split = |inner: &str, with: &[&str], without: &[&str]| {
        assert_split(&snapshot, (outer, inner), &options, with, without);
    };
    split("?x :p ?o ; :q ?o", &["same"], &["apart", "half"]);
    split("?x :p _:b ; :q _:b", &["same"], &["apart", "half"]);
    split("?x :p ?o ; :q ?r", &["apart", "same"], &["half"]);
    split("?x :p [ ] ; :q :o2", &["apart"], &["half", "same"]);
    split("?x ?o ?o", &[], &["apart", "half", "same"]);
    split("?x :p ?o . ?o :q ?r", &[], &["apart", "half", "same"]);
    // The value asked for as the predicate.
    let question = (":a :uses ?x", "?s ?x :o1");
    assert_split(&snapshot, question, &options, &["p"], &["nothing"]);
    // The empty group has one solution, whatever the row.
    let text = "SELECT ?x { :a :knows ?x FILTER EXISTS { } }";
    let all = ["apart", "half", "same"];
    assert_eq!(sorted(rows(&snapshot, text, &options)), all);
}

/// Spec: no row is left to test, so none of the 4,000 statements an `EXISTS` or a `NOT EXISTS`
/// matches is read for it, whatever its pattern is and however many graphs are read as one; the
/// answer is the one of the query as it is written. EXPLAIN says that there was nothing to test.
#[cfg(debug_assertions)]
#[test]
fn a_pattern_is_not_read_for_no_rows() {
    use nrese_engine::witness::{Site, get};
    let fill = (0..2_000).flat_map(|i| [format!("x{i} p y{i}"), format!("y{i} q z{i}")]);
    let statements: Vec<String> = ["a r b", "c t d"]
        .map(str::to_owned)
        .into_iter()
        .chain(fill)
        .collect();
    let engine = engine(statements.iter().cloned());
    let mut tx = engine.transaction();
    for statement in &statements {
        for graph in ["g", "h"] {
            let Quad {
                subject,
                predicate,
                object,
                ..
            } = quad(statement);
            tx.insert(Quad::new(subject, predicate, object, ex(graph)).as_ref());
        }
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let read = |text: &str| {
        // The first run may work out what the engine keeps.
        rows(&snapshot, text, &options);
        let sites = [
            Site::ScanSteps,
            Site::ColumnRows,
            Site::RunProbes,
            Site::MergeWork,
        ];
        let before = sites.map(get);
        let found = rows(&snapshot, text, &options);
        let after = sites.map(get);
        (
            found,
            after.iter().sum::<u64>() - before.iter().sum::<u64>(),
        )
    };
    let mut wrong = Vec::new();
    // On one thread, whose reads are the ones counted.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    pool.install(|| {
        for graphs in ["", "FROM :g FROM :h"] {
            // Neither pattern is empty, their join is.
            let outer = "?x :r ?v . ?x :t ?w";
            let (_, alone) = read(&format!("SELECT * {graphs} {{ {outer} }}"));
            for inner in [
                "?x :p ?y",
                "?a ?any ?b",
                "?x ?any ?y . ?y ?other ?z",
                "?x :p ?y OPTIONAL { ?y :q ?z }",
                "?x :p/:q ?z",
                "?x (:p|:q)+ ?z",
                "{ ?x :p ?y } UNION { ?y :q ?x }",
            ] {
                for not in ["", "NOT "] {
                    let text =
                        format!("SELECT * {graphs} {{ {outer} FILTER {not}EXISTS {{ {inner} }} }}");
                    let (found, all) = read(&text);
                    let written = QueryOptions {
                        as_written: true,
                        ..QueryOptions::default()
                    };
                    let said = explain_query(&snapshot, &parse(&text), &options)
                        .unwrap()
                        .steps;
                    let said = said.iter().any(|step| {
                        step.operator.ends_with(" join")
                            && step.detail.contains("no row is left to test")
                    });
                    let equal = found.is_empty() && rows(&snapshot, &text, &written) == found;
                    if all > alone + 100 || !equal || !said {
                        wrong.push(format!(
                            "{text}: {all} read, {alone} without it; {found:?}, said: {said}"
                        ));
                    }
                }
            }
        }
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §18.5, §18.6): an empty group has one solution, which binds nothing, also under a
/// projection. It takes no row away and rejects none, however many statements the store holds, and
/// whether or not the reader may see them.
#[test]
fn a_projected_empty_group_binds_nothing() {
    let of = |graph: GraphName| {
        let engine = engine([]);
        let mut tx = engine.transaction();
        for i in 0..97 {
            let mut quad = quad(&format!("u{i} p v"));
            quad.graph_name = graph.clone();
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        engine
    };
    let reader = QueryOptions {
        access: Some(Arc::new(GraphAccess::default())),
        ..QueryOptions::default()
    };
    for (engine, options) in [
        (of(GraphName::DefaultGraph), QueryOptions::default()),
        (of(GraphName::NamedNode(ex("hidden"))), reader),
    ] {
        for (form, kept) in [
            ("MINUS { SELECT ?x {} }", true),
            ("{ SELECT DISTINCT ?x {} }", true),
            ("FILTER EXISTS { SELECT ?x {} }", true),
            ("FILTER NOT EXISTS { SELECT ?x {} }", false),
        ] {
            let text = format!("SELECT ?x {{ VALUES ?x {{ :a }} {form} }}");
            let expected = if kept { vec!["a"] } else { vec![] };
            assert_eq!(
                rows(&engine.snapshot(), &text, &options),
                expected,
                "{text}"
            );
        }
    }
}

/// Spec (SPARQL 1.1 §18.5, §18.6): a name that a subquery hands out and no triple of it binds is unbound
/// there. It fits every value of the rows, and alone it is no name `MINUS` could take a row by.
#[test]
fn a_projected_name_no_triple_binds_fits_every_value() {
    let engine = engine((0..300).map(|i| format!("u{i} p v")));
    let both = "VALUES (?x ?z) { (:u1 :b) (:none :b) }";
    let unbound = "VALUES (?x ?z) { (:u1 UNDEF) (:none UNDEF) }";
    let handed = "SELECT ?x ?z { ?x :p ?o }";
    let alone = "SELECT ?z { ?x :p ?o }";
    for (known, form, expected) in [
        (both, format!("MINUS {{ {handed} }}"), vec!["none b"]),
        (unbound, format!("MINUS {{ {handed} }}"), vec!["none -"]),
        (both, format!("MINUS {{ {alone} }}"), vec!["none b", "u1 b"]),
        (both, format!("FILTER EXISTS {{ {handed} }}"), vec!["u1 b"]),
        (
            both,
            format!("FILTER EXISTS {{ {alone} }}"),
            vec!["none b", "u1 b"],
        ),
        (
            both,
            "{ SELECT DISTINCT ?x ?z { ?x :p ?o } }".to_owned(),
            vec!["u1 b"],
        ),
    ] {
        let text = format!("SELECT ?x ?z {{ {known} {form} }}");
        let found = sorted(rows(&engine.snapshot(), &text, &QueryOptions::default()));
        assert_eq!(found, expected, "{text}");
    }
}
