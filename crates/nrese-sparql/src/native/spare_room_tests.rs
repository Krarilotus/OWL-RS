//! A table grows into more room than it needs where the query's memory limit allows it. Spec:
//! once finished it gives that room back, but for at most [`SPARE_KEPT`] (a text search's rows
//! [`search::SPARE_KEPT`]) and as far as the budget has room for one column twice ([`fitted`]). So
//! the step after it isn't refused under a higher limit for that room, on any number of threads.

use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad};

fn node(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://e/{name}"))
}

fn engine(quads: impl IntoIterator<Item = Quad>) -> Engine {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    for quad in quads {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// `s p o` in the default graph.
fn quad(s: &str, p: &str, o: &str) -> Quad {
    Quad::new(node(s), node(p), node(o), GraphName::DefaultGraph)
}

/// `text` is refused within `refused` bytes and answered with `rows` rows within each of
/// `answered`, on 1, 4 and 16 threads.
fn answered_within(
    engine: &Engine,
    text: &str,
    rows: usize,
    refused: usize,
    answered: impl Iterator<Item = usize> + Clone,
) {
    let snapshot = engine.snapshot();
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query(&format!("BASE <http://e/> {text}"))
        .unwrap();
    let found = |limit: usize| {
        let options = QueryOptions {
            resources: crate::Resources {
                memory: nrese_exec::Envelope::new(Some(limit), None),
                ..crate::Resources::default()
            },
            ..QueryOptions::default()
        };
        let solutions = match crate::evaluate_query(&snapshot, &query, &options) {
            Ok(QueryResults::Solutions(solutions)) => solutions.collect::<Result<Vec<_>, _>>(),
            Ok(_) => unreachable!("a SELECT"),
            Err(error) => Err(error),
        };
        match solutions {
            Ok(solutions) => Some(solutions.len()),
            Err(QueryEvaluationError::MemoryLimit(_)) => None,
            Err(error) => panic!("within {limit}: {error}"),
        }
    };
    for threads in [1, 4, 16] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
        let pool = pool.build().unwrap();
        let under = |limit| pool.install(|| found(limit));
        assert_eq!(under(refused), None, "{threads} threads, {refused} bytes");
        let wrong: Vec<_> = (answered.clone())
            .map(|limit| (limit, under(limit)))
            .filter(|(_, found)| *found != Some(rows))
            .collect();
        assert!(wrong.is_empty(), "{threads} threads: {wrong:?}");
    }
}

/// Spec: only a column with spare room moves; one without is left where it is.
///
/// - Input: 1,000 rows of two columns, the first with room for them alone, the second for 2,000.
/// - Expected: the first column where it was, the second in room for its rows, the same values,
///   and a charge of 16,000 bytes.
#[test]
fn a_column_without_spare_room_is_not_moved() {
    let engine = engine([]);
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let ctx = Context::new(&snapshot, &options, None, None);
    let exact: Vec<u64> = (0..1_000).collect();
    let mut doubled = Vec::with_capacity(2_000);
    doubled.extend(1_000..2_000u64);
    let (at, values) = (exact.as_ptr(), [exact.clone(), doubled.clone()]);
    let mut table = IdTable::from_columns(vec![exact, doubled]);
    let mut held = Reservation::new(&*ctx.budget);
    held.charge(table.memory_bytes()).unwrap();
    fitted(&mut table, &mut held, SPARE_KEPT);
    assert_eq!(table.column(0).as_ptr(), at, "the first column moved");
    assert_eq!(table.columns(), values);
    assert_eq!((table.memory_bytes(), held.bytes()), (16_000, 16_000));
}

/// Spec: see the module, for an index join's table.
///
/// - Input: `a r ?x` (50 values), `?x s ?z` (20 for each, and one for each of 2,000 others),
///   `c r ?z` and `d r ?z` (the same 250 each). The 1,000 rows of the second step need 16,000
///   bytes and grow into 25,600 where the limit allows it.
/// - Expected: 250 rows within every limit from the least that answers.
#[test]
fn an_index_join_leaves_its_spare_room_to_the_step_after_it() {
    let list = |s: &'static str, o: &'static str, size: usize| {
        (0..size).map(move |i| quad(s, "r", &format!("{o}{i}")))
    };
    let few = (0..1_000).map(|i| quad(&format!("x{}", i / 20), "s", &format!("z{i}")));
    let others = (0..2_000).map(|i| quad(&format!("x{}", 50 + i), "s", &format!("z{i}")));
    let lists = list("a", "x", 50)
        .chain(list("c", "z", 250))
        .chain(list("d", "z", 250));
    let engine = engine(lists.chain(few).chain(others));
    let text = "SELECT * WHERE { <a> <r> ?x . ?x <s> ?z . <c> <r> ?z . <d> <r> ?z }";
    let limits = (35_840..=61_440).step_by(512);
    answered_within(&engine, text, 250, 20_480, limits);
}

/// Spec: see the module, for the table of a pattern read up to a LIMIT.
///
/// - Input: 8,300 rows of `?x p ?z`, under a LIMIT past them, joined with one `?x q ?w` each.
///   The rows need 132,800 bytes and grow into 262,144.
/// - Expected: 8,300 rows within 1,000,000 bytes, which hold the join beside the rows but not
///   beside their spare room.
#[test]
fn a_limited_pattern_leaves_its_spare_room_to_the_step_after_it() {
    let engine = engine((0..8_300).flat_map(|i| {
        let s = format!("s{i}");
        ["p", "q"].map(|p| quad(&s, p, &format!("{p}{i}")))
    }));
    let text = "SELECT * WHERE { { SELECT ?x ?z WHERE { ?x <p> ?z } LIMIT 100000 } ?x <q> ?w }";
    answered_within(&engine, text, 8_300, 300_000, [1_000_000].into_iter());
}

/// Spec: see the module, for the groups a pattern read as a set is walked in ([`Context::bgp_set`]):
/// once their column is made, all their room is there for the patterns after it.
///
/// - Input: the distinct `?x` of `?x p ?y` (two each for 1,300 subjects) and `?x q ?z` (one for
///   every eighth). The 1,300 groups need 20,800 bytes and grow into 32,768 where the limit
///   allows it.
/// - Expected: 163 rows within every limit from 47,104 bytes.
#[test]
fn walked_groups_leave_their_room_to_the_patterns_after_them() {
    let engine = engine((0..1_300).flat_map(|i| {
        let s = format!("s{i}");
        let two = [0, 1].map(|k| quad(&s, "p", &format!("a{}", i * 2 + k)));
        let one = (i % 8 == 0).then(|| quad(&s, "q", &format!("b{i}")));
        two.into_iter().chain(one)
    }));
    let text = "SELECT DISTINCT ?x WHERE { ?x <p> ?y . ?x <q> ?z }";
    let limits = (47_104..=61_440).step_by(512);
    answered_within(&engine, text, 163, 16_384, limits);
}

/// Stores of `rows` literals with the word "alpha", in the default graph and in a named one, each
/// with the pattern that searches for them there.
fn searches(rows: usize) -> [(Engine, String); 2] {
    let search = "?o <http://www.bigdata.com/rdf/search#search> \"alpha\"";
    [
        (GraphName::DefaultGraph, search.to_owned()),
        (node("g").into(), format!("GRAPH ?g {{ {search} }}")),
    ]
    .map(|(graph, pattern)| {
        let quads = (0..rows).map(|i| {
            let text = Literal::new_simple_literal(format!("alpha w{i}"));
            Quad::new(node(&format!("s{i}")), node("p"), text, graph.clone())
        });
        (engine(quads), pattern)
    })
}

/// Spec: see the module, for the rows of a text search, in the default graph and in each named
/// graph.
///
/// - Input: 1,050 literals with the word searched for, in one graph, sorted. Their rows grow
///   into room for 2,048: 16,384 bytes a column, where 8,400 are needed; a named graph is a
///   column too.
/// - Expected: 1,050 rows within every limit from 45,056 bytes, and from 34,816 with one column.
#[test]
fn a_text_search_leaves_its_spare_room_to_the_step_after_it() {
    for ((engine, pattern), least) in searches(1_050).into_iter().zip([34_816, 45_056]) {
        let text = format!("SELECT * WHERE {{ {pattern} }} ORDER BY ?o");
        let limits = (least..=65_536).step_by(1_024);
        answered_within(&engine, &text, 1_050, 8_192, limits);
    }
}

/// Spec: a text search's rows keep no spare room where it is more than [`search::SPARE_KEPT`].
///
/// - Input: 1,000 literals with the word searched for, whose rows grow into room for 1,024: 192
///   bytes a column more than they need.
/// - Expected: rows of 8,000 bytes, and of 16,000 with their graph.
#[test]
fn a_text_search_keeps_no_spare_room() {
    for ((engine, pattern), bytes) in searches(1_000).into_iter().zip([8_000, 16_000]) {
        let (snapshot, options) = (engine.snapshot(), QueryOptions::default());
        let query = nrese_sparql_syntax::SparqlParser::new()
            .parse_query(&format!("SELECT * WHERE {{ {pattern} }}"))
            .unwrap();
        let Query::Select { pattern, .. } = &query else {
            unreachable!("a SELECT")
        };
        let ctx = Context::new(&snapshot, &options, None, None);
        let found = ctx.eval(pattern).ok().expect("no limit").table;
        assert_eq!((found.len(), found.memory_bytes()), (1_000, bytes));
    }
}
