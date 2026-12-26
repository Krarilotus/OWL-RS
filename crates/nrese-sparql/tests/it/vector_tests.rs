//! Vector similarity search through `SERVICE nrv:search` (native/vectors.rs): the
//! nearest, scores and ranks, candidates from the rest of the query, query vectors bound
//! outside the block, metrics, literals the data no longer uses, graphs a user may not
//! read, and the options' errors.

use std::sync::Arc;

use nrese_engine::vector::{DATATYPE, lexical};
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{GraphAccess, GraphPatterns, QueryOptions, QueryResults, evaluate_query};
use nrese_sparql_syntax::SparqlParser;

const EX: &str = "http://example.com/";
const PREFIXES: &str = "PREFIX nrv: <urn:nrese:vector:> PREFIX ex: <http://example.com/> ";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

fn vector(values: &[f32]) -> Literal {
    Literal::new_typed_literal(
        lexical(values),
        nrese_rdf::Datatype::new(NamedNode::new_unchecked(DATATYPE)).unwrap(),
    )
}

/// Items on a circle, `item/i` at angle 10·i degrees, each with a kind (even or odd); one
/// in another graph, one whose vector the data no longer uses.
fn engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let embedding = ex("embedding");
    for i in 0..36 {
        let angle = (i as f32 * 10.0).to_radians();
        let item = ex(&format!("item/{i}"));
        tx.insert(
            Quad::new(
                item.clone(),
                embedding.clone(),
                vector(&[angle.cos(), angle.sin()]),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
        let kind = if i % 2 == 0 { "even" } else { "odd" };
        tx.insert(Quad::new(item, ex("kind"), ex(kind), GraphName::DefaultGraph).as_ref());
    }
    // In another graph, right at 90 degrees.
    tx.insert(
        Quad::new(
            ex("secret"),
            embedding.clone(),
            vector(&[0.0, 1.0]),
            GraphName::from(ex("g")),
        )
        .as_ref(),
    );
    // Used once, at 91 degrees.
    let gone = Quad::new(
        ex("gone"),
        embedding,
        vector(&[91f32.to_radians().cos(), 91f32.to_radians().sin()]),
        GraphName::DefaultGraph,
    );
    tx.insert(gone.as_ref());
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    tx.remove(gone.as_ref());
    tx.commit().unwrap();
    engine
}

fn parsed(query: &str) -> nrese_sparql_syntax::Query {
    let text = format!("{PREFIXES}{query}");
    SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"))
}

fn rows(engine: &Engine, query: &str, options: &QueryOptions) -> Vec<Vec<String>> {
    let query = parsed(query);
    let snapshot = engine.snapshot();
    let QueryResults::Solutions(solutions) = evaluate_query(&snapshot, &query, options).unwrap()
    else {
        panic!("solutions")
    };
    let variables = solutions.variables().to_vec();
    solutions
        .map(|solution| {
            let solution = solution.unwrap();
            variables
                .iter()
                .map(|v| {
                    solution.get(v).map_or("-".to_owned(), |t| match t {
                        Term::NamedNode(n) => n.as_str().trim_start_matches(EX).to_owned(),
                        Term::Literal(l) => l.value().to_owned(),
                        other => other.to_string(),
                    })
                })
                .collect()
        })
        .collect()
}

/// The query's error, if it has one.
fn error_of(engine: &Engine, query: &str) -> Option<String> {
    let text = format!("{PREFIXES}{query}");
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let snapshot = engine.snapshot();
    match evaluate_query(&snapshot, &query, &QueryOptions::default()) {
        Ok(QueryResults::Solutions(mut solutions)) => match solutions.next() {
            Some(Err(error)) => Some(error.to_string()),
            _ => None,
        },
        Ok(_) => None,
        Err(error) => Some(error.to_string()),
    }
}

fn near(degrees: f32) -> String {
    let angle = degrees.to_radians();
    format!("\"{}\"^^nrv:vector", lexical(&[angle.cos(), angle.sin()]))
}

#[test]
fn the_nearest_items_are_found_and_ranked() {
    let engine = engine();
    let plain = QueryOptions::default();
    let found = rows(
        &engine,
        &format!(
            "SELECT ?item ?rank WHERE {{
               ?item ex:embedding ?v .
               SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 3 ; nrv:rank ?rank }}
             }} ORDER BY ?rank",
            near(92.0)
        ),
        &plain,
    );
    // 90 (item/9) is nearest; the unused literal at 91 and the other graph's at 90 are
    // not found.
    assert_eq!(
        found,
        [["item/9", "1"], ["item/10", "2"], ["item/8", "3"]].map(|r| r.map(str::to_owned).to_vec())
    );
    // The search alone, first in the group: the same vectors, with scores.
    let scored = rows(
        &engine,
        &format!(
            "SELECT ?v ?score WHERE {{
               SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 2 ; nrv:score ?score }}
             }} ORDER BY DESC(?score)",
            near(90.0)
        ),
        &plain,
    );
    assert_eq!(scored.len(), 2);
    let best: f64 = scored[0][1].parse().unwrap();
    assert!((best - 1.0).abs() < 1e-5, "{scored:?}");
    // Euclidean distances, nearest first.
    let distances = rows(
        &engine,
        &format!(
            "SELECT ?item ?d WHERE {{
               ?item ex:embedding ?v .
               SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 2 ; nrv:metric \"l2\" ; nrv:score ?d }}
             }} ORDER BY ?d",
            near(0.0)
        ),
        &plain,
    );
    assert_eq!(distances[0][0], "item/0");
    assert!(distances[0][1].parse::<f64>().unwrap() < 1e-5);
    // Exact, explicitly: the same answer.
    let exact = rows(
        &engine,
        &format!(
            "SELECT ?item WHERE {{
               ?item ex:embedding ?v .
               SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 1 ; nrv:exact true }}
             }}",
            near(92.0)
        ),
        &plain,
    );
    assert_eq!(exact, [vec!["item/9".to_owned()]]);
}

