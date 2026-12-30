use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql_syntax::{
    algebra::{Expression, GraphPattern},
    visit::Node,
};

const E: &str = "http://e/";

thread_local! {
    /// The steps [`list`] took along lists on this thread.
    pub(super) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn engine_of(turtle: &str) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(turtle.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// Spec: searches beside a statement that nothing in the data matches have no solution, over the same names as
/// where something does (SPARQL 1.1 §18.3, a basic graph pattern): also beside rows found before, and where a
/// condition holds one of their names to another. `:p` isn't in the data, or stands on another node only.
#[test]
fn searches_beside_a_statement_without_a_match_keep_their_names() {
    let labels = ":a :label \"alpha\" . :b :label \"beta\" . :c :label \"alpha\" ; :q :a .";
    let text = format!(
        "PREFIX : <{E}> PREFIX text: <http://jena.apache.org/text#> SELECT * {{ VALUES ?x {{ :a :c }}
         ?x text:query \"alpha\" . ?y text:query \"beta\" . ?x :p ?m . ?y :p ?n . ?n :of ?o }}"
    );
    let query = crate::compat::parse_query(&text, None).unwrap();
    let pattern = crate::native::pattern_and_form(&query).0;
    let bgp = pattern.find_local(|node| match node {
        Node::Pattern(GraphPattern::Bgp { patterns }) => Some(patterns.clone()),
        _ => None,
    });
    let bgp = bgp.expect("the group's triples");
    let values = pattern.find_local(|node| match node {
        Node::Pattern(values @ GraphPattern::Values { .. }) => Some(values.clone()),
        _ => None,
    });
    let values = values.expect("the rows before");
    let (m, n) = (Variable::new_unchecked("m"), Variable::new_unchecked("n"));
    let same = names::hold(&n, Expression::Variable(m.clone()));
    let found = |stated: &str, seeded: bool, held: bool| {
        let engine = engine_of(&format!("@prefix : <{E}> . {labels} {stated}"));
        let (snapshot, options) = (engine.snapshot(), crate::QueryOptions::default());
        let ctx = Context::new(&snapshot, &options, None, None);
        let read = |rows: NativeResult<Solutions>| rows.map_err(crate::QueryEvaluationError::from);
        let seed = seeded.then(|| read(ctx.eval(&values)).unwrap());
        let mut filters = Vec::from_iter(held.then(|| (&same, vec![n.clone(), m.clone()])));
        let parts = split(&bgp).expect("two searches");
        let found = read(ctx.searched(parts, seed, &mut filters)).unwrap();
        assert!(filters.is_empty(), "each condition is done");
        let mut names: Vec<String> = found.vars.iter().map(|v| v.as_str().to_owned()).collect();
        names.sort();
        (found.table.len(), names)
    };
    let all = ":a :p :m . :b :p :m . :m :of :o .";
    for (seeded, held) in [(false, false), (true, false), (false, true), (true, true)] {
        let (rows, names) = found(all, seeded, held);
        assert_eq!(rows, 1, "stated, seeded={seeded}, held={held}");
        for less in ["", ":a :p :m . :b :p :m .", ":c :p :m . :m :of :o ."] {
            let got = found(less, seeded, held);
            assert_eq!(
                got,
                (0, names.clone()),
                "{less:?}, seeded={seeded}, held={held}"
            );
        }
    }
}

/// Whether `pattern` has a triple pattern with a variable predicate.
fn variable_predicate(pattern: &GraphPattern) -> bool {
    pattern.find(&mut |node| {
        matches!(
            node,
            Node::Pattern(GraphPattern::Bgp { patterns })
                if patterns.iter().any(|t| matches!(t.predicate, NamedNodePattern::Variable(_)))
        )
    })
}

/// The pattern of the first `EXISTS` in `pattern`.
fn exists_in(pattern: &GraphPattern) -> Option<&GraphPattern> {
    pattern.find_local(|node| match node {
        Node::Expression(Expression::Exists(inner)) => Some(&**inner),
        _ => None,
    })
}

/// Spec: a query without a search is evaluated in the mode its parsed pattern gives,
/// whatever OWL 2 QL rewriting adds before the evaluation reads it (the store's route).
/// Sixteen arms of a union each spend one of the questions the rewriting may ask of the
/// data, so the last arm's witness is folded unasked, and the bag form copies that arm, its
/// variable predicate included, into a `NOT EXISTS`. That copy is joined, never put in per
/// value, so the prepared query is planned as the parsed one is.
#[test]
fn a_query_without_a_search_is_planned_after_ql_preparation() {
    let mut turtle = format!(
        "@prefix : <{E}> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom owl:Thing ] .
         :t a :C ; :r :w . :x :t :y .\n"
    );
    let mut arms = Vec::new();
    for k in 0..16 {
        turtle.push_str(&format!(
            ":D{k} rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :q{k} ; owl:someValuesFrom owl:Thing ] .
             :d{k} a :D{k} .\n"
        ));
        arms.push(format!("{{ :d{k} :q{k} ?z . ?s :absent ?o }}"));
    }
    arms.push("{ :t :r ?anon . ?p :r ?anon . ?s ?p ?o }".to_owned());
    let text = format!(
        "PREFIX : <{E}> SELECT ?s ?o WHERE {{ {} }}",
        arms.join(" UNION ")
    );
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query(&text)
        .unwrap();
    let engine = engine_of(&turtle);
    let options = crate::QueryOptions {
        ql: Some(std::sync::Arc::new(crate::ql::QlRewriting::new(
            crate::ql::Closure { lists: true },
        ))),
        ..crate::QueryOptions::default()
    };
    let (prepared, _) =
        crate::native::prepare_ql_query(&engine.snapshot(), &query, &options).unwrap();
    let (parsed, _) = crate::native::pattern_and_form(&query);
    let (prepared, _) = crate::native::pattern_and_form(&prepared);
    assert!(exists_in(parsed).is_none(), "the query has no EXISTS");
    assert!(
        prepared.find(&mut |node| matches!(
            node,
            Node::Expression(Expression::Exists(copy)) if variable_predicate(copy)
        )),
        "a NOT EXISTS of the bag form copies the variable predicate: {prepared:?}"
    );
    assert!(!as_written(parsed, &options), "parsed");
    // The store evaluates the prepared query with the rewriting done, so off.
    let evaluated = crate::QueryOptions {
        ql: None,
        ..options
    };
    assert!(!as_written(prepared, &evaluated), "prepared: {prepared:?}");
}

/// Of `SELECT * { ex:x ex:v ?p . BIND(1 AS ?k) FILTER EXISTS { body } }`: its `EXISTS`'s
/// pattern as parsed, where the mode is decided; the query's pattern; and the `EXISTS`'s
/// pattern as evaluation reads it, after preparation's rewrites.
fn exists_of(engine: &Engine, body: &str) -> (GraphPattern, GraphPattern, GraphPattern) {
    let text = format!(
        "PREFIX ex: <{E}> SELECT * {{ ex:x ex:v ?p . BIND(1 AS ?k) FILTER EXISTS {body} }}"
    );
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    let (pattern, _) = crate::native::pattern_and_form(&query);
    let inner = exists_in(pattern).expect("the EXISTS").clone();
    let (evaluated, _) = crate::native::preparation::semantic_pattern(
        &engine.snapshot(),
        &query,
        &crate::QueryOptions::default(),
        &mut Vec::new(),
    )
    .unwrap();
    let evaluated = exists_in(&evaluated).expect("the evaluated EXISTS").clone();
    (inner, pattern.clone(), evaluated)
}

/// `pattern` below the filters at its top, as `exists` evaluates it.
fn below_filters(mut pattern: &GraphPattern) -> &GraphPattern {
    while let GraphPattern::Filter { inner, .. } = pattern {
        pattern = inner;
    }
    pattern
}

/// Spec: an `EXISTS` the rule leaves out (`joined`, decided on the parsed pattern) is one
/// evaluation joins, whatever its rows bind: each construct the rule allows, and their
/// nestings, as preparation's rewrites leave it, below any top filters, passes
/// `exists::correlation_safe` for every set of row variables. And an `EXISTS` evaluation
/// puts values in per value, which some row makes unsafe, still counts: a subquery with a
/// `LIMIT`; an `OPTIONAL`, `MINUS`, inner `FILTER` or `BIND` reading the row; a triple term
/// with variables in a union or under `GRAPH`, which preparation takes apart into a `BIND`
/// and a `FILTER` below the top. With OWL 2 QL rewriting on, which reshapes an `EXISTS`
/// after the mode is decided, every `EXISTS` a value may be put in counts. A change to
/// either definition, or a rewrite, that breaks this inclusion fails here.
#[test]
fn an_exists_the_rule_leaves_out_is_one_evaluation_joins() {
    let names = ["s", "p", "o", "g", "z", "k", "x", "tag", "a"];
    let rows: Vec<Vec<Variable>> = (0..1u32 << names.len())
        .map(|set| {
            (0..names.len())
                .filter(|i| set & (1 << i) != 0)
                .map(|i| Variable::new_unchecked(names[i]))
                .collect()
        })
        .collect();
    let engine = engine_of("");
    let options = crate::QueryOptions::default();
    let ql = crate::QueryOptions {
        ql: Some(std::sync::Arc::new(crate::ql::QlRewriting::new(
            crate::ql::Closure { lists: true },
        ))),
        ..crate::QueryOptions::default()
    };
    for body in [
        "{ ?s ?p ?o }",
        "{ ?s ex:r+ ?o }",
        "{ VALUES (?s ?o) { (ex:a ex:b) } }",
        "{ { ?s ?p ?o } UNION { ?o ?p ?s } }",
        "{ GRAPH ?g { ?s ?p ?o } }",
        "{ ?s ?p ?o . ?o ex:r* ?z }",
        "{ GRAPH ?g { { ?s ?p ?o } UNION { VALUES ?o { 1 } } } ?s ex:r ?z }",
        "{ ?s ?p ?o FILTER(?k = 1) }",
        "{ ?s ?p ?o FILTER(?k = 1) FILTER(?o != ?s) }",
        "{ ?s ?p <<( ex:a ex:b ex:c )>> }",
    ] {
        let (inner, query, evaluated) = exists_of(&engine, body);
        assert!(joined(&inner), "left out: {body}");
        for row in &rows {
            assert!(
                crate::native::exists::correlation_safe(below_filters(&evaluated), row),
                "{body} joins with the row {row:?}: {evaluated:?}"
            );
        }
        assert!(!as_written(&query, &options), "planned: {body}");
        assert_eq!(
            as_written(&query, &ql),
            variable_predicate(&inner),
            "with QL on: {body}"
        );
    }
    for body in [
        "{ SELECT ?p ?s WHERE { ?s ?p \"one\" } LIMIT 1 }",
        "{ VALUES ?tag { 1 } OPTIONAL { ?s ?p \"one\" } FILTER(BOUND(?s)) }",
        "{ ?o ex:r ?z MINUS { ?s ?p ?o } }",
        "{ ?o ex:r ?z { ?s ?p ?o FILTER(?k = 1) } }",
        "{ BIND(?k AS ?q) ?s ?p ?q }",
        "{ { ?s ?p <<( ?a ex:b ?a )>> } UNION { ?s ?p ?o } }",
        "{ GRAPH ?g { ?s ?p <<( ?a ex:b ?a )>> } }",
    ] {
        let (inner, query, evaluated) = exists_of(&engine, body);
        assert!(!joined(&inner), "counted: {body}");
        assert!(
            rows.iter()
                .any(|row| !crate::native::exists::correlation_safe(
                    below_filters(&evaluated),
                    row
                )),
            "{body} is put in per value for some row: {evaluated:?}"
        );
        assert!(as_written(&query, &options), "as written: {body}");
        assert!(as_written(&query, &ql), "as written with QL on: {body}");
    }
    // A triple term with variables counts wherever it stands: alone at the top, its
    // rewrite's `FILTER` is a top one and the `EXISTS` is still joined, but the rule
    // decides before the rewrite and doesn't follow it.
    let (inner, query, _) = exists_of(&engine, "{ ?s ?p <<( ?a ex:b ?a )>> }");
    assert!(!joined(&inner), "an open triple term counts");
    assert!(
        as_written(&query, &options),
        "as written beside an open triple term"
    );
}

#[test]
fn split_returns_none_for_plain_bgp_and_preserves_search_vocabularies() {
    use nrese_sparql_syntax::{Query, algebra::GraphPattern};

    let bgp = |sparql: &str| {
        let Query::Select { pattern, .. } = crate::compat::parse_query(sparql, None).unwrap()
        else {
            panic!("expected SELECT");
        };
        let GraphPattern::Project { inner, .. } = pattern else {
            panic!("expected Project");
        };
        let GraphPattern::Bgp { patterns } = *inner else {
            panic!("expected Bgp");
        };
        patterns
    };

    assert!(split(&bgp("SELECT ?n WHERE { <http://e/u1> <http://e/name> ?n }")).is_none());
    assert!(
        split(&bgp(
            "SELECT ?u ?t WHERE { <http://e/p1> <http://e/author> ?u ; <http://e/tag> ?t }"
        ))
        .is_none()
    );
    // A bds:relevance without bds:search is not a search.
    assert!(
        split(&bgp("PREFIX bds: <http://www.bigdata.com/rdf/search#> \
             SELECT ?o ?s WHERE { ?o bds:relevance ?s }"))
        .is_none()
    );
    let (bds_searches, bds_rest, bds_private) = split(&bgp(
        "PREFIX bds: <http://www.bigdata.com/rdf/search#> \
         SELECT ?s ?o ?r WHERE { ?o bds:search \"bridge\" ; bds:relevance ?r . ?s <http://e/l> ?o }",
    ))
    .expect("bds search");
    assert_eq!(bds_searches.len(), 1);
    assert_eq!(bds_rest.len(), 1);
    assert!(bds_private.is_empty(), "{bds_private:?}");

    let (jena_searches, jena_rest, jena_private) =
        split(&bgp("PREFIX text: <http://jena.apache.org/text#> \
         SELECT ?s WHERE { ?s text:query \"bridge\" }"))
        .expect("jena search");
    assert_eq!(jena_searches.len(), 1);
    // What joins the literal to its subject is the search's own, not the query's.
    assert!(jena_rest.is_empty(), "{jena_rest:?}");
    // The literal and the property, neither named.
    assert_eq!(jena_private.len(), 2, "{jena_private:?}");

    let (luc_searches, luc_rest, luc_private) =
        split(&bgp("PREFIX luc: <http://www.ontotext.com/owlim/lucene#> \
         SELECT ?s ?r WHERE { ?s luc:anyIndex \"bridge\" ; luc:score ?r }"))
        .expect("luc search");
    assert_eq!(luc_searches.len(), 1);
    assert!(luc_rest.is_empty(), "{luc_rest:?}");
    assert_eq!(luc_private.len(), 2, "{luc_private:?}");
}

/// Spec: options are put behind their searches in time that grows with the query: a list beside two
/// searches is no one's node, so nothing walks it for each of its items.
#[test]
fn a_list_beside_two_searches_is_not_walked_for_each_item() {
    let engine = engine_of(&format!(
        "@prefix : <{E}> . :a :label \"alpha\", \"beta\" ."
    ));
    let text = format!(
        "PREFIX : <{E}> PREFIX luc: <http://www.ontotext.com/owlim/lucene#>
         SELECT * {{ VALUES (?x ?y) {{ (:a :a) }} LATERAL {{
         ?x luc:idx \"alpha\" . ?y luc:idx \"beta\" . ({}) :p ?z }} }}",
        "1 ".repeat(50)
    );
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query(&text)
        .unwrap();
    STEPS.set(0);
    let snapshot = engine.snapshot();
    let answer = crate::evaluate_query(&snapshot, &query, &Default::default()).unwrap();
    let crate::QueryResults::Solutions(rows) = answer else {
        panic!("solutions")
    };
    assert_eq!(rows.count(), 0);
    let steps = STEPS.get();
    assert!(steps <= 100, "{steps} steps for 50 items");
}
