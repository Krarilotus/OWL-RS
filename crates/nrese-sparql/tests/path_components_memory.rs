//! Where a path of a group links two sets of its triple patterns that share no term, the
//! planner keeps the sets apart and the joins follow the path, taking a connected part first.
//! Groups the planner leaves whole (no such path; under `GRAPH ?var`; with a triple term or
//! an ORDER BY inside) and paths that meet only at a node in no pattern are outside this.
use nrese_engine::Engine;
use nrese_exec::Envelope;
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{QueryOptions, QueryResults, Resources, evaluate_query, plan_query};
use nrese_sparql_syntax::algebra::GraphPattern;
use nrese_sparql_syntax::visit::Node;
use nrese_sparql_syntax::{Query, SparqlParser};

const EX: &str = "http://example.org/";
const GEO: &str = "http://www.opengis.net/ont/geosparql#";

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

fn engine(quads: impl IntoIterator<Item = Quad>) -> Engine {
    let engine = Engine::new(Default::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in quads {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

fn quad(s: &str, p: &str, o: impl Into<Term>, g: &GraphName) -> Quad {
    Quad::new(iri(s), iri(p), o, g.clone())
}

fn parse(text: &str) -> Query {
    SparqlParser::new()
        .parse_query(&format!("PREFIX ex: <{EX}> PREFIX geo: <{GEO}> {text}"))
        .unwrap()
}

/// Each solution of `text` as its `vars`' values joined by spaces, sorted (a bag): natively
/// under `budget` bytes (`None`: unbounded), or as written. Prints a refusal's message before
/// failing.
fn rows(
    engine: &Engine,
    text: &str,
    vars: &[&str],
    budget: Option<usize>,
    as_written: bool,
) -> Vec<String> {
    let options = QueryOptions {
        resources: Resources {
            memory: Envelope::new(budget, None),
            ..Default::default()
        },
        as_written,
        ..Default::default()
    };
    let refused = |e: &dyn std::fmt::Display| -> String {
        println!("REFUSAL: {e}");
        panic!("refused: {e}")
    };
    let mut rows: Vec<String> = match evaluate_query(&engine.snapshot(), &parse(text), &options) {
        Ok(QueryResults::Solutions(solutions)) => solutions
            .map(|s| {
                let s = s.unwrap_or_else(|e| panic!("{}", refused(&e)));
                vars.iter()
                    .map(|v| s.get(*v).map(ToString::to_string).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect(),
        Ok(_) => panic!("SELECT returns solutions"),
        Err(e) => panic!("{}", refused(&e)),
    };
    rows.sort();
    rows
}

/// The query's pattern after the planner's `join-groups` rewrite.
fn lowered(text: &str) -> GraphPattern {
    let (Query::Select { pattern, .. }
    | Query::Construct { pattern, .. }
    | Query::Describe { pattern, .. }
    | Query::Ask { pattern, .. }) = parse(text);
    nrese_sparql::plan::rewrite(&pattern)
}

/// The number of triple patterns of each basic graph pattern of `pattern`, in visiting order.
fn bgp_sizes(pattern: &GraphPattern) -> Vec<usize> {
    let mut sizes = Vec::new();
    pattern.find(&mut |node| {
        if let Node::Pattern(GraphPattern::Bgp { patterns }) = node {
            sizes.push(patterns.len());
        }
        false
    });
    sizes
}

/// Two roots `a0`, `a1`, each with ten `ex:p` edges to `m`, `ex:q` on to `n`, `ex:r` on to `y`;
/// and 300,000 `ex:r` statements no root reaches.
fn chains() -> Engine {
    let g = GraphName::DefaultGraph;
    let mut quads = Vec::new();
    for i in 0..2 {
        for k in 0..10 {
            quads.push(quad(&format!("a{i}"), "p", iri(&format!("m{i}_{k}")), &g));
            quads.push(quad(
                &format!("m{i}_{k}"),
                "q",
                iri(&format!("n{i}_{k}")),
                &g,
            ));
            quads.push(quad(
                &format!("n{i}_{k}"),
                "r",
                iri(&format!("y{i}_{k}")),
                &g,
            ));
        }
    }
    for j in 0..300_000 {
        quads.push(quad(&format!("z{j}"), "r", iri(&format!("w{j}")), &g));
    }
    engine(quads)
}

// Spec: SPARQL 1.1 §18.5 (Join, Union) and §9.3 (sequence paths): each root reaches its own
// ten `y` along p/q*/r, 20 rows. The sequence's two triple patterns share only the path's
// inner nodes; evaluated from the VALUES rows inside a UNION branch, they must be joined
// along the path, not one crossed with the 300,000 `ex:r` statements (8 MiB budget).
#[test]
fn a_sequence_in_a_union_branch_after_values_is_joined_along_its_path() {
    let engine = chains();
    let got = rows(
        &engine,
        "SELECT ?x ?y WHERE { VALUES ?x { ex:a0 ex:a1 } \
         { ?x ex:p/ex:q*/ex:r ?y } UNION { ?x ex:none ?y } }",
        &["x", "y"],
        Some(8 << 20),
        false,
    );
    let mut expected: Vec<String> = (0..2)
        .flat_map(|i| {
            (0..10).map(move |k| format!("{} {}", iri(&format!("a{i}")), iri(&format!("y{i}_{k}"))))
        })
        .collect();
    expected.sort();
    assert_eq!(got, expected);
}

/// 5,000 points and 50 squares that each cover all of them, with geometries; `r0` is
/// `ex:near` to `o1`, which alone has `ex:tag "rare"`. No `geo:sfWithin` is stated: every
/// such relation is computed from the geometries.
fn regions() -> Engine {
    let g = GraphName::DefaultGraph;
    let wkt = |text: String| {
        Literal::new_typed_literal(text, NamedNode::new_unchecked(format!("{GEO}wktLiteral")))
    };
    let as_wkt = NamedNode::new_unchecked(format!("{GEO}asWKT"));
    let mut quads = Vec::new();
    for i in 0..5_000 {
        let (x, y) = (i % 100, i / 100);
        let point = wkt(format!("POINT({}.5 {}.5)", x % 10, y % 10));
        quads.push(Quad::new(
            iri(&format!("pt{i}")),
            as_wkt.clone(),
            point,
            g.clone(),
        ));
    }
    for j in 0..50 {
        let square = wkt("POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))".to_owned());
        quads.push(Quad::new(
            iri(&format!("r{j}")),
            as_wkt.clone(),
            square,
            g.clone(),
        ));
    }
    quads.push(quad("r0", "near", iri("o1"), &g));
    quads.push(quad("o1", "tag", Literal::new_simple_literal("rare"), &g));
    engine(quads)
}

// Spec: GeoSPARQL 1.1 §9.4 (computed sfWithin) with SPARQL §9.3: what is within the regions
// near the one tagged "rare" is what lies in `r0`. The computed relation's statement count
// says nothing (none is stated), while it relates every point to every square, 250,000
// pairs: the join must start from the tagged node, not from the relation, and answer
// within 4 MiB the rows the query gives as written.
#[test]
fn a_computed_spatial_relation_is_not_taken_as_a_cheap_start() {
    let engine = regions();
    let text = "SELECT ?pt ?region WHERE { ?other ex:tag \"rare\" . \
                ?region ex:near* ?other . ?pt geo:sfWithin ?region }";
    let expected = rows(&engine, text, &["pt", "region"], None, true);
    assert!(
        expected.len() >= 5_000,
        "every point lies in r0: {}",
        expected.len()
    );
    let got = rows(&engine, text, &["pt", "region"], Some(4 << 20), false);
    assert_eq!(got, expected);
}

// Spec: GeoSPARQL 1.1 §9.4 with SPARQL 1.1 §18.5 (Join, LeftJoin): `?c geo:sfContains ?c`
// relates a feature to itself only. Probed from rows an OPTIONAL left without ?c, it must
// give the rows as written (each square with itself), never ?c bound to the contained
// square of a pair of two different squares.
#[test]
fn a_spatial_relation_of_one_variable_with_itself_keeps_it_one_feature() {
    let g = GraphName::DefaultGraph;
    let wkt = |text: &str| {
        Literal::new_typed_literal(text, NamedNode::new_unchecked(format!("{GEO}wktLiteral")))
    };
    let as_wkt = NamedNode::new_unchecked(format!("{GEO}asWKT"));
    let engine = engine([
        Quad::new(
            iri("s0"),
            as_wkt.clone(),
            wkt("POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))"),
            g.clone(),
        ),
        Quad::new(
            iri("s1"),
            as_wkt.clone(),
            wkt("POLYGON((1 1, 4 1, 4 4, 1 4, 1 1))"),
            g.clone(),
        ),
        quad("x", "p", iri("y"), &g),
    ]);
    let text = "SELECT * WHERE { ?a ex:p ?b . OPTIONAL { ?c ex:self ?c } \
                { ?c geo:sfContains ?c } UNION { ?a ex:none ?b } }";
    let bag = |as_written: bool| {
        let options = QueryOptions {
            as_written,
            ..Default::default()
        };
        let (snapshot, query) = (engine.snapshot(), parse(text));
        let Ok(QueryResults::Solutions(solutions)) = evaluate_query(&snapshot, &query, &options)
        else {
            panic!("SELECT returns solutions");
        };
        let mut rows: Vec<String> = solutions
            .map(|s| {
                let s = s.unwrap();
                ["a", "b", "c"]
                    .iter()
                    .map(|v| s.get(*v).map(ToString::to_string).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        rows.sort();
        rows
    };
    let expected = bag(true);
    assert_eq!(expected.len(), 2, "each square with itself: {expected:?}");
    assert_eq!(bag(false), expected);
}

// Spec: the planner keeps a group's triple patterns in one basic graph pattern unless a
// path links them (the narrowed split): two patterns that share no term and no path, seeded
// by a VALUES of both their variables, stay one pattern of two.
#[test]
fn a_path_free_group_with_two_parts_stays_one_pattern() {
    let pattern =
        lowered("SELECT * WHERE { VALUES (?x ?y) { (ex:x1 ex:y1) } ?x ex:p ?a . ?y ex:q ?b }");
    assert_eq!(bgp_sizes(&pattern), vec![2], "{pattern}");
}

// Spec: inside `GRAPH ?g` every pattern shares ?g, so the planner doesn't split the group;
// SPARQL 1.1 §18.5: the answer joins on ?g, each graph's chain on its own graph.
#[test]
fn a_graph_variable_scope_is_not_split_and_joins_on_its_graph() {
    let text = "SELECT ?g ?x ?y WHERE { GRAPH ?g { ?x ex:p/ex:q*/ex:r ?y } }";
    assert_eq!(bgp_sizes(&lowered(text)), vec![2], "{}", lowered(text));
    let (g1, g2) = (
        GraphName::NamedNode(iri("g1")),
        GraphName::NamedNode(iri("g2")),
    );
    let engine = engine([
        quad("a", "p", iri("m1"), &g1),
        quad("n1", "r", iri("y1"), &g1),
        quad("m1", "q", iri("n1"), &g1),
        quad("a", "p", iri("m2"), &g2),
        quad("n2", "r", iri("y2"), &g2),
        quad("m2", "q", iri("n2"), &g2),
    ]);
    let got = rows(&engine, text, &["g", "x", "y"], None, false);
    let expected: Vec<String> = [("g1", "y1"), ("g2", "y2")]
        .iter()
        .map(|(g, y)| format!("{} {} {}", iri(g), iri("a"), iri(y)))
        .collect();
    assert_eq!(got, expected);
}

// Spec: a group with a Jena text search runs as written (its argument lists are read in
// place), so the planner's `join-groups` rewrite doesn't touch it, path or not.
#[test]
fn a_jena_search_group_is_left_whole() {
    let query = SparqlParser::new()
        .parse_query(&format!(
            "PREFIX ex: <{EX}> PREFIX text: <http://jena.apache.org/text#> \
             SELECT * WHERE {{ ?s text:query (ex:label \"x\") . ?s ex:p/ex:q*/ex:r ?y }}"
        ))
        .unwrap();
    let engine = engine([]);
    let planned = plan_query(&engine.snapshot(), &query, &QueryOptions::default()).unwrap();
    assert!(
        !planned.rewrites.contains(&"join-groups"),
        "{:?}",
        planned.rewrites
    );
}

/// `local`'s geometry, `wkt`, in the default graph.
fn geometry(local: &str, wkt: &str) -> Quad {
    let datatype = NamedNode::new_unchecked(format!("{GEO}wktLiteral"));
    Quad::new(
        iri(local),
        NamedNode::new_unchecked(format!("{GEO}asWKT")),
        Literal::new_typed_literal(wkt, datatype),
        GraphName::DefaultGraph,
    )
}

// Spec: GeoSPARQL 1.1 §9.4 with SPARQL 1.1 §18.5 (Join): each of the 10,000 VALUES rows of the
// point meets the one square it lies in and that square's tag: 10,000 rows. The tag pattern
// shares nothing with the rows, so the group must not be evaluated from them, where the tag's
// 10,000 statements would be crossed with the 10,000 rows (16 MiB budget).
#[test]
fn a_spatial_pattern_beside_a_scan_the_rows_dont_bind_is_not_probed_from_them() {
    let g = GraphName::DefaultGraph;
    let tag = || Literal::new_simple_literal("t");
    let mut quads = vec![
        geometry("point", "POINT(1 1)"),
        geometry("square", "POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))"),
        quad("square", "tag", tag(), &g),
    ];
    quads.extend((1..10_000).map(|i| quad(&format!("s{i}"), "tag", tag(), &g)));
    let engine = engine(quads);
    let values = " ex:point".repeat(10_000);
    let text = format!(
        "SELECT ?x ?y ?z WHERE {{ ?x geo:sfWithin ?y . ?y ex:tag ?z . VALUES ?x {{{values} }} }}"
    );
    let got = rows(&engine, &text, &["x", "y", "z"], Some(16 << 20), false);
    let row = format!("{} {} \"t\"", iri("point"), iri("square"));
    assert_eq!(got, vec![row; 10_000]);
}

// Spec: SPARQL 1.1 §18.5 (Join): a join with an empty VALUES is empty. The rest of the group
// shares nothing with it; its own join, one key's 10,000 p objects with its 10,000 q objects,
// is 100 million rows and must not be built (8 MiB budget).
#[test]
fn a_group_beside_an_empty_values_is_not_evaluated_on_its_own() {
    let g = GraphName::DefaultGraph;
    let engine = engine((0..10_000).flat_map(|i| {
        let (a, b) = (iri(&format!("a{i}")), iri(&format!("b{i}")));
        [quad("k", "p", a, &g), quad("k", "q", b, &g)]
    }));
    let text = "SELECT * WHERE { VALUES ?seed { } ?k ex:p ?a . \
                { ?k ex:q ?b } UNION { ?k ex:absent ?b } }";
    let got = rows(&engine, text, &["k", "a", "b"], Some(8 << 20), false);
    assert_eq!(got, Vec::<String>::new());
}

// Spec: SPARQL 1.1 Federated Query §4: a SERVICE without SILENT whose call fails fails the
// query. Beside an empty VALUES, the part holding it is still evaluated, so the failure (no
// federation here) is reported, not an empty answer.
#[test]
fn a_failing_service_beside_an_empty_values_fails_the_query() {
    let engine = engine([quad("k", "p", iri("a"), &GraphName::DefaultGraph)]);
    let text = "SELECT * WHERE { VALUES ?seed { } ?k ex:p ?a . \
                { SERVICE <http://example.org/sparql> { ?k ex:q ?b } } UNION { ?k ex:absent ?b } }";
    let snapshot = engine.snapshot();
    let query = parse(text);
    let answer: Result<Vec<()>, _> =
        match evaluate_query(&snapshot, &query, &QueryOptions::default()) {
            Ok(QueryResults::Solutions(solutions)) => solutions.map(|s| s.map(|_| ())).collect(),
            Ok(_) => panic!("SELECT returns solutions"),
            Err(e) => Err(e),
        };
    assert!(answer.is_err(), "{answer:?}");
}

// Spec: GeoSPARQL 1.1 §9.4 with SPARQL 1.1 §18.5: nothing but the region lies within the
// region, and it has no ex:p, so the answer is empty. A spatial pattern with a constant end
// is a selective start; started from the UNION instead, its first branch joins a hub's 10,000
// q edges to the 10,000 p edges into it: 100 million rows (8 MiB budget).
#[test]
fn a_spatial_pattern_with_a_constant_end_stays_a_selective_start() {
    let g = GraphName::DefaultGraph;
    let mut quads = vec![
        geometry("region", "POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))"),
        quad("hub", "rare", iri("yes"), &g),
    ];
    for i in 0..10_000 {
        quads.push(quad(&format!("s{i}"), "p", iri("hub"), &g));
        quads.push(quad("hub", "q", iri(&format!("z{i}")), &g));
    }
    let engine = engine(quads);
    let text = "SELECT * WHERE { ?x geo:sfWithin ex:region . \
                { ?x ex:p ?v . ?v ex:q ?z . ?v ex:rare ?flag } UNION { ?x ex:absent ?z } }";
    let got = rows(&engine, text, &["x", "z"], Some(8 << 20), false);
    assert_eq!(got, Vec::<String>::new());
}

/// `f`'s result, or a failure once `secs` seconds pass without one (`f` runs on in its
/// thread until the test binary ends).
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new().stack_size(64 << 20);
    thread.spawn(move || sender.send(f())).unwrap();
    let wait = std::time::Duration::from_secs(secs);
    receiver
        .recv_timeout(wait)
        .unwrap_or_else(|e| panic!("no result within {secs} s: {e}"))
}

// Spec: the planner's split goes once over a group's terms, so its work grows with the
// group's size times its terms. 4,096 patterns that all share ?s, beside a path, are one set:
// lowered as one pattern of 4,096 within 30 s.
#[test]
fn a_star_of_4096_patterns_beside_a_path_is_lowered_as_one_pattern_in_bounded_time() {
    let star: String = (0..4_096).map(|i| format!("?s ex:p{i} ex:o . ")).collect();
    let text = format!("SELECT * WHERE {{ {star} ?s ex:r+ ?t . VALUES ?s {{ ex:a }} }}");
    let sizes = within(30, move || bgp_sizes(&lowered(&text)));
    assert_eq!(sizes, vec![4_096]);
}

// Spec: SPARQL 1.1 §18.5: over an empty store the join is empty. The group's 1,000 unions share
// nothing with the first VALUES and form one chain, written so that each next link is the last
// one waiting; gathering them goes once over their join keys: the answer within 30 s.
#[test]
fn a_long_chain_of_unions_beside_values_is_gathered_in_bounded_time() {
    let n = 1_000;
    let link = |a: &str, b: &str| format!("{{ ?{a} ex:p ?{b} }} UNION {{ ?{a} ex:q ?{b} }} ");
    let mut text = String::from("SELECT * WHERE { VALUES ?seed { ex:a } ");
    text += &link(&format!("a{}", n + 1), "z");
    for k in 2..=n {
        text += &link(&format!("a{k}"), &format!("a{}", k + 1));
    }
    text += "VALUES ?a2 { ex:b } }";
    let engine = engine([]);
    let got = within(30, move || rows(&engine, &text, &["seed"], None, false));
    assert_eq!(got, Vec::<String>::new());
}

// Spec: GeoSPARQL 1.1 §9.4 with SPARQL 1.1 §18.5: no subject of a stated sfWithin is an object
// of a stated sfContains, so the answer is empty. A group of spatial relations starts from its
// first; the 40,000 stated pairs of the second, which the rows bind, must not send the 1,000
// rows into the group, where the first would be computed for each row: 10 million rows (64 MiB
// budget).
#[test]
fn a_later_spatial_relation_does_not_send_the_rows_into_a_spatial_group() {
    let g = GraphName::DefaultGraph;
    let geo = |local: &str| NamedNode::new_unchecked(format!("{GEO}{local}"));
    let pair = |s: String, p: &str, o: String| Quad::new(iri(&s), geo(p), iri(&o), g.clone());
    let mut quads = Vec::new();
    for (i, j) in (0..100).flat_map(|i| (0..100).map(move |j| (i, j))) {
        quads.push(pair(format!("w{i}"), "sfWithin", format!("z{j}")));
    }
    for (i, j) in (0..200).flat_map(|i| (0..200).map(move |j| (i, j))) {
        quads.push(pair(format!("c{i}"), "sfContains", format!("y{j}")));
    }
    for (i, k) in (0..200).flat_map(|i| (0..5).map(move |k| (i, k))) {
        quads.push(quad(&format!("c{i}"), "seed", iri(&format!("v{k}")), &g));
    }
    let engine = engine(quads);
    let text = "SELECT * WHERE { ?y geo:sfWithin ?z . ?x geo:sfContains ?y . \
                { ?x ex:seed ?v } UNION { ?x ex:absent ?v } }";
    let got = rows(&engine, text, &["x", "y", "z", "v"], Some(64 << 20), false);
    assert_eq!(got, Vec::<String>::new());
}

// Spec: SPARQL 1.1 §18.5: a join with an empty VALUES is empty. Beside it, 4,096 VALUES of one
// variable each share nothing; with no rows, their columns are gathered once: the answer within
// 30 s.
#[test]
fn an_empty_values_before_4096_unlinked_values_answers_in_bounded_time() {
    let mut text = String::from("SELECT * WHERE { VALUES ?seed { } ");
    for i in 0..4_096 {
        text += &format!("VALUES ?v{i} {{ ex:a }} ");
    }
    text += "}";
    let engine = engine([]);
    let got = within(30, move || rows(&engine, &text, &["seed"], None, false));
    assert_eq!(got, Vec::<String>::new());
}

/// The answer of `?y <first> ?z . ?x geo:sfContains ?y` joined to the rows of `?x ex:seed ?v`,
/// over a hub: `ex:hub <first> ex:z{i}` and `ex:c{i} geo:sfContains ex:hub` for each i below
/// 2,048 (no geometries), and one `ex:c0 ex:seed ex:v`; 64 MiB budget.
fn from_one_row_beside_a_hub(first: &str) -> Vec<String> {
    let g = GraphName::DefaultGraph;
    let (first_iri, contains) = (
        NamedNode::new_unchecked(first),
        NamedNode::new_unchecked(format!("{GEO}sfContains")),
    );
    let mut quads = vec![quad("c0", "seed", iri("v"), &g)];
    for i in 0..2_048 {
        let (z, c) = (iri(&format!("z{i}")), iri(&format!("c{i}")));
        quads.push(Quad::new(iri("hub"), first_iri.clone(), z, g.clone()));
        quads.push(Quad::new(c, contains.clone(), iri("hub"), g.clone()));
    }
    let engine = engine(quads);
    let text = format!(
        "SELECT * WHERE {{ ?y <{first}> ?z . ?x geo:sfContains ?y . \
         {{ ?x ex:seed ?v }} UNION {{ ?x ex:absent ?v }} }}"
    );
    rows(&engine, &text, &["x", "y", "z", "v"], Some(64 << 20), false)
}

/// The 2,048 rows `ex:c0 ex:hub ex:z{i} ex:v`, sorted.
fn each_hub_feature_once() -> Vec<String> {
    let (c0, hub, v) = (iri("c0"), iri("hub"), iri("v"));
    let mut expected: Vec<String> = (0..2_048)
        .map(|i| format!("{c0} {hub} {} {v}", iri(&format!("z{i}"))))
        .collect();
    expected.sort();
    expected
}

// Spec: GeoSPARQL 1.1 §9.4 with SPARQL 1.1 §18.5: the one row's c0 contains the hub, which is
// within each of 2,048 features: 2,048 rows. The rows bind the second relation; joined without
// them, the first relation's 2,048 hub rows each meet the hub's 2,048 containers, 4 million
// rows, before the row narrows them to one (64 MiB budget).
#[test]
fn a_spatial_group_from_rows_joins_first_the_relation_they_bind() {
    let got = from_one_row_beside_a_hub(&format!("{GEO}sfWithin"));
    assert_eq!(got, each_hub_feature_once());
}

// Spec: as above with an ordinary statement `ex:hub ex:p ex:z{i}` in place of the first
// relation: 2,048 rows, the scan the rows don't bind joined after the relation they do.
#[test]
fn a_scan_beside_a_spatial_relation_the_rows_bind_joins_after_it() {
    let got = from_one_row_beside_a_hub(&format!("{EX}p"));
    assert_eq!(got, each_hub_feature_once());
}