#[test]
fn the_rest_of_the_query_chooses_the_candidates() {
    let engine = engine();
    let plain = QueryOptions::default();
    // Only odd items: the nearest odd ones to 98 degrees (90, 110, 70).
    let odd = rows(
        &engine,
        &format!(
            "SELECT ?item WHERE {{
               ?item ex:kind ex:odd ; ex:embedding ?v .
               SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 3 ; nrv:rank ?r }}
             }} ORDER BY ?r",
            near(98.0)
        ),
        &plain,
    );
    assert_eq!(
        odd,
        [["item/9"], ["item/11"], ["item/7"]].map(|r| r.map(str::to_owned).to_vec())
    );
    // Items like item/0: the query vector bound outside the block, a search per value.
    let similar = rows(
        &engine,
        "SELECT ?query ?item WHERE {
           VALUES ?query { <http://example.com/item/0> <http://example.com/item/18> }
           ?query ex:embedding ?q .
           ?item ex:embedding ?v .
           SERVICE nrv:search { ?v nrv:near ?q ; nrv:k 2 ; nrv:rank ?r }
           FILTER(?item != ?query)
         } ORDER BY ?query ?r",
        &plain,
    );
    assert_eq!(similar.len(), 2, "{similar:?}");
    assert_eq!(similar[0], ["item/0", "item/1"].map(str::to_owned).to_vec());
    assert_eq!(similar[1][0], "item/18");
}

/// Spec: a search whose joined pattern is large goes first and probes that pattern per hit,
/// whatever stands before it in the group, another search included: the nearest vectors
/// are not monotone under a join, so a later search is not narrowed to the rows bound
/// before it. Items on a circle, the odd ones allowed; near the query vector the nearest of
/// all is not allowed. One search among the allowed items finds the nearest allowed one; a
/// second search beside it probes the first search's own answer, which the allowed items
/// don't hold, and finds none, as when it stood first.
#[test]
fn a_later_search_probes_the_group_as_a_first_one_does() {
    let engine = circle();
    let near = near(72.5);
    let allowed = |searches: usize| {
        let search = format!("SERVICE nrv:search {{ ?v nrv:near {near} ; nrv:k 1 }} ");
        rows(
            &engine,
            &format!(
                "SELECT ?item WHERE {{ ?item ex:kind ex:allowed ; ex:embedding ?v . {} }}",
                search.repeat(searches)
            ),
            &QueryOptions::default(),
        )
    };
    assert_eq!(allowed(1), [vec!["item/21".to_owned()]]);
    assert_eq!(allowed(2), Vec::<Vec<String>>::new());
}

/// Items on a circle, evenly apart; the odd ones are of kind `allowed`.
fn circle() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..100 {
        let angle = (i as f32 * 3.6).to_radians();
        let item = ex(&format!("item/{i}"));
        tx.insert(
            Quad::new(
                item.clone(),
                ex("embedding"),
                vector(&[angle.cos(), angle.sin()]),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
        let kind = if i % 2 == 1 { "allowed" } else { "other" };
        tx.insert(Quad::new(item, ex("kind"), ex(kind), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// The allowed items `searches` (one per line, each a search's own pattern) find, one after
/// another beside the pattern, the query vector `?q` that of `item/1`.
fn found_beside(engine: &Engine, searches: &[String]) -> Vec<Vec<String>> {
    let searches: String = searches
        .iter()
        .map(|search| format!("SERVICE nrv:search {{ {search} }} "))
        .collect();
    rows(
        engine,
        &format!(
            "SELECT ?item WHERE {{ <http://example.com/item/1> ex:embedding ?q . \
             ?item ex:kind ex:allowed ; ex:embedding ?v . {searches}}}"
        ),
        &QueryOptions::default(),
    )
}

/// Spec: a search beside a pattern that binds few rows is given those rows: its nearest
/// are those among the rows' vectors, and a search after it is given the rows it kept. The
/// nearest allowed item to `item/1` is `item/1` itself, to 72.5 degrees `item/21`; each
/// search after the first keeps the one item the first kept.
#[test]
fn sibling_searches_given_the_rows_find_among_them() {
    let engine = circle();
    let by_q = "?v nrv:near ?q ; nrv:k 1".to_owned();
    let by_vector = format!("?v nrv:near {} ; nrv:k 1", near(72.5));
    let item = |name: &str| vec![vec![name.to_owned()]];
    for n in 1..=3 {
        assert_eq!(
            found_beside(&engine, &vec![by_q.clone(); n]),
            item("item/1")
        );
    }
    assert_eq!(
        found_beside(&engine, &[by_q.clone(), by_vector.clone()]),
        item("item/1")
    );
    assert_eq!(found_beside(&engine, &[by_vector, by_q]), item("item/21"));
}

/// Spec: a group's last SERVICE is joined to the rest beside it, and that rest is a group
/// of its own, its nested joins flattened: a search in a nested join is then one of the
/// group's, after those written before it. Two items beside two searches, the first
/// nearest to `item/1`, the second, in a join of its own, nearest to `item/21`: the first
/// keeps `item/1`, and the second, given that row, keeps it. The group is the body of a
/// FILTER EXISTS, which is evaluated as it stands, under a filter that keeps `item/1`: it
/// exists. Had the second search gone first, it would have kept `item/21`, and the filter
/// nothing. No text writes a join in a join (the parser flattens a group's groups into
/// it); the algebra does.
#[test]
fn a_search_in_a_nested_join_follows_those_before_it() {
    use nrese_sparql_syntax::algebra::{Expression, GraphPattern};
    let engine = circle();
    let mut query = parsed(&format!(
        "ASK {{ FILTER EXISTS {{ VALUES ?item {{ <http://example.com/item/1> <http://example.com/item/21> }} \
         ?item ex:embedding ?v . \
         SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 1 ; nrv:exact true }} \
         SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 1 ; nrv:exact true }} \
         SERVICE SILENT ?endpoint {{ }} \
         FILTER(?item = <http://example.com/item/1>) }} }}",
        near(3.6),
        near(75.6)
    ));
    let nrese_sparql_syntax::Query::Ask { pattern, .. } = &mut query else {
        panic!("an ASK")
    };
    let GraphPattern::Project { inner, .. } = pattern else {
        panic!("a projection: {pattern:?}")
    };
    let GraphPattern::Filter {
        expr: Expression::Exists(body),
        ..
    } = &mut **inner
    else {
        panic!("a FILTER EXISTS: {inner:?}")
    };
    let GraphPattern::Filter { inner, .. } = &mut **body else {
        panic!("a filter in the EXISTS: {body:?}")
    };
    let GraphPattern::Join { inputs } = &mut **inner else {
        panic!("a join: {inner:?}")
    };
    let [values, bgp, first, second, silent] = std::mem::take(inputs)
        .try_into()
        .unwrap_or_else(|inputs| panic!("five inputs: {inputs:?}"));
    assert!(matches!(values, GraphPattern::Values { .. }), "{values:?}");
    assert!(matches!(bgp, GraphPattern::Bgp { .. }), "{bgp:?}");
    *inputs = vec![
        values,
        first,
        GraphPattern::Join {
            inputs: vec![bgp, second],
        },
        silent,
    ];
    let snapshot = engine.snapshot();
    let answer = evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert!(matches!(answer, QueryResults::Boolean(true)), "{answer:?}");
}

/// Spec: sibling searches in one group are a sequence, not nesting: each is given what is
/// bound before it, and many of them answer on a small stack as one does.
#[test]
fn sibling_searches_answer_in_constant_stack() {
    let engine = circle();
    let searches = vec!["?v nrv:near ?q ; nrv:k 1".to_owned(); 1_000];
    let found = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(512 << 10)
            .spawn_scoped(scope, || found_beside(&engine, &searches))
            .expect("a thread")
            .join()
            .expect("no panic")
    });
    assert_eq!(found, [vec!["item/1".to_owned()]]);
}

#[test]
fn a_user_finds_only_vectors_of_graphs_it_may_read() {
    let engine = engine();
    // Every graph merged: the other graph's vector at 90 degrees is found.
    let everything = QueryOptions {
        union_default_graph: true,
        ..QueryOptions::default()
    };
    let query = format!(
        "SELECT ?v WHERE {{ SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 1 }} }}",
        near(90.0)
    );
    let all = rows(&engine, &query, &everything);
    assert_eq!(all.len(), 1);
    // A user who may read the default graph only: the other graph's vector (at exactly
    // 90 degrees) isn't found, item/9's (at 90 degrees as computed) and the next are.
    let restricted = QueryOptions {
        union_default_graph: true,
        access: Some(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                default_graph: true,
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        })),
        ..QueryOptions::default()
    };
    let seen = rows(
        &engine,
        &format!(
            "SELECT ?item WHERE {{ ?item ex:embedding ?v . SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 2 }} }}",
            near(90.0)
        ),
        &restricted,
    );
    assert!(seen.iter().all(|row| row[0] != "secret"), "{seen:?}");
    assert_eq!(seen.len(), 2);
}

#[test]
fn malformed_searches_are_explained() {
    let engine = engine();
    let cases: [(&str, &str); 10] = [
        ("?v nrv:k 3", "nrv:near gives the query vector"),
        ("?v nrv:near \"[1, x]\"^^nrv:vector", "not a finite number"),
        (
            &format!("?v nrv:near {} ; nrv:metric \"manhattan\"", near(0.0)),
            "nrv:metric",
        ),
        (
            &format!("?v nrv:near {} ; nrv:bogus 1", near(0.0)),
            "unknown option nrv:bogus",
        ),
        (
            &format!("?v nrv:near {} ; nrv:k \"many\"", near(0.0)),
            "whole number",
        ),
        ("?v nrv:near ?q", "has no value"),
        // Past their bounds, refused rather than clamped to another question.
        (
            &format!("?v nrv:near {} ; nrv:k 0", near(0.0)),
            "nrv:k is from 1 to 10000, not 0",
        ),
        (
            &format!("?v nrv:near {} ; nrv:k 10001", near(0.0)),
            "nrv:k is from 1 to 10000, not 10001",
        ),
        (
            &format!("?v nrv:near {} ; nrv:searchBudget 0", near(0.0)),
            "nrv:searchBudget is from 1 to 1000000, not 0",
        ),
        (
            &format!("?v nrv:near {} ; nrv:searchBudget 1000001", near(0.0)),
            "nrv:searchBudget is from 1 to 1000000, not 1000001",
        ),
    ];
    // Every row's outcome, before failing: the red proof shows each one.
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|(block, expected)| {
            match error_of(
                &engine,
                &format!("SELECT * WHERE {{ SERVICE nrv:search {{ {block} }} }}"),
            ) {
                Some(message) if message.contains(expected) => None,
                Some(message) => Some(format!("{block}: {message}")),
                None => Some(format!("{block}: answered, an error expected")),
            }
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Spec: what is wrong with a search in an `EXISTS` of an `EXISTS` is told whether or not the outer
/// one has a row left to test, and in the same words.
#[test]
fn a_malformed_search_is_explained_where_no_row_is_left() {
    let engine = engine();
    let near = near(0.0);
    let mut wrong = Vec::new();
    for (block, expected) in [
        (format!("?own nrv:near {near} ; nrv:k 0"), "nrv:k is from 1"),
        ("?own nrv:k 3".to_owned(), "nrv:near gives the query vector"),
        ("?own nrv:near ?q".to_owned(), "has no value"),
        (
            format!("?own nrv:near {near} ; nrv:bogus 1"),
            "unknown option nrv:bogus",
        ),
    ] {
        for not in ["", "NOT "] {
            // Each item has one kind.
            let [some, none] = ["", "?x ex:kind ex:odd ."].map(|second| {
                error_of(
                    &engine,
                    &format!(
                        "SELECT * WHERE {{ ?x ex:kind ex:even . {second} FILTER {not}EXISTS {{
                           ?x ex:embedding ?z FILTER EXISTS {{ SERVICE nrv:search {{ {block} }} }}
                         }} }}"
                    ),
                )
            });
            if none != some || !some.as_ref().is_some_and(|told| told.contains(expected)) {
                wrong.push(format!(
                    "{not}EXISTS, {block}: with rows {some:?}, without {none:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// `nrv:k` and `nrv:searchBudget` at their largest are taken as given: every one of the
/// 36 vectors the default graph uses, the widest beam answering as a narrow one.
#[test]
fn the_largest_k_and_budget_are_taken_as_given() {
    let engine = engine();
    let plain = QueryOptions::default();
    let query = |options: &str| {
        rows(
            &engine,
            &format!(
                "SELECT ?v WHERE {{ SERVICE nrv:search {{ ?v nrv:near {} ; {options} }} }}",
                near(0.0)
            ),
            &plain,
        )
    };
    assert_eq!(query("nrv:k 10000").len(), 36);
    assert_eq!(
        query("nrv:k 3 ; nrv:searchBudget 1000000"),
        query("nrv:k 3 ; nrv:searchBudget 1")
    );
}

/// A large joined pattern: the search goes first and each hit is probed against the
/// pattern, the hits kept in order until `k` pass; the answer is the bind join's.
#[test]
fn searches_go_first_when_the_pattern_is_large() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..720 {
        let angle = (i as f32 * 0.5).to_radians();
        let item = ex(&format!("item/{i}"));
        tx.insert(
            Quad::new(
                item.clone(),
                ex("embedding"),
                vector(&[angle.cos(), angle.sin()]),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
        // Every third item is wanted.
        let kind = if i % 3 == 0 { "wanted" } else { "other" };
        tx.insert(Quad::new(item, ex("kind"), ex(kind), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let query = format!(
        "SELECT ?item ?r WHERE {{
           ?item ex:kind ex:wanted ; ex:embedding ?v .
           SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 3 ; nrv:rank ?r }}
         }} ORDER BY ?r",
        near(90.2)
    );
    let found = rows(&engine, &query, &QueryOptions::default());
    // Wanted items are at multiples of 1.5 degrees: 90 (item/180), 91.5 (item/183),
    // 88.5 (item/177).
    assert_eq!(
        found,
        [["item/180", "1"], ["item/183", "2"], ["item/177", "3"]]
            .map(|r| r.map(str::to_owned).to_vec())
    );

    // Two subjects share the best vector, and each has duplicate probe rows. Rank is
    // per vector, while all RDF matches and their bag multiplicities must survive.
    let angle = 90f32.to_radians();
    let mut tx = engine.transaction();
    tx.insert(
        Quad::new(
            ex("alias"),
            ex("embedding"),
            vector(&[angle.cos(), angle.sin()]),
            GraphName::DefaultGraph,
        )
        .as_ref(),
    );
    tx.insert(
        Quad::new(
            ex("alias"),
            ex("kind"),
            ex("wanted"),
            GraphName::DefaultGraph,
        )
        .as_ref(),
    );
    tx.commit().unwrap();
    let found = rows(
        &engine,
        &format!(
            "SELECT ?item ?r WHERE {{
           {{ ?item ex:kind ex:wanted ; ex:embedding ?v }}
           UNION {{ ?item ex:kind ex:wanted ; ex:embedding ?v }}
           SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 3 ; nrv:rank ?r }}
         }} ORDER BY ?r ?item",
            near(90.2)
        ),
        &QueryOptions::default(),
    );
    let expected: Vec<_> = [
        ("alias", "1"),
        ("item/180", "1"),
        ("item/183", "2"),
        ("item/177", "3"),
    ]
    .into_iter()
    .flat_map(|(item, rank)| std::iter::repeat_n([item, rank].map(str::to_owned).to_vec(), 2))
    .collect();
    assert_eq!(found, expected);
}

/// Uniform random vectors in [-1, 1]^dimension (hard for any graph index), from a seed.
struct Rng(u64);

impl Rng {
    fn vector(&mut self, dimension: usize) -> Vec<f32> {
        (0..dimension)
            .map(|_| {
                self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                ((z >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
            })
            .collect()
    }
}

/// A filtered search that goes first (the joined pattern binds far more than
/// PROBE_ABOVE · k rows) searches the graph without the filter and probes its hits. The
/// index must be told the pattern's share of the vectors, or the first `k` hits that pass
/// come from the tail of an approximate list: on this data recall 0.86 without it (the fast
/// suite's `vector-knn-filtered`: 0.40-0.60), 0.99 with it
/// (crates/nrese-vector/examples/filtered_recall.rs).
#[test]
fn a_filtered_search_that_goes_first_finds_the_true_nearest() {
    // Past nrese_engine::vector::EXACT_BELOW (the graph is used), below SYNC_BUILD (it is
    // built at the first search, not on a thread).
    const ITEMS: usize = 24_000;
    const DIMENSION: usize = 64;
    const QUERIES: usize = 20;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut rng = Rng(7);
    let mut tx = engine.transaction();
    for i in 0..ITEMS {
        let item = ex(&format!("item/{i}"));
        tx.insert(
            Quad::new(
                item.clone(),
                ex("embedding"),
                vector(&rng.vector(DIMENSION)),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
        let kind = ex(&format!("k{}", i % 10));
        tx.insert(Quad::new(item, ex("kind"), kind, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let mut found = 0;
    for _ in 0..QUERIES {
        let near = format!("\"{}\"^^nrv:vector", lexical(&rng.vector(DIMENSION)));
        let search = |exact: &str| {
            let query = format!(
                "SELECT ?item WHERE {{ ?item ex:kind ex:k3 ; ex:embedding ?v .
                   SERVICE nrv:search {{ ?v nrv:near {near} ; nrv:k 10{exact} }} }}"
            );
            rows(&engine, &query, &QueryOptions::default())
        };
        let truth = search(" ; nrv:exact true");
        assert_eq!(truth.len(), 10);
        let approximate = search("");
        assert_eq!(approximate.len(), 10);
        found += approximate.iter().filter(|i| truth.contains(i)).count();
    }
    let recall = found as f64 / (QUERIES * 10) as f64;
    assert!(
        recall >= 0.95,
        "recall@10 {recall:.3} under a one-in-ten filter"
    );
}

/// Spec: SPARQL 1.1 §15.5: a LIMIT gives solutions of the whole answer. A vector search alone in
/// an OPTIONAL is joined to the rows before it, and ranks their vectors (docs/ops/http-api.md):
/// `near`'s first, never one of another property that is nearer still. So does it under a LIMIT.
#[test]
fn a_limit_changes_no_rank_of_a_vector_search_in_an_optional() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (item, property, degrees) in [
        ("far", "p", 90f32),
        ("near", "p", 10.0),
        ("other", "q", 0.0),
    ] {
        let angle = degrees.to_radians();
        let object = vector(&[angle.cos(), angle.sin()]);
        tx.insert(Quad::new(ex(item), ex(property), object, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let group = format!(
        "?s ex:p ?v OPTIONAL {{ SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 1 ; nrv:rank ?r }} }}",
        near(0.0)
    );
    let found = |slice: &str| {
        let query = format!("SELECT ?s ?r {{ {group} }} {slice}");
        let mut found = rows(&engine, &query, &QueryOptions::default());
        found.sort();
        found
    };
    let whole = [["far", "-"], ["near", "1"]].map(|row| row.map(str::to_owned).to_vec());
    assert_eq!(found(""), whole);
    assert_eq!(found("LIMIT 5"), whole);
    let one = found("LIMIT 1");
    assert!(one.len() == 1 && whole.contains(&one[0]), "{one:?}");
}

/// Spec: SPARQL 1.1 §18.5: Filter keeps some of the solutions its pattern has, and a subquery,
/// an arm of a UNION and a GRAPH are patterns evaluated by themselves (§18.2.2, §18.2.4). The
/// search in each finds the nearest vector of its own
/// patterns (docs/ops/http-api.md), `a`'s. So a FILTER outside keeps that solution or drops it,
/// and never makes the search find `b`'s.
#[test]
fn a_filter_outside_a_group_changes_nothing_its_vector_search_finds() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (item, values) in [("a", [1.0, 0.0]), ("b", [0.0, 1.0])] {
        for graph in [GraphName::DefaultGraph, ex("g").into()] {
            let quad = Quad::new(ex(item), ex("embedding"), vector(&values), graph);
            tx.insert(quad.as_ref());
        }
        let kind = Quad::new(ex(item), ex("kind"), ex("k"), GraphName::DefaultGraph);
        tx.insert(kind.as_ref());
    }
    tx.commit().unwrap();
    let search = format!(
        "SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 1 }}",
        near(0.0)
    );
    let group = format!("?x ex:embedding ?v . {search}");
    let optional = format!("?x ex:embedding ?v OPTIONAL {{ {search} BIND(1 AS ?one) }}");
    let mut wrong = Vec::new();
    let mut ask = |pattern: &str, filter: &str, want: &[&str]| {
        let query = format!("SELECT ?x {{ {pattern} {filter} }} ORDER BY ?x");
        let found = rows(&engine, &query, &QueryOptions::default()).concat();
        if found != want {
            wrong.push(format!("{query}: got {found:?}, want {want:?}"));
        }
    };
    for apart in [
        format!("{{ SELECT ?x {{ {group} }} }}"),
        format!("{{ SELECT DISTINCT ?x {{ {group} }} ORDER BY ?x }}"),
        format!("{{ SELECT ?x {{ {group} }} LIMIT 5 }}"),
        format!("{{ SELECT ?x {{ {group} OPTIONAL {{ ?x ex:none ?n }} }} }}"),
        format!("{{ {group} }} UNION {{ ?x ex:none ?v }}"),
        format!("GRAPH ex:g {{ {group} }}"),
        // The search beside an OPTIONAL, a MINUS and a BIND in the subquery's group.
        format!("{{ SELECT ?x {{ {group} OPTIONAL {{ ?x ex:none ?n }} ?x ex:kind+ ex:k }} }}"),
        format!("{{ SELECT ?x {{ {group} MINUS {{ ?x ex:none ?n }} ?x ex:kind+ ex:k }} }}"),
        format!("{{ SELECT ?x {{ {group} BIND(1 AS ?one) ?x ex:kind+ ex:k }} }}"),
        format!("{{ SELECT ?x {{ {group} }} }} OPTIONAL {{ ?x ex:none ?n }}"),
    ] {
        ask(&apart, "", &["a"]);
        ask(&apart, "FILTER(?x = ex:a)", &["a"]);
        ask(&apart, "FILTER(?x = ex:b)", &[]);
    }
    // Outside an OPTIONAL's group: `b`'s row stays.
    let beside = format!("?x ex:kind ex:k OPTIONAL {{ {group} }}");
    ask(&beside, "", &["a", "b"]);
    ask(&beside, "FILTER(?x = ex:b)", &["b"]);
    ask(&optional, "FILTER(?x = ex:b)", &["b"]);
    // The search in an OPTIONAL of its own ranks the vectors before it: `b`'s has no rank.
    let ranked = search.replace("nrv:k 1", "nrv:k 1 ; nrv:rank ?r");
    let ranked = format!("?x ex:embedding ?v OPTIONAL {{ {ranked} }}");
    let ranked = format!("{{ SELECT ?x ?r {{ {ranked} }} }} FILTER(!BOUND(?r))");
    ask(&ranked, "", &["b"]);
    ask(&ranked, "FILTER(?x = ex:b)", &["b"]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: docs/ops/http-api.md: the search finds the nearest vectors "that satisfy the patterns
/// joined to it". A FILTER of its own group on what those patterns bind is applied to them
/// first, as in earlier releases, wherever it is written in the group: after an OPTIONAL, a
/// MINUS or a BIND and a further pattern, and around braces, which make no group of their own.
#[test]
fn a_filter_of_a_vector_search_s_own_group_chooses_its_candidates() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (item, values) in [("a", [1.0, 0.0]), ("b", [0.0, 1.0])] {
        for (property, object) in [
            ("embedding", Term::from(vector(&values))),
            ("kind", ex("k").into()),
        ] {
            let quad = Quad::new(ex(item), ex(property), object, GraphName::DefaultGraph);
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    let group = format!(
        "?x ex:embedding ?v . SERVICE nrv:search {{ ?v nrv:near {} ; nrv:k 1 }}",
        near(0.0)
    );
    let mut wrong = Vec::new();
    for pattern in [
        format!("{group} OPTIONAL {{ ?x ex:label ?label }} ?x ex:kind+ ex:k ."),
        format!("{group} MINUS {{ ?x ex:hidden true }} ?x ex:kind+ ex:k ."),
        format!("{group} BIND(1 AS ?one) ?x ex:kind+ ex:k ."),
        format!("{{ {group} BIND(1 AS ?one) }} ?x ex:kind+ ex:k ."),
    ] {
        for (filter, want) in [("", "a"), ("FILTER(?x = ex:b)", "b")] {
            let query = format!("SELECT ?x {{ {pattern} {filter} }}");
            let found = rows(&engine, &query, &QueryOptions::default()).concat();
            if found != [want] {
                wrong.push(format!("{query}: got {found:?}, want {want}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
