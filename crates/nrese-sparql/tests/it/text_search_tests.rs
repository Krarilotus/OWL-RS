//! Full-text search with Blazegraph's `bds:` vocabulary (native/search.rs): what matches,
//! relevance and rank, the options, the graph a pattern reads, and literals that the data
//! no longer uses.

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{
    GraphAccess, GraphPatterns, QueryOptions, QueryResults, evaluate_query, explain_query,
};
use nrese_sparql_syntax::SparqlParser;

use crate::native_differential_tests::Rng;

const EX: &str = "http://example.com/";
const PREFIXES: &str = "PREFIX bds: <http://www.bigdata.com/rdf/search#> \
                        PREFIX text: <http://jena.apache.org/text#> \
                        PREFIX luc: <http://www.ontotext.com/owlim/lucene#> \
                        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
                        PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
                        PREFIX ex: <http://example.com/> ";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

fn engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let label = NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#label");
    for (subject, text, graph) in [
        ("bridge", Literal::new_simple_literal("Tower Bridge"), None),
        (
            "tower",
            Literal::new_language_tagged_literal_unchecked("Tower of London", "en"),
            None,
        ),
        (
            "bells",
            Literal::new_simple_literal("Bridge, bridge and more bridges"),
            None,
        ),
        (
            "museum",
            Literal::new_simple_literal("British Museum"),
            None,
        ),
        (
            "hidden",
            Literal::new_simple_literal("A bridge in another graph"),
            Some("g"),
        ),
    ] {
        let graph: GraphName = match graph {
            Some(g) => ex(g).into(),
            None => GraphName::DefaultGraph,
        };
        tx.insert(Quad::new(ex(subject), label.clone(), Term::from(text), graph).as_ref());
    }
    // A literal the data used once: in the dictionary, but no statement has it now.
    let gone = Quad::new(
        ex("gone"),
        label.clone(),
        Literal::new_simple_literal("London bridge is falling down"),
        GraphName::DefaultGraph,
    );
    tx.insert(gone.as_ref());
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    tx.remove(gone.as_ref());
    tx.commit().unwrap();
    engine
}

fn rows(engine: &Engine, query: &str, options: &QueryOptions) -> Vec<Vec<String>> {
    let text = format!("{PREFIXES}{query}");
    let query = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    let snapshot = engine.snapshot();
    assert_eq!(
        explain_query(&snapshot, &query, options).unwrap().executor,
        "native"
    );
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

#[test]
fn search_ranks_and_joins() {
    let engine = engine();
    let plain = QueryOptions::default();
    // Any word; best first; the literal of another graph and the unused one are not found.
    let found = rows(
        &engine,
        "SELECT ?s ?rank WHERE { ?o bds:search \"bridge\" ; bds:rank ?rank . ?s rdfs:label ?o } ORDER BY ?rank",
        &plain,
    );
    assert_eq!(
        found,
        [["bells", "1"], ["bridge", "2"]].map(|r| r.map(str::to_owned).to_vec())
    );
    // Relevance: the best is 1, the others less.
    let scored = rows(
        &engine,
        "SELECT ?o ?score WHERE { ?o bds:search \"tower bridge\" ; bds:relevance ?score } ORDER BY DESC(?score)",
        &plain,
    );
    assert_eq!(scored.len(), 3);
    assert_eq!(scored[0][0], "Tower Bridge");
    assert_eq!(scored[0][1].parse::<f64>().unwrap(), 1.0);
    assert!(scored[2][1].parse::<f64>().unwrap() < 1.0);
    // Every word; a prefix; language-tagged literals; case.
    let all = rows(
        &engine,
        "SELECT ?o WHERE { ?o bds:search \"tower bridge\" ; bds:matchAllTerms \"true\" }",
        &plain,
    );
    assert_eq!(all, [vec!["Tower Bridge".to_owned()]]);
    let prefixed = rows(
        &engine,
        "SELECT ?s WHERE { ?o bds:search \"brit*\" . ?s rdfs:label ?o }",
        &plain,
    );
    assert_eq!(prefixed, [vec!["museum".to_owned()]]);
    let tagged = rows(
        &engine,
        "SELECT ?s WHERE { ?o bds:search \"LONDON\" . ?s rdfs:label ?o }",
        &plain,
    );
    assert_eq!(tagged, [vec!["tower".to_owned()]]);
    // Rank limits and the least relevance.
    let top = rows(
        &engine,
        "SELECT ?o WHERE { ?o bds:search \"bridge\" ; bds:maxRank \"1\" }",
        &plain,
    );
    assert_eq!(top.len(), 1);
    let second = rows(
        &engine,
        "SELECT ?o WHERE { ?o bds:search \"bridge\" ; bds:minRank \"2\" }",
        &plain,
    );
    assert_eq!(second, [vec!["Tower Bridge".to_owned()]]);
    let relevant = rows(
        &engine,
        "SELECT ?o WHERE { ?o bds:search \"tower bridge\" ; bds:minRelevance \"0.99\" }",
        &plain,
    );
    assert_eq!(relevant, [vec!["Tower Bridge".to_owned()]]);
    // In a named graph, and in the merge of all graphs.
    let named = rows(
        &engine,
        "SELECT ?s ?g WHERE { GRAPH ?g { ?o bds:search \"bridge\" . ?s rdfs:label ?o } }",
        &plain,
    );
    assert_eq!(named, [vec!["hidden".to_owned(), "g".to_owned()]]);
    let merged = QueryOptions {
        union_default_graph: true,
        ..QueryOptions::default()
    };
    assert_eq!(
        rows(
            &engine,
            "SELECT ?o WHERE { ?o bds:search \"bridge\" }",
            &merged
        )
        .len(),
        3
    );
    // The shortcuts for one pattern don't read the search as a statement.
    assert_eq!(
        rows(
            &engine,
            "SELECT ?o WHERE { ?o bds:search \"bridge\" } LIMIT 5",
            &plain
        )
        .len(),
        2
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT (COUNT(*) AS ?n) WHERE { ?o bds:search \"bridge\" }",
            &plain
        ),
        [vec!["2".to_owned()]]
    );
    // Nothing matches: no rows, and no error.
    assert!(
        rows(
            &engine,
            "SELECT ?o WHERE { ?o bds:search \"zebra\" }",
            &plain
        )
        .is_empty()
    );
}

/// The matches start the joins: the label pattern is probed per match, not read whole.
#[test]
fn search_results_seed_the_joins() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let label = NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#label");
    for i in 0..5000 {
        let text = if i == 4321 {
            "needle".to_owned()
        } else {
            format!("hay {i}")
        };
        tx.insert(
            Quad::new(
                ex(&format!("s{i}")),
                label.clone(),
                Literal::new_simple_literal(text),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    let text =
        format!("{PREFIXES}SELECT ?s WHERE {{ ?s rdfs:label ?o . ?o bds:search \"needle\" }}");
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let explanation = explain_query(&engine.snapshot(), &query, &QueryOptions::default()).unwrap();
    let steps: Vec<(&str, u64)> = explanation
        .steps
        .iter()
        .map(|s| (s.operator.as_str(), s.rows))
        .collect();
    assert!(
        steps.contains(&("text search", 1)) && steps.contains(&("index join", 1)),
        "{steps:?}"
    );
    assert_eq!(explanation.rows, 1);
}

fn sorted(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    rows.sort();
    rows
}

fn table(rows: &[&[&str]]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| row.iter().map(|v| (*v).to_owned()).collect())
        .collect()
}

/// `bds:stem`: words match by their stem in the language given.
#[test]
fn stemmed_search() {
    let engine = engine();
    let plain = QueryOptions::default();
    let query = |stem: &str| {
        sorted(rows(
            &engine,
            &format!("SELECT ?o WHERE {{ ?o bds:search \"bridging\" {stem} }}"),
            &plain,
        ))
    };
    assert!(query("").is_empty());
    assert_eq!(
        query("; bds:stem \"en\""),
        table(&[&["Bridge, bridge and more bridges"], &["Tower Bridge"]])
    );
}

/// Jena's `text:query`: subjects by their literals, with the score and the literal, a
/// property, `AND`, a language, a limit and `NOT`.
#[test]
fn jena_text_query() {
    let engine = engine();
    let plain = QueryOptions::default();
    let query = |q: &str| sorted(rows(&engine, q, &plain));
    // Any property; the literal of another graph and the unused one are not found.
    assert_eq!(
        query("SELECT ?s WHERE { ?s text:query \"bridge\" }"),
        table(&[&["bells"], &["bridge"]])
    );
    // A property, every word, the score.
    assert_eq!(
        query(
            "SELECT ?s ?score WHERE { (?s ?score) text:query (rdfs:label \"tower AND bridge\") }"
        ),
        table(&[&["bridge", "1"]])
    );
    // The literal, in a language; another language finds nothing.
    assert_eq!(
        query(
            "SELECT ?s ?l WHERE { (?s ?score ?l) text:query (rdfs:label \"london\" \"lang:en\") }"
        ),
        table(&[&["tower", "Tower of London"]])
    );
    assert!(query("SELECT ?s WHERE { ?s text:query (\"tower\" \"lang:de\") }").is_empty());
    // A limit on the matched literals; a property the labels don't have.
    assert_eq!(
        query("SELECT ?s WHERE { ?s text:query (\"bridge\" 1) }").len(),
        1
    );
    assert!(query("SELECT ?s WHERE { ?s text:query (ex:other \"bridge\") }").is_empty());
    // NOT excludes a word; fuzzy words; a prefix; joins with the rest of the pattern.
    assert_eq!(
        query("SELECT ?s WHERE { ?s text:query \"tower NOT bridge\" }"),
        table(&[&["tower"]])
    );
    assert_eq!(
        query("SELECT ?s WHERE { ?s text:query \"brigde~1\" }"),
        table(&[&["bells"], &["bridge"]])
    );
    assert_eq!(
        query("SELECT ?s WHERE { ?s text:query \"brit*\" ; rdfs:label ?l }"),
        table(&[&["museum"]])
    );
}

/// GraphDB's legacy Lucene predicates: resources by their literals, and the score.
#[test]
fn graphdb_lucene_predicates() {
    let engine = engine();
    let plain = QueryOptions::default();
    let query = |q: &str| sorted(rows(&engine, q, &plain));
    assert_eq!(
        query("SELECT ?x WHERE { ?x luc:labels \"bridge\" }"),
        table(&[&["bells"], &["bridge"]])
    );
    assert_eq!(
        query("SELECT ?x ?s WHERE { ?x luc:labels \"tower AND bridge\" ; luc:score ?s }"),
        table(&[&["bridge", "1"]])
    );
}

/// `text:query`'s limit counts the literals of its property: a literal of another
/// property that ranks higher ("bridge" three times in three words, BM25) takes none of
/// the limit, so `(rdfs:label "bridge" 1)` finds the one label that matches.
#[test]
fn jena_limit_counts_the_property_literals_only() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let rdfs = |local: &str| {
        NamedNode::new_unchecked(format!("http://www.w3.org/2000/01/rdf-schema#{local}"))
    };
    for (subject, property, text) in [
        ("note", "comment", "bridge bridge bridge"),
        ("span", "label", "the old bridge over the river"),
    ] {
        tx.insert(
            Quad::new(
                ex(subject),
                rdfs(property),
                Literal::new_simple_literal(text),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    let plain = QueryOptions::default();
    assert_eq!(
        rows(
            &engine,
            "SELECT ?s WHERE { ?s text:query (rdfs:label \"bridge\" 1) }",
            &plain
        ),
        table(&[&["span"]])
    );
    // Without a property, the comment ranks first and the limit keeps it.
    assert_eq!(
        rows(
            &engine,
            "SELECT ?s WHERE { ?s text:query (\"bridge\" 1) }",
            &plain
        ),
        table(&[&["note"]])
    );
}

/// How long the cyclic lists below may take before the test calls them hung: a bound
/// that contains a walk unable to finish, not a measurement.
const CYCLE_HANG: std::time::Duration = std::time::Duration::from_secs(2);

/// A cyclic RDF list (`_:a rdf:rest _:a`) as `text:query`'s subject or object is not an
/// argument list, as a list without `rdf:nil` isn't: the pattern is read as written and
/// finds nothing here, instead of walking the cycle forever.
#[test]
fn cyclic_text_query_lists_answer() {
    let queries = [
        "SELECT ?s WHERE { ?s text:query _:a . _:a rdf:first \"bridge\" ; rdf:rest _:a }",
        "SELECT ?s WHERE { ?s text:query _:a .          _:a rdf:first rdfs:label ; rdf:rest _:b . _:b rdf:first \"bridge\" ; rdf:rest _:a }",
        "SELECT ?s WHERE { _:l text:query \"bridge\" . _:l rdf:first ?s ; rdf:rest _:l }",
    ];
    // Each list on a thread of its own, so that one that hangs doesn't hide the others.
    let answers: Vec<_> = queries
        .iter()
        .map(|query| {
            let (send, receive) = std::sync::mpsc::channel();
            let query =
                format!("PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> {query}");
            std::thread::spawn(move || {
                let _ = send.send(rows(&engine(), &query, &QueryOptions::default()));
            });
            receive
        })
        .collect();
    let failures: Vec<String> = answers
        .into_iter()
        .enumerate()
        .filter_map(|(case, receive)| match receive.recv_timeout(CYCLE_HANG) {
            Ok(answer) if answer.is_empty() => None,
            Ok(answer) => Some(format!("cyclic list {case}: {answer:?}")),
            Err(e) => Some(format!("cyclic list {case}: no answer ({e})")),
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A search under `GRAPH ?g` matches only literals of the named graphs the query's dataset
/// has (SPARQL 1.1 §13.3, §18.6): those `FROM NAMED` lists, and of those only the graphs its
/// reader may read (`QueryOptions::access`: the others are absent). One row each, every row
/// reported: the reader of every graph (a guard), a reader who may not read `g`, one who
/// may, and `FROM NAMED` naming another graph or `g`.
#[test]
fn a_graph_search_matches_only_the_datasets_named_graphs() {
    let engine = engine();
    let reader = |graphs: &[&str]| QueryOptions {
        access: Some(std::sync::Arc::new(GraphAccess {
            patterns: GraphPatterns {
                default_graph: true,
                graphs: graphs.iter().map(|g| format!("{EX}{g}")).collect(),
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        })),
        ..QueryOptions::default()
    };
    let search = |from: &str| {
        format!("SELECT ?o {from} WHERE {{ GRAPH ?g {{ ?o bds:search \"bridge\" }} }}")
    };
    let hidden = table(&[&["A bridge in another graph"]]);
    let rows_of = [
        (
            "every graph",
            search(""),
            QueryOptions::default(),
            hidden.clone(),
        ),
        ("g unreadable", search(""), reader(&[]), table(&[])),
        ("g readable", search(""), reader(&["g"]), hidden.clone()),
        (
            "FROM NAMED another graph",
            search("FROM NAMED <http://example.com/other>"),
            QueryOptions::default(),
            table(&[]),
        ),
        (
            "FROM NAMED g",
            search("FROM NAMED <http://example.com/g>"),
            QueryOptions::default(),
            hidden,
        ),
    ];
    let mut failed = Vec::new();
    for (name, query, options, want) in rows_of {
        let got = sorted(rows(&engine, &query, &options));
        if got != want {
            failed.push(format!("{name}: got {got:?}, want {want:?}"));
        }
    }
    assert!(
        failed.is_empty(),
        "{} rows failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// Another store's name for the default graph (`urn:x-arq:DefaultGraph`, rdflib's
/// `urn:x-rdflib:default`; `compat`) reads the store's default graph only for a reader
/// who may read it: for one who may not, the graph is absent from its dataset
/// (SPARQL 1.1 §13.3), as an unreadable named graph is, whatever reads it (a search,
/// `text:query`, a sub-select, nested under `GRAPH ?g`, a vector search). The fixture's
/// default graph alone holds `British Museum`. Rows: two guards (every graph; a reader
/// of the default graph), then a reader of `g` alone through each path. Every row
/// reported.
#[test]
fn default_graph_aliases_respect_reader_scope() {
    let engine = engine();
    let reader = |default_graph: bool| QueryOptions {
        access: Some(std::sync::Arc::new(GraphAccess {
            patterns: GraphPatterns {
                graphs: vec![format!("{EX}g")],
                default_graph,
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        })),
        ..QueryOptions::default()
    };
    let museum = table(&[&["British Museum"]]);
    let in_alias =
        |alias: &str, inner: &str| format!("SELECT ?o WHERE {{ GRAPH <{alias}> {{ {inner} }} }}");
    let search = "?o bds:search \"museum\"";
    let arq = "urn:x-arq:DefaultGraph";
    let rdflib = "urn:x-rdflib:default";
    let rows_of = [
        (
            "every graph",
            in_alias(arq, search),
            QueryOptions::default(),
            museum.clone(),
        ),
        (
            "reader of the default graph",
            in_alias(arq, search),
            reader(true),
            museum.clone(),
        ),
        (
            "arq alias",
            in_alias(arq, search),
            reader(false),
            table(&[]),
        ),
        (
            "rdflib alias",
            in_alias(rdflib, search),
            reader(false),
            table(&[]),
        ),
        (
            "text:query",
            in_alias(arq, "?s text:query \"museum\" ; rdfs:label ?o"),
            reader(false),
            table(&[]),
        ),
        (
            "sub-select",
            in_alias(arq, &format!("{{ SELECT ?o WHERE {{ {search} }} }}")),
            reader(false),
            table(&[]),
        ),
        (
            "under GRAPH ?g",
            format!("SELECT ?o WHERE {{ GRAPH ?g {{ GRAPH <{arq}> {{ {search} }} }} }}"),
            reader(false),
            table(&[]),
        ),
    ];
    let mut failed = Vec::new();
    for (name, query, options, want) in rows_of {
        let got = sorted(rows(&engine, &query, &options));
        if got != want {
            failed.push(format!("{name}: got {got:?}, want {want:?}"));
        }
    }
    // A vector search under the alias: the default graph's vector, for a reader of nothing.
    let vectors = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = vectors.transaction();
    let vector = Literal::new_typed_literal(
        "[1, 0]",
        nrese_rdf::Datatype::new(NamedNode::new_unchecked(nrese_engine::vector::DATATYPE)).unwrap(),
    );
    tx.insert(Quad::new(ex("s"), ex("p"), vector, GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    let nobody = QueryOptions {
        access: Some(std::sync::Arc::new(GraphAccess::default())),
        ..QueryOptions::default()
    };
    let near = format!(
        "SELECT ?v WHERE {{ GRAPH <{arq}> {{ SERVICE <urn:nrese:vector:search> {{ \
         ?v <urn:nrese:vector:near> \"[1, 0]\"^^<{}> ; <urn:nrese:vector:k> 1 ; \
         <urn:nrese:vector:exact> true }} }} }}",
        nrese_engine::vector::DATATYPE
    );
    for (name, options, want) in [
        ("vector, every graph", QueryOptions::default(), 1),
        ("vector, a reader of nothing", nobody, 0),
    ] {
        let got = rows(&vectors, &near, &options).len();
        if got != want {
            failed.push(format!("{name}: got {got} rows, want {want}"));
        }
    }
    assert!(
        failed.is_empty(),
        "{} rows failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// An engine with these Turtle statements.
fn engine_of(turtle: &str) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in nrese_rdf_io::RdfParser::from_format(nrese_rdf_io::RdfFormat::Turtle)
        .for_reader(turtle.as_bytes())
    {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// The query's answers, optimised and as written; each must be `want`.
fn answers_as_written(engine: &Engine, shape: &str, query: &str, want: &[&[&str]]) {
    answers_as_written_with(engine, shape, query, QueryOptions::default(), want);
}

/// [`answers_as_written`] with these options besides.
fn answers_as_written_with(
    engine: &Engine,
    shape: &str,
    query: &str,
    mut options: QueryOptions,
    want: &[&[&str]],
) {
    for written in [false, true] {
        options.as_written = written;
        let got = sorted(rows(engine, query, &options));
        assert_eq!(got, table(want), "{shape}, as_written={written}: {query}");
    }
}

/// Spec: a search is read within the group it is written in (`search`), so a query
/// holding one gives the answers its groups give as written: a `bds:` option in another
/// group is a statement no data has, and a Jena call without a literal is read as
/// statements. Each shape below is one the planner could otherwise rewrite.
#[test]
fn a_query_holding_a_search_answers_as_its_groups_are_written() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         ex:a rdfs:label \"alpha one\" . ex:b rdfs:label \"alpha two\" .
         ex:t <http://jena.apache.org/text#query> ex:o . ex:m ex:p ex:n .",
    );
    let none: &[&[&str]] = &[];
    for (shape, query, want) in [
        (
            "groups across a VALUES, an option apart",
            "SELECT ?o ?r { { ?o bds:search \"alpha\" } VALUES ?x { 1 } { ?o bds:relevance ?r } }",
            none,
        ),
        (
            "groups across a VALUES, a Jena call apart",
            "SELECT ?s ?t { { ?s text:query \"alpha\" } VALUES ?x { 1 } { ?t text:query [] } }",
            &[&["a", "t"], &["b", "t"]],
        ),
        (
            "an ordered subquery first, an option apart",
            "SELECT ?o ?r { { SELECT ?k { VALUES ?k { 1 } } ORDER BY ?k } \
             { ?o bds:search \"alpha\" } { ?o bds:relevance ?r } }",
            none,
        ),
        (
            "a SERVICE between the groups",
            "SELECT ?o ?r { { ?o bds:search \"alpha\" } SERVICE SILENT ?e { ?a ?b ?c } \
             { ?o bds:relevance ?r } }",
            none,
        ),
        (
            "a path between the groups",
            "SELECT ?s ?t ?x ?y { { ?s text:query \"alpha\" } ?x ex:p+ ?y . { ?t text:query [] } }",
            &[&["a", "t", "m", "n"], &["b", "t", "m", "n"]],
        ),
        (
            "a path from the search's subject",
            "SELECT ?s ?t ?x { { ?s text:query \"alpha\" } ?s ex:p* ?x . { ?t text:query [] } }",
            &[&["a", "t", "a"], &["b", "t", "b"]],
        ),
    ] {
        answers_as_written(&engine, shape, query, want);
    }
    // One pattern whose second Jena call has no literal, so it is read as statements:
    // no statement has `text:query "alpha"`, so there is no group to count.
    let grouped = engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         ex:a rdfs:label \"alpha one\" ; ex:p ex:u .
         ex:u <http://jena.apache.org/text#query> \"x1\", \"x2\", \"x3\", \"x4\", \"x5\",
             \"x6\", \"x7\", \"x8\", \"x9\", \"x10\" .",
    );
    let query = "SELECT ?s (COUNT(?v) AS ?n) WHERE { ?s text:query \"alpha\" . ?s ex:p ?t . \
                 ?t text:query ?v } GROUP BY ?s";
    answers_as_written(&grouped, "a grouped pattern", query, none);
}

/// Spec: a query holding a search is evaluated as written, and a query without one keeps
/// its plan: here join-groups still makes one pattern of two plain groups.
#[test]
fn only_a_query_holding_a_search_is_evaluated_as_written() {
    let engine = engine();
    let rewrites = |query: &str| {
        let text = format!("{PREFIXES}{query}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        explain_query(&engine.snapshot(), &query, &QueryOptions::default())
            .unwrap()
            .rewrites
    };
    let plain = "SELECT * { { ?s rdfs:label ?o } VALUES ?x { 1 } { ?s ex:p ?u } }";
    assert_eq!(rewrites(plain), ["join-groups"], "{plain}");
    let search = "SELECT * { { ?o bds:search \"alpha\" } VALUES ?x { 1 } { ?s rdfs:label ?o } }";
    assert!(rewrites(search).is_empty(), "{search}");
}

/// One label, "alpha one", and no `bds:` statement.
fn alpha_engine() -> Engine {
    engine_of(
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         <http://example.com/a> rdfs:label \"alpha one\" .",
    )
}

/// The number of `query`'s answers.
fn count(engine: &Engine, query: &nrese_sparql_syntax::Query, options: &QueryOptions) -> usize {
    match evaluate_query(&engine.snapshot(), query, options).unwrap() {
        QueryResults::Solutions(solutions) => solutions.count(),
        _ => panic!("solutions"),
    }
}

fn parsed(query: &str) -> nrese_sparql_syntax::Query {
    let text = format!("{PREFIXES}{query}");
    SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// Spec: a search whose literal `pre_bound` puts in is read within its group as a written
/// one is: the `bds:` option in the other group is a statement no data has, so no answer.
#[test]
fn a_pre_bound_search_keeps_its_groups() {
    let values = std::collections::HashMap::from([(
        nrese_rdf::Variable::new_unchecked("q"),
        Term::from(Literal::new_simple_literal("alpha")),
    )]);
    let options = QueryOptions {
        pre_bound: Some(std::sync::Arc::new(values)),
        ..QueryOptions::default()
    };
    let query = "SELECT ?o ?r { { ?o bds:search ?q } VALUES ?x { 1 } { ?o bds:relevance ?r } }";
    let found = count(&alpha_engine(), &parsed(query), &options);
    assert_eq!(found, 0, "{query}");
}

/// Spec: a search whose literal a `LATERAL`'s binding puts in is read within its group as
/// a written one is: the `bds:` option in the other group matches nothing, so no answer.
#[test]
fn a_search_bound_by_a_lateral_keeps_its_groups() {
    let query = "SELECT ?o ?r { VALUES ?q { \"alpha\" } \
                 LATERAL { { ?o bds:search ?q } VALUES ?x { 1 } { ?o bds:relevance ?r } } }";
    let options = QueryOptions::default();
    let found = count(&alpha_engine(), &parsed(query), &options);
    assert_eq!(found, 0, "{query}");
}

/// Spec: a SERVICE beside one local input keeps that input's groups apart: the `bds:`
/// option in the second group matches nothing, so no answer. No text writes this input,
/// a join of two groups (the parser makes one group of `{ {A} {B} }`); the algebra does.
#[test]
fn a_service_beside_one_joined_input_keeps_its_groups() {
    use nrese_sparql_syntax::algebra::GraphPattern;
    let mut query = parsed(
        "SELECT ?o ?r { { ?o bds:search \"alpha\" } VALUES ?x { 1 } { ?o bds:relevance ?r } \
         SERVICE SILENT ?e { ?a ?b ?c } }",
    );
    let nrese_sparql_syntax::Query::Select { pattern, .. } = &mut query else {
        panic!("a SELECT")
    };
    let GraphPattern::Project { inner, .. } = pattern else {
        panic!("a projection: {pattern:?}")
    };
    let GraphPattern::Join { inputs } = &mut **inner else {
        panic!("a join: {inner:?}")
    };
    let groups: Vec<GraphPattern> = inputs
        .iter()
        .filter(|input| matches!(input, GraphPattern::Bgp { .. }))
        .cloned()
        .collect();
    let service = inputs.pop().expect("the SERVICE last");
    assert!(matches!(service, GraphPattern::Service { .. }) && groups.len() == 2);
    *inputs = vec![GraphPattern::Join { inputs: groups }, service];
    let options = QueryOptions::default();
    assert_eq!(count(&alpha_engine(), &query, &options), 0, "{query:?}");
}

/// Spec: a search whose predicates a `VALUES` binds before a `LATERAL` is read within its
/// group as a written one is: the `bds:` option in the other group matches nothing, and the
/// Jena call without a literal is read as the one statement stored under `text:query`.
#[test]
fn a_search_whose_predicates_a_values_binds_keeps_its_groups() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         ex:a rdfs:label \"alpha one\" . ex:b rdfs:label \"alpha two\" .
         ex:t <http://jena.apache.org/text#query> ex:o .",
    );
    let option = "SELECT ?o ?r { VALUES (?p ?q) { (bds:search bds:relevance) } \
                  LATERAL { { ?o ?p \"alpha\" } VALUES ?x { 1 } { ?o ?q ?r } } }";
    answers_as_written(&engine, "an option apart", option, &[]);
    let jena = "SELECT ?s ?t { VALUES ?p { text:query } \
                LATERAL { { ?s ?p \"alpha\" } VALUES ?x { 1 } { ?t ?p [] } } }";
    let want: &[&[&str]] = &[&["a", "t"], &["b", "t"]];
    answers_as_written(&engine, "a Jena call apart", jena, want);
}

/// Two labels with "alpha", one statement stored under `text:query`, and statements that
/// name the search predicates as data.
fn named_in_data_engine() -> Engine {
    engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         @prefix bds: <http://www.bigdata.com/rdf/search#> .
         ex:a rdfs:label \"alpha one\" . ex:b rdfs:label \"alpha two\" .
         ex:t <http://jena.apache.org/text#query> ex:o .
         ex:cfg ex:search bds:search ; ex:option bds:relevance .
         ex:jena ex:search <http://jena.apache.org/text#query> .",
    )
}

/// Spec: a search whose predicates are read from the data before a `LATERAL` is read within
/// its group as a written one is: the `bds:` option in the other group matches nothing.
#[test]
fn a_search_whose_predicates_the_data_names_keeps_its_groups() {
    let query = "SELECT ?o ?r { ex:cfg ex:search ?p ; ex:option ?q . \
                 LATERAL { { ?o ?p \"alpha\" } VALUES ?x { 1 } { ?o ?q ?r } } }";
    answers_as_written(&named_in_data_engine(), "an option apart", query, &[]);
}

/// Spec: a Jena search whose predicate is read from the data before a `LATERAL` is read
/// within its group: the call without a literal in the other group is the stored statement.
#[test]
fn a_jena_search_whose_predicate_the_data_names_keeps_its_groups() {
    let query = "SELECT ?s ?t { ex:jena ex:search ?p . \
                 LATERAL { { ?s ?p \"alpha\" } VALUES ?x { 1 } { ?t ?p [] } } }";
    let want: &[&[&str]] = &[&["a", "t"], &["b", "t"]];
    answers_as_written(&named_in_data_engine(), "a Jena call apart", query, want);
}

/// Spec: a search whose predicates are built by an expression before a `LATERAL`, with no
/// search IRI written anywhere, is read within its group: the option apart matches nothing.
#[test]
fn a_search_whose_predicates_an_expression_builds_keeps_its_groups() {
    let query = "SELECT ?o ?r { \
                 BIND(IRI(CONCAT(\"http://www.bigdata.com/rdf/search\", \"#search\")) AS ?p) \
                 BIND(IRI(CONCAT(\"http://www.bigdata.com/rdf/search\", \"#relevance\")) AS ?q) \
                 LATERAL { { ?o ?p \"alpha\" } VALUES ?x { 1 } { ?o ?q ?r } } }";
    answers_as_written(&named_in_data_engine(), "an option apart", query, &[]);
}

/// `QueryOptions` with OWL 2 QL rewriting on.
fn ql_on() -> QueryOptions {
    use nrese_sparql::ql::{Closure, QlRewriting};
    QueryOptions {
        ql: Some(std::sync::Arc::new(QlRewriting::new(Closure {
            lists: true,
        }))),
        ..QueryOptions::default()
    }
}

/// `text:query` is an `ex:C`, and every `ex:C` has an `ex:r` successor; `a` and `b` are
/// labelled "alpha one" and "alpha two", and `c`, labelled "gamma", has one statement
/// under `text:query` itself.
fn ql_engine() -> Engine {
    engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         @prefix owl: <http://www.w3.org/2002/07/owl#> .
         ex:a rdfs:label \"alpha one\" . ex:b rdfs:label \"alpha two\" . ex:c rdfs:label \"gamma\" .
         ex:c <http://jena.apache.org/text#query> \"alpha\" .
         ex:C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:r ; owl:someValuesFrom owl:Thing ] .
         <http://jena.apache.org/text#query> a ex:C .",
    )
}

/// Spec: a search is what the query writes, never what OWL 2 QL rewriting makes. The
/// shared `ex:r` successor makes `?p` `text:query`, and the triple with it still reads the
/// stored statements, as a joined variable predicate does: `c`'s one, not the search's
/// hits `a` and `b`. A search the query writes stays one under the rewriting: "one" is
/// `a`'s.
#[test]
fn a_predicate_ql_rewriting_binds_to_a_search_iri_reads_stored_statements() {
    let engine = ql_engine();
    let query = "SELECT DISTINCT ?s ?p { text:query ex:r ?anon . ?p ex:r ?anon . \
                 ?s ?p \"alpha\" . ?s rdfs:label ?l }";
    let jena = "http://jena.apache.org/text#query";
    answers_as_written_with(
        &engine,
        "bound by the rewriting",
        query,
        ql_on(),
        &[&["c", jena]],
    );
    let written = "SELECT ?s { ?s text:query \"one\" . ?s rdfs:label ?l }";
    answers_as_written_with(&engine, "written", written, ql_on(), &[&["a"]]);
}

/// Spec (SPARQL 1.1 §15.4, §16.2.1, §18.5): beside a search, each stated solution counts, under OWL 2 QL too, where the
/// query asks for a set and something in it counts: an `OFFSET` in an `ASK` or an `EXISTS`, a blank node in a template.
#[test]
fn stated_solutions_beside_a_search_are_counted_under_ql() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         @prefix owl: <http://www.w3.org/2002/07/owl#> .
         ex:C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:E ] .
         ex:p a owl:ObjectProperty ; rdfs:domain ex:D .
         ex:a a ex:D ; rdfs:label \"rare\" . ex:b a ex:D .",
    );
    let snapshot = engine.snapshot();
    let pattern = "?x luc:idx \"rare\" . _:n a ex:D";
    for (text, right) in [
        (format!("ASK {{ {pattern} }} OFFSET 1"), 1),
        (format!("ASK {{ {pattern} }} OFFSET 2"), 0),
        (
            format!(
                "SELECT ?k {{ VALUES ?k {{ 1 }} FILTER EXISTS {{ SELECT ?x {{ {pattern} }} OFFSET 1 }} }}"
            ),
            1,
        ),
        (
            format!("CONSTRUCT {{ [] ex:hit ?x }} WHERE {{ {pattern} }}"),
            2,
        ),
        (
            format!("SELECT DISTINCT ?x {{ SELECT ?x {{ {pattern} }} OFFSET 1 }}"),
            1,
        ),
        (format!("SELECT ?x {{ {pattern} }}"), 2),
    ] {
        for options in [QueryOptions::default(), ql_on()] {
            let ql = options.ql.is_some();
            let got = match evaluate_query(&snapshot, &parsed(&text), &options).unwrap() {
                QueryResults::Boolean(found) => usize::from(found),
                QueryResults::Graph(triples) => triples.count(),
                QueryResults::Solutions(rows) => rows.count(),
            };
            assert_eq!(got, right, "rewriting {ql}: {text}");
        }
    }
}

/// An engine whose `bds:search` and `ex:find`, and `bds:relevance` and `ex:score`, are each
/// one `owl:sameAs` class, the search vocabulary's IRIs the representatives if
/// `search_first` (interned first), else the `ex:` ones. `a` and `b` are labelled
/// "alpha one" and "alpha two", and `c`'s statement `ex:find "gamma"` is held over the
/// class's representative, as a reasoner by representatives leaves it.
fn equal_names_engine(search_first: bool) -> Engine {
    use nrese_engine::EncodedTriple;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let mut id = |iri: &str| tx.intern(NamedNode::new_unchecked(iri).as_ref().into());
    let (search, relevance, find, score) = if search_first {
        let [s, r, f, c] = [
            "http://www.bigdata.com/rdf/search#search",
            "http://www.bigdata.com/rdf/search#relevance",
            "http://example.com/find",
            "http://example.com/score",
        ]
        .map(&mut id);
        (s, r, f, c)
    } else {
        let [f, c, s, r] = [
            "http://example.com/find",
            "http://example.com/score",
            "http://www.bigdata.com/rdf/search#search",
            "http://www.bigdata.com/rdf/search#relevance",
        ]
        .map(&mut id);
        (s, r, f, c)
    };
    let same_as = id("http://www.w3.org/2002/07/owl#sameAs");
    tx.insert_inferred(EncodedTriple::new(find, same_as, search));
    tx.insert_inferred(EncodedTriple::new(score, same_as, relevance));
    let label = NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#label");
    for (subject, text) in [("a", "alpha one"), ("b", "alpha two")] {
        let text = Literal::new_simple_literal(text);
        tx.insert(Quad::new(ex(subject), label.clone(), text, GraphName::DefaultGraph).as_ref());
    }
    let c = tx.intern(ex("c").as_ref().into());
    let gamma = tx.intern(Literal::new_simple_literal("gamma").as_ref().into());
    let representative = if search_first { search } else { find };
    tx.insert_inferred(EncodedTriple::new(c, representative, gamma));
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    engine
}

fn canonical() -> QueryOptions {
    QueryOptions {
        equality_canonical: true,
        ..QueryOptions::default()
    }
}

/// Spec: a predicate whose class's representative is a search predicate is not a search
/// under canonical answers: `ex:find` reads the stored statements of its class, alone (`c`)
/// and beside an option in another group (no `ex:score` statement, so no answer).
#[test]
fn an_alias_of_a_search_predicate_reads_stored_statements() {
    let engine = equal_names_engine(true);
    let alone = "SELECT ?o { ?o ex:find \"gamma\" }";
    answers_as_written_with(&engine, "alone", alone, canonical(), &[&["c"]]);
    let apart = "SELECT ?o ?r { { ?o ex:find \"gamma\" } VALUES ?x { 1 } { ?o ex:score ?r } }";
    answers_as_written_with(&engine, "an option apart", apart, canonical(), &[]);
}

/// Spec: a search written by its own IRI stays a search under canonical answers, whatever
/// its class's representative: here `ex:find`. Its two hits.
#[test]
fn a_written_search_stays_one_under_canonical_names() {
    let engine = equal_names_engine(false);
    let query = "SELECT ?o { ?o bds:search \"alpha\" }";
    let hits: &[&[&str]] = &[&["alpha one"], &["alpha two"]];
    answers_as_written_with(
        &engine,
        "its representative ex:find",
        query,
        canonical(),
        hits,
    );
}

/// Spec: under canonical answers, a search the request puts in stays a search, and the
/// pre-bound value is its class's elsewhere. `?p` is pre-bound to `bds:search`, whose class's
/// representative is `ex:find`: `?o ?p "alpha"` is the search (its two hits), and
/// `sameTerm(?p, ex:find)` holds in a filter, alone (`a` and `b`, by their labels) and beside
/// the search.
#[test]
fn a_pre_bound_search_is_one_and_its_class_s_name_elsewhere() {
    let engine = equal_names_engine(false);
    let search = NamedNode::new_unchecked("http://www.bigdata.com/rdf/search#search");
    let values = std::collections::HashMap::from([(
        nrese_rdf::Variable::new_unchecked("p"),
        Term::from(search),
    )]);
    let options = QueryOptions {
        pre_bound: Some(std::sync::Arc::new(values)),
        ..canonical()
    };
    let hits: &[&[&str]] = &[&["alpha one"], &["alpha two"]];
    for (shape, query, want) in [
        ("the search", "SELECT ?o { ?o ?p \"alpha\" }", hits),
        (
            "its name in a filter",
            "SELECT ?s { ?s rdfs:label ?l FILTER(sameTerm(?p, ex:find)) }",
            &[&["a"], &["b"]],
        ),
        (
            "both",
            "SELECT ?o { ?o ?p \"alpha\" FILTER(sameTerm(?p, ex:find)) }",
            hits,
        ),
    ] {
        answers_as_written_with(&engine, shape, query, options.clone(), want);
    }
}

/// Spec: under canonical answers, a pre-bound blank node whose class's representative is
/// `bds:search` is not a search, as an IRI alias is not: `?s ?p "alpha"` reads stored
/// statements (none has that object), `?s ?p "stored"` reads the class's one (`c`), and in a
/// filter the value is its class's name (`a`, by its label).
#[test]
fn a_pre_bound_blank_node_a_search_names_reads_stored_statements() {
    use nrese_engine::EncodedTriple;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let search = NamedNode::new_unchecked("http://www.bigdata.com/rdf/search#search");
    let node = nrese_rdf::BlankNode::new("search-alias").unwrap();
    let representative = tx.intern(search.as_ref().into());
    let alias = tx.intern(node.as_ref().into());
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let same_as = tx.intern(same_as.as_ref().into());
    tx.insert_inferred(EncodedTriple::new(alias, same_as, representative));
    let label = NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#label");
    let one = Literal::new_simple_literal("alpha one");
    tx.insert(Quad::new(ex("a"), label, one, GraphName::DefaultGraph).as_ref());
    let stored = Literal::new_simple_literal("stored");
    tx.insert(Quad::new(ex("c"), search, stored, GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    let values = std::collections::HashMap::from([(
        nrese_rdf::Variable::new_unchecked("p"),
        Term::from(node),
    )]);
    let options = QueryOptions {
        pre_bound: Some(std::sync::Arc::new(values)),
        ..canonical()
    };
    for (shape, query, want) in [
        ("no search", "SELECT ?s { ?s ?p \"alpha\" }", &[][..]),
        (
            "its stored statement",
            "SELECT ?s { ?s ?p \"stored\" }",
            &[&["c"][..]][..],
        ),
        (
            "its name in a filter",
            "SELECT ?s { ?s rdfs:label ?l FILTER(sameTerm(?p, bds:search)) }",
            &[&["a"][..]][..],
        ),
    ] {
        answers_as_written_with(&engine, shape, query, options.clone(), want);
    }
}

/// `a` and `b` labelled "alpha one" and "alpha two", `c` labelled "gamma" with a statement
/// under each search predicate whose object is "alpha", and `ex:x` naming the two search
/// predicates as data. No statement's object is "one", which only `a`'s label matches.
fn routes_engine() -> Engine {
    engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         ex:a rdfs:label \"alpha one\" . ex:b rdfs:label \"alpha two\" . ex:c rdfs:label \"gamma\" .
         ex:c <http://jena.apache.org/text#query> \"alpha\" .
         ex:c <http://www.bigdata.com/rdf/search#search> \"alpha\" .
         ex:x ex:jena <http://jena.apache.org/text#query> ;
             ex:bds <http://www.bigdata.com/rdf/search#search> .",
    )
}

/// The rewrites EXPLAIN reports for `query`, optimised: none where it is evaluated as written.
fn rewrites(engine: &Engine, query: &str) -> Vec<&'static str> {
    explain_query(&engine.snapshot(), &parsed(query), &QueryOptions::default())
        .unwrap()
        .rewrites
}

/// Spec: an `EXISTS` puts an outer row's predicate into its pattern only where evaluating
/// the pattern once and joining it could answer otherwise: a subquery with a `LIMIT`, an
/// `OPTIONAL` read by a filter. There a search IRI from outside is a search, and the query
/// is evaluated as written. Evaluated once and joined (a plain group, a filter reading the
/// row, an `EXISTS` inside an expression), the predicate reads the stored statements, and
/// the query keeps its plan: join-groups makes one pattern of the two groups before it.
/// "one" matches `a`'s label and no statement's object, so a search keeps the row under
/// `EXISTS` and the stored statements drop it; `NOT EXISTS` the other way round.
#[test]
fn an_exists_puts_a_search_predicate_in_only_per_value() {
    let engine = routes_engine();
    for (vocabulary, iri, full) in [
        ("jena", "text:query", "http://jena.apache.org/text#query"),
        (
            "bds",
            "bds:search",
            "http://www.bigdata.com/rdf/search#search",
        ),
    ] {
        let outside = format!(
            "{{ ex:x ex:{vocabulary} ?p }} VALUES ?y {{ 1 }} {{ ex:x ex:{vocabulary} ?p }}"
        );
        for (polarity, not) in [("EXISTS", ""), ("NOT EXISTS", "NOT ")] {
            for (shape, filter, per_value) in [
                (
                    "joined",
                    format!("FILTER {not}EXISTS {{ ?s ?p \"one\" }}"),
                    false,
                ),
                (
                    "correlated",
                    format!("BIND(1 AS ?k) FILTER {not}EXISTS {{ ?s ?p \"one\" FILTER(?k = 1) }}"),
                    false,
                ),
                (
                    "in an expression",
                    format!("BIND(1 AS ?k) FILTER({not}EXISTS {{ ?s ?p \"one\" }} || ?k = 2)"),
                    false,
                ),
                (
                    "a LIMIT subquery",
                    format!(
                        "VALUES ?p {{ {iri} }} \
                         FILTER {not}EXISTS {{ SELECT ?p ?s WHERE {{ ?s ?p \"one\" }} LIMIT 1 }}"
                    ),
                    true,
                ),
                (
                    "an OPTIONAL read by BOUND",
                    format!(
                        "FILTER {not}EXISTS {{ VALUES ?tag {{ 1 }} OPTIONAL {{ ?s ?p \"one\" }} \
                         FILTER(BOUND(?s)) }}"
                    ),
                    true,
                ),
            ] {
                let query = format!("SELECT ?p {{ {outside} {filter} }}");
                let kept = per_value == not.is_empty();
                let want: &[&[&str]] = if kept { &[&[full]] } else { &[] };
                let name = format!("{polarity}, {shape}, {vocabulary}");
                answers_as_written(&engine, &name, &query, want);
                let fired = rewrites(&engine, &query);
                match per_value {
                    true => assert!(fired.is_empty(), "{name}: as written, {fired:?}"),
                    false => assert!(fired.contains(&"join-groups"), "{name}: planned, {fired:?}"),
                }
            }
        }
    }
}

/// Spec: a query without a search keeps its plan beside a plain `NOT EXISTS` over a
/// variable predicate, which is joined: `c`'s statements under the search predicates drop
/// it, and `a` and `b` stay.
#[test]
fn a_query_without_a_search_keeps_its_plan_beside_a_joined_exists() {
    let engine = routes_engine();
    let query = "SELECT ?s { { ?s rdfs:label ?l } VALUES ?y { 1 } { ?s rdfs:label ?l } \
                 FILTER NOT EXISTS { ?s ?any \"alpha\" } }";
    answers_as_written(&engine, "a joined NOT EXISTS", query, &[&["a"], &["b"]]);
    let fired = rewrites(&engine, query);
    assert!(fired.contains(&"join-groups"), "planned: {fired:?}");
}

/// Spec: docs/ops/http-api.md, Full-text search: a `text:query` is a search with a word for its
/// object or in its list. One whose variable gets none is an ordinary triple, beside a search too.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_text_query_without_a_word_leaves_the_search_beside_it_one() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> . @prefix text: <http://jena.apache.org/text#> .
         ex:a ex:p ex:m ; ex:label \"beta\" ; text:query \"z\" .",
    );
    let query = "SELECT ?x ?w ?y { ?x text:query ?w ; ex:p ?m . ?y luc:idx \"beta\" ; luc:score ?r ; ex:p ?m }";
    answers_as_written(&engine, "both", query, &[&["a", "z", "a"]]);
}

/// Spec: SPARQL 1.1 §18.5: MINUS drops no row of a side that shares no variable with it, and
/// OPTIONAL extends a row by every compatible one, as any two without a shared variable are.
/// Two `text:query` calls whose queries name no common variable share none: what a call makes
/// for a literal or property the query doesn't name is no variable of the query. First each
/// with those named.
#[test]
fn two_text_queries_without_a_common_variable_share_none() {
    let engine = engine_of(
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         <http://example.org/a> rdfs:label \"alpha beta\" .
         <http://example.org/b> rdfs:label \"gamma\" .",
    );
    let (a, b) = ("http://example.org/a", "http://example.org/b");
    let mut wrong = Vec::new();
    for (query, want) in [
        (
            "SELECT ?s { (?s ?x ?l) text:query (rdfs:label \"alpha\") \
             MINUS { (?t ?y ?m) text:query (rdfs:label \"beta\") } }",
            table(&[&[a]]),
        ),
        (
            "SELECT ?s { ?s text:query \"alpha\" MINUS { ?t text:query \"beta\" } }",
            table(&[&[a]]),
        ),
        (
            "SELECT ?s ?t { (?s ?x ?l) text:query (rdfs:label \"alpha\") \
             OPTIONAL { (?t ?y ?m) text:query (rdfs:label \"gamma\") } }",
            table(&[&[a, b]]),
        ),
        (
            "SELECT ?s ?t { ?s text:query \"alpha\" OPTIONAL { ?t text:query \"gamma\" } }",
            table(&[&[a, b]]),
        ),
    ] {
        let got = sorted(rows(&engine, query, &QueryOptions::default()));
        if got != want {
            wrong.push(format!("{query}: got {got:?}, want {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §18.5: `COUNT(DISTINCT *)` counts the distinct solutions over the
/// query's variables. `a` has two literals matching "alpha", under two properties: two
/// solutions, both `?s` = `a`, so one distinct.
#[test]
fn a_text_query_binds_only_the_variables_it_names() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> . ex:a ex:p \"alpha one\" ; ex:q \"alpha two\" .",
    );
    let query = "SELECT (COUNT(DISTINCT *) AS ?d) (COUNT(*) AS ?n) { ?s text:query \"alpha\" }";
    let got = rows(&engine, query, &QueryOptions::default());
    assert_eq!(got, table(&[&["1", "2"]]));
}

/// `a` and `b` inside `box`, `c` outside it; `a` and `c` labelled "needle", `b` "other".
fn boxed_engine() -> Engine {
    engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         @prefix geo: <http://www.opengis.net/ont/geosparql#> .
         ex:box geo:asWKT \"POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))\"^^geo:wktLiteral .
         ex:a geo:asWKT \"POINT(1 1)\"^^geo:wktLiteral ; rdfs:label \"needle\" .
         ex:b geo:asWKT \"POINT(2 2)\"^^geo:wktLiteral ; rdfs:label \"other\" .
         ex:c geo:asWKT \"POINT(50 50)\"^^geo:wktLiteral ; rdfs:label \"needle\" .",
    )
}

/// The features inside `box` whose label matches "needle", in two search vocabularies: `a`.
const NEEDLES_IN_THE_BOX: [&str; 2] = [
    "PREFIX geo: <http://www.opengis.net/ont/geosparql#> \
     SELECT ?g { ?g geo:sfWithin ex:box . ?g text:query \"needle\" }",
    "PREFIX geo: <http://www.opengis.net/ont/geosparql#> \
     SELECT ?g { ?g geo:sfWithin ex:box . ?l bds:search \"needle\" . ?g rdfs:label ?l }",
];

/// Spec: a text search in a group with a spatial relation whose one side is fixed finds its
/// matches, and the group's rows are those both allow.
#[test]
fn a_search_beside_a_relation_with_a_fixed_side_finds_its_matches() {
    let engine = boxed_engine();
    for query in NEEDLES_IN_THE_BOX {
        answers_as_written(&engine, "beside a relation", query, &[&["a"]]);
    }
}

/// Spec: a text search beside a spatial relation is run once for its group, however many
/// features the relation gives.
#[test]
fn a_search_beside_a_relation_runs_once() {
    let engine = boxed_engine();
    for query in NEEDLES_IN_THE_BOX {
        let options = QueryOptions::default();
        assert_eq!(rows(&engine, query, &options), table(&[&["a"]]), "{query}");
        let steps = explain_query(&engine.snapshot(), &parsed(query), &options)
            .unwrap()
            .steps;
        let searches = steps.iter().filter(|s| s.operator == "text search").count();
        assert_eq!(searches, 1, "{query}: {steps:#?}");
    }
}

/// 60 subjects `s0`, `s1`, …, each with a vector and a label of its own, "needle 0",
/// "needle 1", …; the nearest to [`NEAREST`]'s vector is `s0`, then `s1`, and so on.
fn vectors_engine() -> Engine {
    let mut turtle = String::from(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n",
    );
    for i in 0..60 {
        let (sin, cos) = f64::from(i * 3).to_radians().sin_cos();
        turtle.push_str(&format!(
            "ex:s{i} ex:vec \"[{cos:.6}, {sin:.6}]\"^^<urn:nrese:vector:vector> ; \
             rdfs:label \"needle {i}\" .\n"
        ));
    }
    engine_of(&turtle)
}

/// The nearest vector, of those the rest of the group allows.
const NEAREST: &str = "SERVICE <urn:nrese:vector:search> { ?v <urn:nrese:vector:near> \
     \"[1, 0]\"^^<urn:nrese:vector:vector> ; <urn:nrese:vector:k> 1 }";

/// Spec: a text search in an OPTIONAL extends the nearest hit of a vector search as it
/// extends any row.
#[test]
fn a_search_in_an_optional_extends_a_vector_search_s_hit() {
    let query = format!(
        "SELECT ?s ?l {{ ?s ex:vec ?v \
         OPTIONAL {{ ?l bds:search \"needle\" . ?s rdfs:label ?l }} {NEAREST} }}"
    );
    let got = rows(&vectors_engine(), &query, &QueryOptions::default());
    assert_eq!(got, table(&[&["s0", "needle 0"]]));
}

/// Spec: SPARQL 1.1 §18.6: a group is evaluated on its own before an OPTIONAL joins it, so
/// a filter in it reads what the group binds, not the row it will extend. `text:query`'s
/// fourth output, the graph, stays unbound: `BOUND(?v)` holds for no row there and
/// `!BOUND(?v)` for each, though the vector search binds a `?v` outside.
#[test]
fn a_filter_beside_a_search_reads_its_own_group_only() {
    let engine = vectors_engine();
    let mut wrong = Vec::new();
    for (filter, want) in [
        ("BOUND(?v)", table(&[&["s0", "-"]])),
        ("!BOUND(?v)", table(&[&["s0", "1"]])),
    ] {
        let query = format!(
            "SELECT ?s ?hit {{ ?s ex:vec ?v OPTIONAL {{ \
             {{ (?s ?score ?l ?v) text:query \"needle\" . ?s rdfs:label ?l FILTER({filter}) }} \
             BIND(1 AS ?hit) }} {NEAREST} }}"
        );
        let got = rows(&engine, &query, &QueryOptions::default());
        if got != want {
            wrong.push(format!("{filter}: got {got:?}, want {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: a search a `LATERAL` puts in is run once for each value put in, however many hits
/// of a vector search beside it are tried: only `s30`'s label matches.
#[test]
fn a_search_put_in_beside_a_vector_search_runs_once() {
    let engine = vectors_engine();
    let query = format!(
        "SELECT ?s {{ ?s ex:vec ?v VALUES ?p {{ bds:search }} LATERAL {{ ?l ?p \"30\" }} \
         ?s rdfs:label ?l {NEAREST} }}"
    );
    let options = QueryOptions::default();
    assert_eq!(rows(&engine, &query, &options), table(&[&["s30"]]));
    let steps = explain_query(&engine.snapshot(), &parsed(&query), &options)
        .unwrap()
        .steps;
    let searches = steps.iter().filter(|s| s.operator == "text search").count();
    assert_eq!(searches, 1, "{steps:#?}");
}

/// Spec: an `EXISTS` that draws is evaluated for each row, with the row's values put in, so
/// a predicate put in there is a search and finds its matches, also where the pattern has
/// rows of its own to start from: `s30`'s label is the one that matches "30".
#[test]
fn a_search_put_in_by_an_exists_that_draws_finds_its_matches() {
    let engine = vectors_engine();
    let search: &[&[&str]] = &[&["http://www.bigdata.com/rdf/search#search"]];
    for (subject, want) in [("ex:s30", search), ("ex:s31", &[])] {
        let query = format!(
            "SELECT ?p {{ VALUES ?p {{ bds:search }} FILTER EXISTS {{ \
             VALUES ?s {{ {subject} }} ?l ?p \"30\" . ?s rdfs:label ?l FILTER(RAND() < 2) }} }}"
        );
        answers_as_written(&engine, subject, &query, want);
    }
}

/// Spec: a solution has one value per variable (SPARQL 1.1 §18.1.8). A search gives no row
/// where a variable stands in two of its outputs and they differ, nor where an output has a
/// value already (a `LATERAL` or an `EXISTS` put it in) and the match's is another. "needle"
/// is one literal, of `a` and `c`, at rank 1 and relevance 1. Each with a control that has
/// its rows.
#[test]
fn a_search_gives_one_value_per_variable() {
    let boxed = boxed_engine();
    let graphs = engine();
    let (a, a_c): (&[&[&str]], &[&[&str]]) = (&[&["a"]], &[&["a"], &["c"]]);
    let double = "<http://www.w3.org/2001/XMLSchema#double>";
    let beside = "?g geo:sfWithin ex:box . ?l bds:search \"needle\" ; bds:rank";
    let lateral =
        |given: &str, body: &str| format!("SELECT ?g {{ VALUES {given} LATERAL {{ {body} }} }}");
    let in_box = format!("{beside} ?r . ?g rdfs:label ?l");
    let exists = |rank: u32| {
        format!(
            "SELECT ?r {{ VALUES ?r {{ {rank} }} \
             FILTER EXISTS {{ SELECT ?r ?l WHERE {{ {in_box} }} LIMIT 1 }} }}"
        )
    };
    let named = |rank: &str| format!("GRAPH ?n {{ ?o bds:search \"bridge\" ; bds:rank {rank} }}");
    let score = |of: &str| format!("?x {{ \"{of}\"^^{double} }}");
    let (jena, property) = (
        "(?g ?x ?l) text:query \"needle\"",
        "(?g ?x ?l ?n ?q) text:query \"needle\"",
    );
    let luc = "?g luc:labels \"needle\" ; luc:score ?x";
    let mut wrong = Vec::new();
    for (name, engine, query, want) in [
        (
            "the literal as the rank",
            &boxed,
            format!("SELECT ?g {{ {beside} ?l . FILTER(?g = ex:a) }}"),
            table(&[]),
        ),
        (
            "the literal and the rank",
            &boxed,
            format!("SELECT ?g {{ {beside} ?r . FILTER(?g = ex:a) }}"),
            table(a),
        ),
        (
            "rank 2 put in",
            &boxed,
            lateral("?r { 2 }", &in_box),
            table(&[]),
        ),
        (
            "rank 1 put in",
            &boxed,
            lateral("?r { 1 }", &in_box),
            table(a),
        ),
        ("rank 2 in an EXISTS", &boxed, exists(2), table(&[])),
        ("rank 1 in an EXISTS", &boxed, exists(1), table(&[&["1"]])),
        (
            "per graph, the literal as the rank",
            &graphs,
            format!("SELECT ?o {{ {} }}", named("?o")),
            table(&[]),
        ),
        (
            "per graph, the literal and the rank",
            &graphs,
            format!("SELECT ?o {{ {} }}", named("?r")),
            table(&[&["A bridge in another graph"]]),
        ),
        (
            "per graph, rank 2 put in",
            &graphs,
            format!(
                "SELECT ?r {{ VALUES ?r {{ 2 }} LATERAL {{ {} }} }}",
                named("?r")
            ),
            table(&[]),
        ),
        (
            "per graph, rank 1 put in",
            &graphs,
            format!(
                "SELECT ?r {{ VALUES ?r {{ 1 }} LATERAL {{ {} }} }}",
                named("?r")
            ),
            table(&[&["1"]]),
        ),
        (
            "another literal",
            &boxed,
            lateral("?l { \"other\" }", jena),
            table(&[]),
        ),
        (
            "the literal",
            &boxed,
            lateral("?l { \"needle\" }", jena),
            table(a_c),
        ),
        (
            "another score",
            &boxed,
            lateral(&score("0.5"), jena),
            table(&[]),
        ),
        ("the score", &boxed, lateral(&score("1"), jena), table(a_c)),
        (
            "another property",
            &boxed,
            lateral("?q { ex:p }", property),
            table(&[]),
        ),
        (
            "the property",
            &boxed,
            lateral("?q { rdfs:label }", property),
            table(a_c),
        ),
        (
            "another luc:score",
            &boxed,
            lateral(&score("0.5"), luc),
            table(&[]),
        ),
        (
            "the luc:score",
            &boxed,
            lateral(&score("1"), luc),
            table(a_c),
        ),
    ] {
        let query = format!("PREFIX geo: <http://www.opengis.net/ont/geosparql#> {query}");
        let got = sorted(rows(engine, &query, &QueryOptions::default()));
        if got != want {
            wrong.push(format!("{name}: got {got:?}, want {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The rows of `query` (`true` or `false` for an ASK) evaluated within `bytes` of memory, or
/// its error.
fn rows_within(engine: &Engine, bytes: usize, query: &str) -> Result<Vec<Vec<String>>, String> {
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(bytes), None),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    let row = |row: nrese_sparql::QuerySolution| {
        let values = row.values().iter().flatten();
        values.map(|term| term.to_string()).collect()
    };
    match evaluate_query(&engine.snapshot(), &parsed(query), &options) {
        Ok(QueryResults::Solutions(rows)) => {
            let rows: Result<Vec<_>, _> = rows.map(|found| found.map(row)).collect();
            rows.map_err(|error| error.to_string())
        }
        Ok(QueryResults::Boolean(holds)) => Ok(vec![vec![holds.to_string()]]),
        Ok(_) => panic!("rows"),
        Err(error) => Err(error.to_string()),
    }
}

/// Spec: beside a spatial relation with a fixed side, a text search's matches elsewhere
/// cost no rows of their own. `c` lies outside the box, and it and `e`, which is about it,
/// have 300 values each under `ex:p` and `ex:q`: 90,000 pairs, past the 1 MiB given. The
/// answer is the one pair of `a`, or of `d`, which is about `a`: the search on the feature
/// itself, one step from it, and sharing nothing with it. Beside a box the data lacks there
/// is no answer, and nothing is read for one. Nor are two searches' 301 matches each paired
/// with the other's before they meet at a subject: `c` has 300 labels of each kind, and each
/// "gamma" and "delta" but `a`'s its own subject.
#[test]
fn a_search_beside_a_relation_reads_no_pairs_of_matches_elsewhere() {
    let mut turtle = String::from(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         @prefix geo: <http://www.opengis.net/ont/geosparql#> .
         ex:box geo:asWKT \"POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))\"^^geo:wktLiteral .
         ex:a geo:asWKT \"POINT(1 1)\"^^geo:wktLiteral .
         ex:c geo:asWKT \"POINT(50 50)\"^^geo:wktLiteral .
         ex:a <http://jena.apache.org/text#query> \"needle\" ; ex:p ex:x ; ex:q ex:y .
         ex:a <http://jena.apache.org/text#query> \"alpha\", \"beta\" .
         ex:a rdfs:label \"gamma\", \"delta\" .
         ex:d ex:about ex:a ; rdfs:label \"needle\" ; ex:p ex:x2 ; ex:q ex:y2 .
         ex:c rdfs:label \"needle\" . ex:e ex:about ex:c ; rdfs:label \"needle\" .\n",
    );
    for i in 0..300 {
        turtle.push_str(&format!("ex:c ex:p ex:x{i} ; ex:q ex:y{i} .\n"));
        turtle.push_str(&format!("ex:e ex:p ex:x{i} ; ex:q ex:y{i} .\n"));
        turtle.push_str(&format!("ex:c rdfs:label \"alpha {i}\", \"beta {i}\" .\n"));
        turtle.push_str(&format!("ex:f{i} rdfs:label \"gamma {i}\" .\n"));
        turtle.push_str(&format!("ex:h{i} rdfs:label \"delta {i}\" .\n"));
    }
    let engine = engine_of(&turtle);
    let mut wrong = Vec::new();
    for (shape, body, want) in [
        (
            "on the feature",
            "?s geo:sfWithin ex:box . ?s text:query \"needle\"",
            Some(["a", "x", "y"]),
        ),
        (
            "one step away",
            "?g geo:sfWithin ex:box . ?s ex:about ?g . \
             ?l bds:search \"needle\" . ?s rdfs:label ?l",
            Some(["d", "x2", "y2"]),
        ),
        (
            "sharing nothing",
            "?s geo:sfWithin ex:box . ?l bds:search \"needle\"",
            Some(["a", "x", "y"]),
        ),
        (
            "beside a box the data lacks",
            "?g geo:sfWithin ex:missing . ?s text:query \"needle\"",
            None,
        ),
        (
            "two searches in the box",
            "?s geo:sfWithin ex:box . ?s text:query \"alpha\" . ?s text:query \"beta\"",
            Some(["a", "x", "y"]),
        ),
        (
            "two searches alone",
            "?s text:query \"gamma\" . ?s text:query \"delta\"",
            Some(["a", "x", "y"]),
        ),
        (
            "two searches, their subject's triples written out",
            "?l bds:search \"gamma\" . ?m bds:search \"delta\" . ?s rdfs:label ?l, ?m",
            Some(["a", "x", "y"]),
        ),
    ] {
        let query = format!(
            "PREFIX geo: <http://www.opengis.net/ont/geosparql#> \
             SELECT ?s ?x ?y {{ {body} . ?s ex:p ?x . ?s ex:q ?y }}"
        );
        let got = rows_within(&engine, 1 << 20, &query);
        let want = want.map(|pair| pair.map(|name| ex(name).to_string()).to_vec());
        if got != Ok(want.into_iter().collect::<Vec<_>>()) {
            wrong.push(format!("{shape}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: what joins a `text:query`'s literal to its subject is a statement of the data, `?s
/// <property> literal`, whatever the property and with a value in the literal's place: never
/// a second search, nor a relation computed from geometries.
#[test]
fn a_text_query_reads_its_property_s_statements() {
    let mut wrong = Vec::new();
    for (statement, query) in [
        (
            "ex:a <http://www.bigdata.com/rdf/search#search> \"needle\" .",
            "SELECT ?s { (?s ?score \"needle\") text:query (bds:search \"needle\") }",
        ),
        (
            "ex:a <http://www.opengis.net/ont/geosparql#sfWithin> \"needle\" .",
            "PREFIX geo: <http://www.opengis.net/ont/geosparql#> \
             SELECT ?s { (?s ?r \"needle\" ?unused geo:sfWithin) text:query \"needle\" }",
        ),
    ] {
        let engine = engine_of(&format!("@prefix ex: <{EX}> . {statement}"));
        let got = rows(&engine, query, &QueryOptions::default());
        if got != table(&[&["a"]]) {
            wrong.push(format!("{query}: got {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Each of `cases` (its name, query and answers) that gives other answers, optimised or as
/// written, with what it gives.
fn wrong_answers(engine: &Engine, cases: &[(&str, &str, &[&[&str]])]) -> Vec<String> {
    let mut wrong = Vec::new();
    for (name, query, want) in cases {
        for as_written in [false, true] {
            let options = QueryOptions {
                as_written,
                ..QueryOptions::default()
            };
            let got = sorted(rows(engine, query, &options));
            if got != table(want) {
                wrong.push(format!("{name}, as_written={as_written}: {got:?}: {query}"));
            }
        }
    }
    wrong
}

/// Every statement (its graph, `-` for the default one, then its terms) that `update` leaves
/// of `data`, the quads of an `INSERT DATA`.
fn left_by(data: &str, update: &str) -> Vec<Vec<String>> {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    for text in [&format!("INSERT DATA {{ {data} }}"), update] {
        let update = SparqlParser::new()
            .parse_update(&format!("{PREFIXES}{text}"))
            .unwrap_or_else(|e| panic!("{e}: {text}"));
        let mut tx = engine.transaction();
        nrese_sparql::apply_update(&mut tx, &update, &nrese_sparql::UpdateOptions::default())
            .unwrap();
        tx.commit().unwrap();
    }
    sorted(rows(
        &engine,
        "SELECT ?g ?s ?p ?o { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }",
        &QueryOptions::default(),
    ))
}

/// Spec: SPARQL 1.1 Update §3.1.3.3: `DELETE WHERE` matches its triples as one pattern and
/// deletes what they match, so a search there reads its options and its one hit's statement
/// goes. The statements it can't delete, with a literal as subject, are left out (§3.1.3).
#[test]
fn delete_where_deletes_what_a_search_matches() {
    assert_eq!(
        left_by(
            "ex:a ex:p \"alpha\" . ex:b ex:p \"beta\"",
            "DELETE WHERE { ?o bds:search \"alpha\" ; bds:rank ?r . ?s ex:p ?o }",
        ),
        table(&[&["-", "b", "p", "beta"]])
    );
}

/// Spec: SPARQL 1.1 Update §3.1.3.3 with Query §18.2.2.5: in `DELETE WHERE` the triples of
/// one `GRAPH` block are one basic graph pattern, matched in and deleted from that graph; those
/// of two blocks are two, also for the same graph, so an option in another block is a
/// statement no data has.
#[test]
fn delete_where_reads_a_search_within_its_graph_block() {
    let data = "ex:a ex:p \"alpha\" GRAPH ex:g { ex:a ex:p \"alpha\" . ex:b ex:p \"beta\" }";
    let kept: &[&[&str]] = &[&["-", "a", "p", "alpha"], &["g", "b", "p", "beta"]];
    let all: &[&[&str]] = &[
        &["-", "a", "p", "alpha"],
        &["g", "a", "p", "alpha"],
        &["g", "b", "p", "beta"],
    ];
    let mut wrong = Vec::new();
    for (name, update, want) in [
        (
            "a named graph",
            "DELETE WHERE { GRAPH ex:g { ?o bds:search \"alpha\" ; bds:rank ?r . ?s ex:p ?o } }",
            kept,
        ),
        (
            "a variable graph",
            "DELETE WHERE { GRAPH ?g { ?o bds:search \"alpha\" ; bds:rank ?r . ?s ex:p ?o } }",
            kept,
        ),
        (
            "a block for each triple",
            "DELETE WHERE { GRAPH ex:g { ?o bds:search \"alpha\" } GRAPH ex:g { ?o bds:rank ?r } \
             GRAPH ex:g { ?s ex:p ?o } }",
            all,
        ),
    ] {
        let left = left_by(data, update);
        if left != table(want) {
            wrong.push(format!("{name} leaves {left:?}: {update}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §18.2.2.4 and §18.2.2.5: paths are translated first, then adjacent triple
/// patterns are collected. An inverse and a sequence of single steps become triples, so a
/// search's option after them is in its basic graph pattern; a path that stays one is no
/// triple pattern, and after it the option is a statement no data has.
#[test]
fn a_path_that_stays_a_path_ends_a_search_s_pattern() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         ex:a ex:p \"alpha\", ex:b . ex:b ex:q ex:c .",
    );
    let none: &[&[&str]] = &[];
    let ranked: &[&[&str]] = &[&["alpha", "1"]];
    let wrong = wrong_answers(
        &engine,
        &[
            (
                "no path between",
                "SELECT ?o ?r { ex:a ex:p+ ex:b . ?o bds:search \"alpha\" ; bds:rank ?r }",
                ranked,
            ),
            (
                "an inverse step",
                "SELECT ?o ?r { ?o bds:search \"alpha\" . ex:b ^ex:p ex:a . ?o bds:rank ?r }",
                ranked,
            ),
            (
                "a sequence of steps",
                "SELECT ?o ?r { ?o bds:search \"alpha\" . ex:a ex:p/ex:q ex:c . ?o bds:rank ?r }",
                ranked,
            ),
            (
                "a repeated step",
                "SELECT ?o ?r { ?o bds:search \"alpha\" . ex:a ex:p+ ex:b . ?o bds:rank ?r }",
                none,
            ),
            (
                "a sequence with a repeated step",
                "SELECT ?o ?r { ?o bds:search \"alpha\" . ex:a ex:p/ex:q+ ex:c . ?o bds:rank ?r }",
                none,
            ),
        ],
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §4.2.3 and §4.1.4: a list or `[ … ]` stands for triples of its own beside
/// the triple whose object it is. That triple is a path's translated step where the verb is a
/// path (§18.2.2.4), so a `text:query` reads its arguments whatever path stands beside it:
/// `ex:a`, whose `ex:l` is "alpha", is found, and what leads to it.
#[test]
fn a_search_keeps_its_argument_list_beside_a_path() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
         ex:a ex:l \"alpha\" ; ex:r ex:b ; ex:tag ex:g . ex:u ex:p ex:a . ex:s ex:q ex:a .
         ex:w ex:q ( ex:a ) . ex:u ex:t ex:v . ex:a rdf:reifies <<( ex:u ex:t ex:v )>> .",
    );
    let wrong = wrong_answers(
        &engine,
        &[
            (
                "a property list",
                "SELECT ?s { ?s ex:r+ ex:b ; text:query (ex:l \"alpha\") }",
                &[&["a"]],
            ),
            (
                "a path's last step",
                "SELECT ?u { ?u ex:p+/text:query (ex:l \"alpha\") }",
                &[&["u"]],
            ),
            (
                "the same, its steps written apart",
                "SELECT ?u { ?u ex:p+ ?mid . ?mid text:query (ex:l \"alpha\") }",
                &[&["u"]],
            ),
            (
                "an inverted path's last step",
                "SELECT ?u { (ex:l \"alpha\") ^(ex:p+/text:query) ?u }",
                &[&["u"]],
            ),
            (
                "a path in its subject's own properties",
                "SELECT ?v { [ ex:r+ ex:b ; ex:tag ?v ] text:query (ex:l \"alpha\") }",
                &[&["g"]],
            ),
            (
                "the same with the call inverted",
                "SELECT ?v { (ex:l \"alpha\") ^text:query [ ex:r+ ex:b ; ex:tag ?v ] }",
                &[&["g"]],
            ),
            (
                "lists at both ends, one with a path beside it",
                "SELECT ?s { [ ex:r+ ex:b ; \
                 <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> \"alpha\" ; \
                 <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> \
                 <http://www.w3.org/1999/02/22-rdf-syntax-ns#nil> ] ^text:query (?s ?score) }",
                &[&["a"]],
            ),
            (
                "in an object's own property list",
                "SELECT ?s { ?s ex:q [ ex:r+ ex:b ; text:query (ex:l \"alpha\") ] }",
                &[&["s"]],
            ),
            (
                "in a member of a list",
                "SELECT ?s { ?s ex:q ( [ ex:r+ ex:b ; text:query (ex:l \"alpha\") ] ) }",
                &[&["w"]],
            ),
            (
                "in an annotation (SPARQL 1.2)",
                "SELECT ?r { ex:u ex:t ex:v ~ ?r {| text:query (ex:l \"alpha\") ; ex:r+ ex:b |} }",
                &[&["a"]],
            ),
        ],
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: the same in an update's WHERE (SPARQL 1.1 Update §3.1.3): the tag of the subject the
/// search finds is inserted.
#[test]
fn an_update_s_search_keeps_its_argument_list_beside_a_path() {
    let left = left_by(
        "ex:a ex:l \"alpha\" ; ex:r ex:b ; ex:tag ex:g",
        "INSERT { ex:out ex:found ?v } \
         WHERE { [ ex:r+ ex:b ; ex:tag ?v ] text:query (ex:l \"alpha\") }",
    );
    let found = ["-", "out", "found", "g"].map(str::to_owned).to_vec();
    assert!(left.contains(&found), "{left:?}");
}

/// Spec (docs/ops/http-api.md, Full-text search: an option stands next to its search, and a path that
/// repeats parts them; SPARQL 1.1 §18.2.2.5): the triples written one after another are one basic
/// graph pattern. The standard doesn't say where among them the triples of a `[ … ]` stand (§4.1.4);
/// here a path in one parts no statement, so a score asked for after it is the search's. It does
/// part its statement from the one before, so that a search of the same node in each has its own
/// score. A path of the subject's own ends the pattern, and so does a group: a score on its other
/// side is a statement no data has.
#[test]
fn a_search_keeps_its_score_after_an_object_with_a_path_in_its_own_properties() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
         ex:a ex:l \"alpha\", \"beta\" ; ex:in ex:x . ex:x ex:p ex:b . ex:b ex:q ex:c .
         ex:u ex:p ex:a .
         ex:a rdf:reifies <<( ex:u ex:p ex:a )>> .",
    );
    let wrong = wrong_answers(
        &engine,
        &[
            (
                "a step",
                "SELECT ?s ?r { ?s luc:idx \"alpha\" ; ex:in [ ex:p ex:b ] ; luc:score ?r }",
                &[&["a", "1"]],
            ),
            (
                "a repeated step",
                "SELECT ?s ?r { ?s luc:idx \"alpha\" ; ex:in [ ex:p+ ex:b ] ; luc:score ?r }",
                &[&["a", "1"]],
            ),
            (
                "repeated steps in two objects, one in the other's own object",
                "SELECT ?s ?r { ?s luc:idx \"alpha\" ; ex:in [ ex:p+ ex:b ] , \
                 [ ex:p+ [ ex:q+ ex:c ] ] ; luc:score ?r }",
                &[&["a", "1"]],
            ),
            (
                "a repeated step, in an annotation (SPARQL 1.2)",
                "SELECT ?r ?t { ex:u ex:p ex:a ~ ?r \
                 {| luc:idx \"alpha\" ; ex:in [ ex:p+ ex:b ] ; luc:score ?t |} }",
                &[&["a", "1"]],
            ),
            (
                "a repeated step in the second of two annotations of one reifier (SPARQL 1.2)",
                "SELECT ?r ?t { ex:u ex:p ex:a ~ ?r {| luc:idx \"alpha\" |} ~ ?r {| luc:score ?t ; ex:in [ ex:p+ ex:b ] |} }",
                &[&["a", "1"]],
            ),
            (
                "two searches of one node, a repeated step in the second one's statement",
                "SELECT ?s ?r ?t { ?s luc:idx \"alpha\" ; luc:score ?r . ?s ex:in [ ex:p+ ex:b ] ; luc:idx \"beta\" ; luc:score ?t }",
                &[&["a", "1", "1"]],
            ),
            (
                "a repeated step of the subject's own",
                "SELECT ?s ?r { ?s luc:idx \"alpha\" ; ex:in+ ex:x ; luc:score ?r }",
                &[],
            ),
            (
                "a repeated step, the score in another group",
                "SELECT ?s ?r { { ?s luc:idx \"alpha\" ; ex:in [ ex:p+ ex:b ] } { ?s luc:score ?r } }",
                &[],
            ),
            (
                "a repeated step, the score before it",
                "SELECT ?s ?r { ?s luc:idx \"alpha\" ; luc:score ?r ; ex:in [ ex:p+ ex:b ] }",
                &[&["a", "1"]],
            ),
            (
                "a repeated step between them, in brackets",
                "SELECT ?u ?r { ?u ex:p [ luc:idx \"alpha\" ; ex:in+ ex:x ; luc:score ?r ] }",
                &[],
            ),
            (
                "a repeated step before both, in brackets",
                "SELECT ?u ?r { ?u ex:p [ ex:in+ ex:x ; luc:idx \"alpha\" ; luc:score ?r ] }",
                &[&["u", "1"]],
            ),
            (
                "a list at one end, a repeated step in the other",
                "SELECT ?o { (ex:l \"alpha\") ^text:query [ ex:in ?o ; ex:in+ ex:x ] }",
                &[&["x"]],
            ),
        ],
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §4.1.4 and §18.2.2.5: the triples of a `[ … ]` may be written behind their
/// statement's own, so nothing stands between that and the one before: one basic graph pattern, in
/// which a search has its option. The guide names it as a limit (docs/ops/http-api.md, Full-text
/// search).
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_search_takes_its_score_from_the_next_statement_before_a_path_in_brackets() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         ex:a ex:l \"alpha\" ; ex:in ex:x . ex:x ex:p ex:b .",
    );
    let wrong = wrong_answers(
        &engine,
        &[
            (
                "side by side",
                "SELECT ?s ?r { ?s luc:idx \"alpha\" . ?s luc:score ?r ; ex:in [ ex:p+ ex:b ] }",
                &[&["a", "1"]],
            ),
            (
                "a FILTER between",
                "SELECT ?s ?r { ?s luc:idx \"alpha\" FILTER(?s != ex:b) ?s luc:score ?r ; ex:in [ ex:p+ ex:b ] }",
                &[&["a", "1"]],
            ),
            (
                "the search's list written out before",
                "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> SELECT ?s { _:k rdf:first \"alpha\" ; rdf:rest rdf:nil . ?s text:query _:k ; ex:in [ ex:p+ ex:b ] }",
                &[&["a"]],
            ),
        ],
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: several searches of one node each have their own options. An option belongs to the search written last
/// before it; where several stand in a row and their options follow together, these are given out in the same
/// order, the last searches first of all. One before every search counts as written right behind the first. Two
/// searches whose nodes have a name each keep their options where a value makes the nodes one. `luc:` and `bds:`
/// searches don't share their options.
#[test]
fn each_of_two_searches_of_one_node_has_its_own_options() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         ex:a ex:l \"alpha\", \"beta gamma delta\", \"one two three\" .
         ex:a <http://www.ontotext.com/owlim/lucene#snippet> ex:c .
         ex:b ex:l \"alpha\", \"beta\", \"one\" .",
    );
    let score = |word: &str| {
        let text = format!("SELECT ?r {{ ex:a luc:idx \"{word}\" ; luc:score ?r }}");
        rows(&engine, &text, &QueryOptions::default())
            .concat()
            .concat()
    };
    let (alpha, beta) = (score("alpha"), score("beta"));
    assert_ne!(alpha, beta);
    let both = [alpha.as_str(), beta.as_str()];
    let relevance = |word: &str| {
        let text = format!(
            "SELECT ?r {{ ?l bds:search \"{word}\" ; bds:relevance ?r FILTER(?l = \"one two three\") }}"
        );
        rows(&engine, &text, &QueryOptions::default())
            .concat()
            .concat()
    };
    let (one, two) = (relevance("one"), relevance("two"));
    assert_ne!(one, two);
    let literal = [one.as_str(), two.as_str()];
    let wrong = wrong_answers(
        &engine,
        &[
            (
                "luc, each score behind its search",
                "SELECT ?r ?t { ex:a luc:idx \"alpha\" ; luc:score ?r . ex:a luc:idx \"beta\" ; luc:score ?t }",
                &[&both],
            ),
            (
                "luc, in one statement",
                "SELECT ?s ?r ?t { ?s luc:idx \"alpha\" ; luc:score ?r ; luc:idx \"beta\" ; luc:score ?t }",
                &[&["a", both[0], both[1]], &["b", "1", "1"]],
            ),
            (
                "luc, both scores behind both searches",
                "SELECT ?r ?t { ex:a luc:idx \"alpha\", \"beta\" ; luc:score ?r, ?t }",
                &[&both],
            ),
            (
                "luc, a value makes the two nodes one",
                "SELECT ?r ?t { VALUES (?x ?y) { (ex:a ex:a) } LATERAL {
                 ?x luc:idx \"alpha\" ; luc:score ?r . ?y luc:idx \"beta\" ; luc:score ?t } }",
                &[&both],
            ),
            (
                "luc, a value makes the two nodes one, the scores crossed",
                "SELECT ?r ?t { VALUES (?x ?y) { (ex:a ex:a) } LATERAL {
                 ?x luc:idx \"alpha\" . ?y luc:idx \"beta\" . ?y luc:score ?t . ?x luc:score ?r } }",
                &[&both],
            ),
            (
                "luc, the same, one word from outside",
                "SELECT ?r ?t { VALUES (?x ?y ?w) { (ex:a ex:a \"alpha\") } LATERAL {
                 ?x luc:idx ?w . ?y luc:idx \"beta\" . ?y luc:score ?t . ?x luc:score ?r } }",
                &[&both],
            ),
            (
                "luc, three searches, the scores of two behind the third",
                "SELECT ?r ?t { VALUES (?x ?y) { (ex:a ex:a) } LATERAL { ?x luc:idx \"alpha\" .
                 ?y luc:idx \"one\" . ?x luc:idx \"beta\" ; luc:score ?r, ?t } }",
                &[&both],
            ),
            (
                "luc, only the score's node from outside, between two searches",
                "SELECT ?r { VALUES ?x { ex:a } LATERAL {
                 ex:a luc:idx \"alpha\" . ?x luc:score ?r . ex:a luc:idx \"beta\" } }",
                &[&[both[0]]],
            ),
            (
                "luc, two scores of one search before both, its node from outside",
                "SELECT ?r ?t { VALUES ?x { ex:a } LATERAL {
                 ?x luc:score ?r, ?t . ex:a luc:idx \"alpha\" . ?x luc:idx \"beta\" } }",
                &[],
            ),
            (
                "luc, the same, the other search first and its node from outside too",
                "SELECT ?r ?t { VALUES (?x ?z) { (ex:a ex:a) } LATERAL {
                 ?x luc:score ?r, ?t . ?z luc:idx \"beta\" . ?x luc:idx \"alpha\" } }",
                &[],
            ),
            (
                "luc, a statement that is no search before the score's own",
                "SELECT ?r { VALUES ?x { ex:a } LATERAL { ex:a luc:idx \"alpha\" . ?x luc:snippet ex:c .
                 ex:a luc:idx \"beta\" . ?x luc:score ?r } }",
                &[&[both[1]]],
            ),
            (
                "luc, a search of a list's first item that is a bds search's node too",
                "SELECT ?s ?r { _:h rdf:first ?s ; rdf:rest rdf:nil ; luc:idx \"alpha\" ; bds:search \"alpha\" .
                 ?s luc:score ?r . ex:a luc:idx \"alpha\" }",
                &[&["a", "1"], &["b", "1"]],
            ),
            (
                "luc, the same, only the first's score, in an EXISTS of a subquery's",
                "SELECT ?x { VALUES (?x ?y) { (ex:a ex:a) } FILTER EXISTS { SELECT ?x ?y {
                 ?x luc:idx \"alpha\" . ?y luc:idx \"beta\" . ?x luc:score ?r FILTER(?r = 1) } LIMIT 1 } }",
                &[&["a"]],
            ),
            (
                "luc, a score on the list itself, which is a statement",
                "SELECT ?x ?r { (?x ?s) luc:idx \"alpha\" ; luc:score ?r }",
                &[],
            ),
            (
                "luc, a search without a score between two",
                "SELECT ?r ?t { ex:a luc:idx \"alpha\" ; luc:score ?r . ex:a luc:idx \"one\" .
                 ex:a luc:idx \"beta\" ; luc:score ?t }",
                &[&both],
            ),
            (
                "luc, only the last of two searches with a score",
                "SELECT ?r { ex:a luc:idx \"alpha\" . ex:a luc:idx \"beta\" ; luc:score ?r }",
                &[&[both[1]]],
            ),
            (
                "luc, only the first of two searches with a score",
                "SELECT ?r { ex:a luc:idx \"beta\" ; luc:score ?r . ex:a luc:idx \"alpha\" }",
                &[&[both[1]]],
            ),
            (
                "bds, each option behind its search",
                "SELECT ?r ?t { ?l bds:search \"one\" ; bds:relevance ?r . ?l bds:search \"two\" ; bds:relevance ?t }",
                &[&literal],
            ),
            (
                "bds, the options behind both searches",
                "SELECT ?r ?t { ?l bds:search \"one\", \"two\" ; bds:relevance ?r, ?t }",
                &[&literal],
            ),
            (
                "bds, only the last of two searches with a relevance",
                "SELECT ?r { ?l bds:search \"one\" . ?l bds:search \"two\" ; bds:relevance ?r }",
                &[&[literal[1]]],
            ),
            (
                "bds, every word needed of the second search only",
                "SELECT ?r { ?l bds:search \"one nowhere\" ; bds:rank ?r .
                 ?l bds:search \"one two\" ; bds:matchAllTerms \"true\" }",
                &[&["2"]],
            ),
            (
                "bds, an option written twice is the last's of its own search",
                "SELECT ?n ?r ?q { ?l bds:search \"one\" ; bds:rank ?n . ?l bds:search \"two\" ; bds:rank ?r, ?q }",
                &[&["2", "-", "1"]],
            ),
            (
                "bds, one option before both searches",
                "SELECT ?r { ?l bds:relevance ?r ; bds:search \"one\", \"two\" }",
                &[&[literal[0]]],
            ),
            (
                "bds, one option before both searches and two behind them",
                "SELECT ?r ?s ?t { ?l bds:relevance ?r ; bds:search \"one\", \"two\" ; bds:relevance ?s, ?t }",
                &[&[literal[0], "-", literal[1]]],
            ),
            (
                "bds, one search, the last of two ranks by a predicate from outside",
                "SELECT ?r ?t { VALUES ?op { bds:rank } LATERAL { ?l bds:rank ?r ; ?op ?t ; bds:search \"alpha\" } }",
                &[&["-", "1"]],
            ),
            (
                "bds, two ranks of the first search, one by a predicate from outside, beside a search for an IRI",
                "SELECT ?r ?t { VALUES ?op { bds:rank } LATERAL {
                 ?l bds:search \"one\", ex:c ; ?op ?t ; bds:rank ?r ; bds:search \"two\" } }",
                &[&["2", "-"]],
            ),
        ],
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: the same beside searches of the other vocabulary, whose options are none of theirs: a second `bds:rank` there
/// leaves its first variable unbound, and a second `luc:score` is a stored statement.
#[test]
fn two_options_alike_change_nothing_for_the_searches_of_the_other_vocabulary() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         ex:a ex:l \"alpha\", \"beta gamma delta\", \"one two three\" .
         ex:a <http://www.ontotext.com/owlim/lucene#score> 7 .
         ex:b ex:l \"beta\", \"one\" .",
    );
    let relevance =
        "SELECT ?r { ?l bds:search \"one\" ; bds:relevance ?r FILTER(?l = \"one two three\") }";
    let one = rows(&engine, relevance, &QueryOptions::default())
        .concat()
        .concat();
    assert_ne!(one, "1", "the other search's");
    let beside =
        "VALUES (?x ?y) { (ex:a ex:a) } LATERAL { ?x luc:idx \"alpha\" . ?y luc:idx \"beta\" .
                  ?x luc:score ?r . ?l bds:search \"alpha\" ; bds:rank ?u, ?v }";
    let wrong = wrong_answers(
        &engine,
        &[
            (
                "two luc searches beside a doubled rank",
                &format!("SELECT ?r ?u ?v {{ {beside} }}"),
                &[&["1", "-", "1"]],
            ),
            (
                "the same, a FILTER on the score",
                &format!("SELECT ?r ?v {{ {beside} FILTER(?r = 1) }}"),
                &[&["1", "1"]],
            ),
            (
                "two bds searches beside a doubled score",
                "SELECT ?r ?t ?u ?v { ?l bds:search \"one\", \"two\" ; bds:relevance ?r, ?t .
                 ex:a luc:idx \"alpha\" ; luc:score ?u, ?v }",
                &[&[one.as_str(), "1", "1", "7"]],
            ),
        ],
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: the same in an update's WHERE (SPARQL 1.1 Update §3.1.3): the first search's score, written behind both.
#[test]
fn an_update_s_searches_keep_their_own_scores_where_a_value_makes_their_nodes_one() {
    let left = left_by(
        "ex:a ex:l \"alpha\", \"beta gamma delta\" . ex:b ex:l \"beta\"",
        "INSERT { ex:a ex:got ?r } WHERE { VALUES (?x ?y) { (ex:a ex:a) } LATERAL {
         ?x luc:idx \"alpha\" . ?y luc:idx \"beta\" . ?x luc:score ?r } }",
    );
    let score = ["-", "a", "got", "1"].map(str::to_owned).to_vec();
    assert!(left.contains(&score), "{left:?}");
}

/// Spec: SPARQL 1.1 §5.1 and §18.2.2.5: a VALUES ends a basic graph pattern and a FILTER
/// doesn't: a search after the one keeps its option across the other, and an option on the
/// VALUES' other side is a statement no data has.
#[test]
fn a_search_after_a_values_keeps_its_option_across_a_filter() {
    let engine = alpha_engine();
    let wrong = wrong_answers(
        &engine,
        &[
            (
                "across a FILTER",
                "SELECT ?o ?r { VALUES ?k { 1 } ?o bds:search \"alpha\" . FILTER(?k = 1) \
                 ?o bds:relevance ?r }",
                &[&["alpha one", "1"]],
            ),
            (
                "across the VALUES",
                "SELECT ?o ?r { ?o bds:search \"alpha\" . VALUES ?k { 1 } FILTER(?k = 1) \
                 ?o bds:relevance ?r }",
                &[],
            ),
        ],
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §5.1: triple patterns with filters among them are one basic graph
/// pattern, so a list written out before a FILTER, one with a group inside too, is still the
/// argument of the search after it.
#[test]
fn a_search_reads_its_list_across_a_filter_with_a_group_inside() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         ex:a ex:l \"alpha\" ; ex:r ex:b .",
    );
    let list = "_:k <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> \"alpha\" ; \
                <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> \
                <http://www.w3.org/1999/02/22-rdf-syntax-ns#nil> .";
    for filter in ["FILTER(true)", "FILTER EXISTS { ex:a ex:r ex:b }"] {
        let query = format!("SELECT ?s {{ {list} {filter} ?s text:query _:k }}");
        answers_as_written(&engine, filter, &query, &[&["a"]]);
    }
}

/// Spec: SPARQL 1.1 §18.2.2.6: two groups side by side are joined, which the hits of a search
/// in one can start (`search_results_seed_the_joins`): of 5,000 labels, types and edges one is
/// the hit's, and no step reads more rows than that, however many groups each hang on the one
/// before and whichever is written first.
#[test]
fn a_group_beside_a_search_is_reached_from_its_hits() {
    let labels: String = (0..5000)
        .map(|i| match i {
            4321 => "ex:s4321 rdfs:label \"needle\" ; a ex:T ; ex:p ex:o4321 .\n".to_owned(),
            i => format!("ex:s{i} rdfs:label \"hay {i}\" ; a ex:T ; ex:p ex:o{i} .\n"),
        })
        .collect();
    let engine = engine_of(&format!(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         {labels}"
    ));
    let options = QueryOptions::default();
    let mut wrong = Vec::new();
    for query in [
        "SELECT ?s { { ?o bds:search \"needle\" } { ?s rdfs:label ?o } }",
        "SELECT ?s { { ?s rdfs:label ?o } { ?o bds:search \"needle\" } }",
        "SELECT ?s { { ?o bds:search \"needle\" } { ?s rdfs:label ?o } { ?s a ex:T } { ?s ex:p ?x } }",
        "SELECT ?s { { ?s ex:p ?x } { ?s a ex:T } { ?s rdfs:label ?o } { ?o bds:search \"needle\" } }",
    ] {
        assert_eq!(
            rows(&engine, query, &options),
            table(&[&["s4321"]]),
            "{query}"
        );
        let explanation = explain_query(&engine.snapshot(), &parsed(query), &options).unwrap();
        let steps: Vec<(&str, u64)> = explanation
            .steps
            .iter()
            .map(|s| (s.operator.as_str(), s.rows))
            .collect();
        if !steps.contains(&("text search", 1)) || steps.iter().any(|(_, rows)| *rows > 1) {
            wrong.push(format!("{query}: {steps:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // Asked to evaluate as written, each group is read where it stands: every label.
    let written = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    let query = parsed("SELECT ?s { { ?o bds:search \"needle\" } { ?s rdfs:label ?o } }");
    let explanation = explain_query(&engine.snapshot(), &query, &written).unwrap();
    assert!(explanation.steps.iter().any(|step| step.rows == 5000));
    // An output the search leaves unbound (the graph) is compatible with every subject.
    let unbound = "SELECT ?m { { (?s ?score ?l ?g) text:query \"needle\" } { ?g rdfs:label ?m } }";
    assert_eq!(
        count(&engine, &parsed(unbound), &options),
        5000,
        "{unbound}"
    );
}

/// Spec: SPARQL 1.1 §18.5 Join, within a query's memory: beside a third input, a search that
/// shares no variable with it doesn't come first. 3,000 subjects, each with its own label and
/// every label a hit: 3,000 answers in 64 MiB, where the search and the `VALUES` alone make
/// 9,000,000 pairs (two columns of ids, 144 MB).
#[test]
fn a_search_beside_two_inputs_makes_no_cross_product() {
    let n = 3000;
    let labels: String = (0..n)
        .map(|i| format!("ex:s{i} rdfs:label \"needle {i}\" .\n"))
        .collect();
    let engine = engine_of(&format!(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         {labels}"
    ));
    let subjects: String = (0..n).map(|i| format!("ex:s{i} ")).collect();
    let query = parsed(&format!(
        "SELECT ?s {{ VALUES ?s {{ {subjects} }} {{ ?s rdfs:label ?l }} \
         {{ ?l bds:search \"needle\" }} }}"
    ));
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(64 << 20), None),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    assert_eq!(count(&engine, &query, &options), n);
}

/// Spec: SPARQL 1.1 §18.5 Join, within a query's memory: a `VALUES` before the groups beside a
/// search starts the join, though the search is broader. 3,000 subjects share one hub, which has
/// 3,000 labels, every one a hit: 3,000 answers for the one subject named, in 64 MiB, where the
/// subjects of every hit make 9,000,000 rows. A `VALUES` that shares nothing changes no answer.
#[test]
fn a_values_before_a_search_s_groups_starts_the_join() {
    let n = 3000;
    let data: String = (0..n)
        .map(|i| format!("ex:s{i} ex:link ex:hub . ex:hub rdfs:label \"needle {i}\" .\n"))
        .collect();
    let prefixes = "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .";
    let engine = engine_of(&format!("{prefixes}\n{data}"));
    let groups = "{ ?s ex:link ?k } { ?k rdfs:label ?l } { ?l bds:search \"needle\" }";
    let query = parsed(&format!(
        "SELECT ?s ?l {{ VALUES ?s {{ ex:s0 }} {groups} }}"
    ));
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(64 << 20), None),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    assert_eq!(count(&engine, &query, &options), n);
    let one = engine_of(&format!(
        "{prefixes} ex:s0 ex:link ex:hub . ex:hub rdfs:label \"needle\" ."
    ));
    let query = format!("SELECT ?s ?n {{ VALUES ?n {{ 1 }} {groups} }}");
    answers_as_written(&one, "an unconnected VALUES", &query, &[&["s0", "1"]]);
}

/// Spec: SPARQL 1.1 §18.5 Join, within a query's memory: a group after a `VALUES` is a pattern of
/// its own: one statement picks its one subject, before it meets the 3,000 hits, which share a
/// hub with 3,000 subjects, 9,000,000 pairs.
#[test]
fn a_group_after_a_values_is_joined_whole() {
    let n = 3000;
    let data: String = (0..n)
        .map(|i| format!("ex:s{i} ex:link ex:hub . ex:hub ex:l \"needle {i}\" .\n"))
        .collect();
    let engine = engine_of(&format!(
        "@prefix ex: <http://example.com/> . ex:s0 a ex:Chosen .\n{data}"
    ));
    let query = "SELECT ?s ?l { { ?l bds:search \"needle\" } { ?k ex:l ?l } VALUES ?v { 1 } \
                 { ?s a ex:Chosen . ?s ex:link ?k } }";
    let rows = rows_within(&engine, 64 << 20, query);
    assert_eq!(rows.map(|rows| rows.len()), Ok(n));
}

/// Spec: SPARQL 1.1 §18.6, within a query's memory: two searches under `GRAPH ?g` meet over the
/// subjects they both find in a graph, not over the graph alone, whose 3,000 hits on each side
/// are 9,000,000 pairs, in one group or in two.
#[test]
fn searches_under_a_graph_variable_meet_over_their_subjects() {
    let n = 3000;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data: String = (0..n)
        .map(|i| format!("ex:s{i} ex:l \"alpha {i}\", \"beta {i}\" . "))
        .collect();
    let text = format!("{PREFIXES}INSERT DATA {{ GRAPH ex:g {{ {data} }} }}");
    let update = SparqlParser::new().parse_update(&text).unwrap();
    let mut tx = engine.transaction();
    nrese_sparql::apply_update(&mut tx, &update, &nrese_sparql::UpdateOptions::default()).unwrap();
    tx.commit().unwrap();
    for groups in [
        "{ ?s text:query \"alpha\" } { ?s text:query \"beta\" }",
        "?s text:query \"alpha\" . ?s text:query \"beta\"",
    ] {
        let query = format!("SELECT ?g ?s {{ GRAPH ?g {{ {groups} }} }}");
        let rows = rows_within(&engine, 64 << 20, &query);
        assert_eq!(rows.map(|rows| rows.len()), Ok(n), "{query}");
    }
}

/// Spec: SPARQL 1.1 §18.5, §18.6: beside a pattern with a search, a group that leaves out the solutions the
/// pattern has gives its others: by the values both bind, and in each graph by itself. The search runs once.
#[test]
fn a_group_beside_a_search_leaves_out_what_the_search_s_pattern_has() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let text = format!(
        "{PREFIXES}INSERT DATA {{ ex:a rdfs:label \"alpha\" ; ex:p ex:m ; ex:q ex:m . ex:b ex:q ex:m .
        GRAPH ex:g1 {{ ex:a rdfs:label \"alpha\" ; ex:p ex:m . ex:b ex:q ex:m }}
        GRAPH ex:g2 {{ ex:b rdfs:label \"alpha\" ; ex:p ex:m . ex:a ex:q ex:m }} }}"
    );
    let update = SparqlParser::new().parse_update(&text).unwrap();
    let mut tx = engine.transaction();
    nrese_sparql::apply_update(&mut tx, &update, &nrese_sparql::UpdateOptions::default()).unwrap();
    tx.commit().unwrap();
    let pattern = "?x luc:idx \"alpha\" ; ex:p ?y";
    let both = |group: &str| {
        format!("{{ {pattern} }} UNION {{ {group} FILTER NOT EXISTS {{ {pattern} }} }}")
    };
    let stated = both("?x ex:q ?y");
    let unbound = both("VALUES (?x ?y) { (ex:a UNDEF) (ex:b UNDEF) }");
    let wrong = wrong_answers(
        &engine,
        &[
            (
                "one graph",
                &format!("SELECT ?x ?y {{ {stated} }}"),
                &[&["a", "m"], &["b", "m"]],
            ),
            (
                "each graph",
                &format!("SELECT ?g ?x {{ GRAPH ?g {{ {stated} }} }}"),
                &[&["g1", "a"], &["g1", "b"], &["g2", "a"], &["g2", "b"]],
            ),
            (
                "an unbound value",
                &format!("SELECT ?x ?y {{ {unbound} }}"),
                &[&["a", "m"], &["b", "-"]],
            ),
            (
                "a limit",
                &format!("SELECT (COUNT(*) AS ?n) {{ SELECT * {{ {stated} }} LIMIT 1 }}"),
                &[&["1"]],
            ),
        ],
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
    let query = parsed(&format!("SELECT ?x ?y {{ {stated} }}"));
    let plan = explain_query(&engine.snapshot(), &query, &QueryOptions::default()).unwrap();
    let searches = plan.steps.iter().filter(|s| s.operator == "text search");
    assert_eq!(searches.count(), 1, "{:?}", plan.steps);
}

/// Spec: SPARQL 1.1 §18.5 Join: groups side by side in a part of the query that holds no search
/// are joined as in any query, and so are those with a relation computed from geometries, which
/// no statement holds. `ex:a`, labelled "needle", lies in `ex:box` and is a `ex:T` that `ex:p`
/// leads from.
#[test]
fn groups_away_from_a_search_and_geometries_beside_one_are_joined() {
    let engine = engine_of(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         @prefix geo: <http://www.opengis.net/ont/geosparql#> .
         ex:box geo:asWKT \"POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))\"^^geo:wktLiteral .
         ex:a geo:asWKT \"POINT(1 1)\"^^geo:wktLiteral ; rdfs:label \"needle\" ; a ex:T ; ex:p ex:o .
         ex:b geo:asWKT \"POINT(20 2)\"^^geo:wktLiteral ; rdfs:label \"needle too\" ; a ex:T .",
    );
    let (hits, groups) = (
        "{ ?l bds:search \"needle\" } { ?s rdfs:label ?l }",
        "{ ?s a ex:T } { ?s ex:p ?o }",
    );
    let within = "<http://www.opengis.net/ont/geosparql#sfWithin>";
    let one: &[&[&str]] = &[&["a"]];
    let cases = [
        (
            "a subquery",
            format!("{hits} {{ SELECT ?s {{ {groups} }} }}"),
            one,
        ),
        (
            "an OPTIONAL",
            format!("{hits} OPTIONAL {{ {groups} }} FILTER(BOUND(?o))"),
            one,
        ),
        (
            "an EXISTS",
            format!("{hits} FILTER EXISTS {{ {groups} }}"),
            one,
        ),
        (
            "a UNION",
            format!("{{ {hits} {{ ?s ex:p ?n }} }} UNION {{ {groups} }}"),
            &[&["a"], &["a"]],
        ),
        (
            "a geometry relation after them",
            format!("{hits} {{ ?s {within} ex:box }}"),
            one,
        ),
        (
            "one before them",
            format!("{{ ?s {within} ex:box . ?s a ex:T }} {hits}"),
            one,
        ),
        (
            "one between them",
            format!(
                "{{ ?l bds:search \"needle\" }} {{ ?s {within} ?box }} {{ ?s rdfs:label ?l }} {{ ?box <http://www.opengis.net/ont/geosparql#asWKT> ?w }} FILTER(?box != ?s)"
            ),
            one,
        ),
    ];
    let cases: Vec<(&str, String, &[&[&str]])> = (cases.into_iter())
        .map(|(name, pattern, want)| (name, format!("SELECT ?s {{ {pattern} }}"), want))
        .collect();
    let cases: Vec<(&str, &str, &[&[&str]])> = (cases
        .iter()
        .map(|(name, query, want)| (*name, query.as_str(), *want)))
    .collect();
    let wrong = wrong_answers(&engine, &cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §18.5 Join, within a query's memory: beside searches in groups of their own
/// a plain group is read from the rows, never on its own. 3,000 labels of one hub are hits of
/// the one search, one of them of the other, and 3,000 subjects link to the hub: its labels and
/// its subjects are 9,000,000 pairs, the answers 3,000, in 64 MiB. So too after a `VALUES`,
/// and where a triple joins the two searches' hits. A request to evaluate as written has each
/// group evaluated on its own, which the first of these queries allows.
#[test]
fn two_searches_meet_before_the_groups_beside_them() {
    let n = 3000;
    let data: String = (0..n)
        .map(|i| {
            let rare = if i == 0 { "rare " } else { "" };
            format!("ex:s{i} ex:link ex:hub . ex:hub rdfs:label \"needle {rare}{i}\" .\n")
        })
        .collect();
    let engine = engine_of(&format!(
        "@prefix ex: <http://example.com/> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         {data}"
    ));
    let (needle, rare) = ("{ ?l bds:search \"needle\" }", "{ ?l bds:search \"rare\" }");
    let pairs = "{ ?k rdfs:label ?l . ?s ex:link ?k }";
    for (groups, n, as_written) in [
        (
            format!("{needle} {rare} {{ ?k rdfs:label ?l }} {{ ?s ex:link ?k }}"),
            n,
            false,
        ),
        (
            format!("{needle} {rare} {{ ?k rdfs:label ?l }} {{ ?s ex:link ?k }}"),
            n,
            true,
        ),
        (format!("{rare} {needle} {pairs}"), n, false),
        (format!("{pairs} {needle} {rare}"), n, false),
        (
            format!(
                "{needle} {{ ?m bds:search \"rare\" }} {{ ?k rdfs:label ?l }} {{ ?k rdfs:label ?m }}"
            ),
            n,
            false,
        ),
    ] {
        let query = parsed(&format!("SELECT ?s ?l {{ {groups} }}"));
        let options = QueryOptions {
            as_written,
            resources: nrese_sparql::Resources {
                memory: nrese_exec::Envelope::new(Some(64 << 20), None),
                ..Default::default()
            },
            ..QueryOptions::default()
        };
        assert_eq!(count(&engine, &query, &options), n, "{groups} {as_written}");
    }
}

/// Spec: two searches whose subjects a statement links cost no pair of their subjects: 300
/// subjects share one literal, two or three on each side, 90,000 pairs past the 1 MiB given, and
/// one statement links `a0` to `b0`.
#[test]
fn two_searches_a_statement_links_read_no_pairs_of_their_subjects() {
    let mut turtle = String::from("@prefix ex: <http://example.com/> . ex:a0 ex:link ex:b0 .\n");
    for i in 0..300 {
        let (half, kind) = (i % 2, i % 3);
        turtle.push_str(&format!(
            "ex:a{i} ex:p \"alpha\" ; ex:g \"gamma {kind}\" ; ex:i \"eta {half}\" .\n"
        ));
        turtle.push_str(&format!(
            "ex:b{i} ex:q \"beta\" ; ex:h \"delta {kind}\" ; ex:j \"iota {half}\" .\n"
        ));
    }
    let engine = engine_of(&turtle);
    let want = vec![vec![ex("a0").to_string(), ex("b0").to_string()]];
    let mut wrong = Vec::new();
    for (left, right) in [
        ("(ex:p \"alpha\")", "(ex:q \"beta\")"),
        ("(ex:i \"eta\")", "(ex:j \"iota\")"),
        ("(ex:g \"gamma\")", "(ex:h \"delta\")"),
    ] {
        let query = format!(
            "SELECT ?a ?b {{ ?a text:query {left} . ?b text:query {right} . ?a ex:link ?b }}"
        );
        let got = rows_within(&engine, 1 << 20, &query);
        if got.as_ref() != Ok(&want) {
            wrong.push(format!("{left}, {right}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: a search's rows are held once: the subjects of one literal, 16 bytes each, answer an
/// ASK within the memory their one table takes to grow, and a quarter more. Beside a search
/// without a match they are not read: the answer needs less than their table.
#[test]
fn a_search_holds_the_subjects_of_a_literal_once() {
    let subjects = 1 << 15;
    let mut turtle = String::from("@prefix ex: <http://example.com/> .\n");
    for i in 0..subjects {
        turtle.push_str(&format!("ex:s{i} ex:p \"alpha\" .\n"));
    }
    let engine = engine_of(&turtle);
    let alone = "?s text:query (ex:p \"alpha\")";
    let beside = format!("{alone} . ?t text:query (ex:p \"none\") . ?s ex:link ?t");
    for (bytes, body, holds) in [(5 << 18, alone, "true"), (1 << 18, &beside, "false")] {
        let got = rows_within(&engine, bytes, &format!("ASK {{ {body} }}"));
        assert_eq!(got, Ok(vec![vec![holds.to_owned()]]), "{body}");
    }
}

/// What ties the two searches of a drawn query: a statement between their subjects, a chain
/// of two, one subject, a `BIND`, one rank variable, a `FILTER`, the graph alone, or nothing;
/// or three or four searches of one subject, beside a hub most of them match ([`hub`]). Not a
/// path or a `VALUES` row: the basic graph pattern with both searches is evaluated before
/// either is seen, so their matches are paired whole. So are a `FILTER`'s, which is read
/// after its group: its queries are judged by their rows only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Tie {
    Statement,
    Chain,
    Subject,
    Bind,
    Rank,
    Filter,
    Graph,
    Hub,
    Nothing,
}

/// A drawn query's data, text, answers where the drawing knows them, and how many subjects
/// its searches match.
struct Drawn {
    engine: Engine,
    query: String,
    want: Option<Vec<Vec<String>>>,
    hits: usize,
    shape: String,
}

/// Three or four searches of `?s` in a drawn order. Each matches 300 literals or 20: of the
/// hub `c`, but for one search or two, whose literals are each a subject's own; and one or
/// two of `a`, which all of them match. So the hub's pairs are thousands, and no answer. In
/// half the queries one search has all its literals of `a`, and the others two: then every
/// pair of searches has more rows than either, the hub's by far the most.
fn hub(rng: &mut Rng) -> Drawn {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let searches = 3 + rng.below(2);
    let grows = rng.below(2) == 0;
    let mut without = [rng.below(searches); 2];
    if !grows {
        without[1] = rng.below(searches);
    }
    let (mut order, mut hits, mut answers) = (Vec::new(), 0, 1);
    for search in 0..searches {
        let matches = *rng.pick(&[20, 300, 300]);
        let common = match (grows, search == without[0]) {
            (true, true) => matches,
            (true, false) => 2,
            (false, _) => 1 + rng.below(2),
        };
        for i in 0..matches {
            let subject = match (i < common, without.contains(&search)) {
                (true, _) => "a".to_owned(),
                (false, true) => format!("o{search}x{i}"),
                (false, false) => "c".to_owned(),
            };
            let literal = Literal::new_simple_literal(format!("word{search} {i}"));
            let property = ex(&format!("p{search}"));
            tx.insert(Quad::new(ex(&subject), property, literal, GraphName::DefaultGraph).as_ref());
        }
        let place = usize::try_from(rng.below(search + 1)).unwrap();
        order.insert(
            place,
            format!("?s text:query (ex:p{search} \"word{search}\") ."),
        );
        hits += usize::try_from(matches).unwrap();
        answers *= usize::try_from(common).unwrap();
    }
    tx.commit().unwrap();
    Drawn {
        engine,
        query: format!("SELECT ?s {{ {} }}", order.join(" ")),
        want: Some(vec![vec!["a".to_owned()]; answers]),
        hits,
        shape: format!("Hub, {searches} searches, without the hub {without:?}"),
    }
}

/// Two searches, or three, whose subjects are `a0`, `a1`, … and `b0`, `b1`, …, tied by `tie`:
/// few or many subjects a side, over one literal, three, or one each. Every subject has
/// statements of the tie's properties that lead nowhere, so none is rare, and a few lead
/// from one side to the other. Of a tie's `round`s, every other is under `GRAPH ?g` where
/// the tie can be, and half have many subjects a side with a literal each: many matches
/// before a subject is known.
fn drawn(rng: &mut Rng, tie: Tie, round: usize) -> Drawn {
    if tie == Tie::Hub {
        return hub(rng);
    }
    let few = matches!(tie, Tie::Nothing | Tie::Graph);
    let sizes: &[u64] = if few { &[1, 3, 20] } else { &[1, 3, 300, 300] };
    let many = round % 4 < 2;
    let sides = [(); 2].map(|()| match many {
        true => sizes[sizes.len() - 1],
        false => *rng.pick(sizes),
    });
    let literals = sides.map(|n| match many || tie == Tie::Rank {
        true => n,
        false => *rng.pick(&[1, 3, n]),
    });
    let in_graph =
        matches!(tie, Tie::Statement | Tie::Chain | Tie::Subject) && round.is_multiple_of(2);
    let third = rng.below(4) == 0;
    let graph: GraphName = match in_graph {
        true => ex("g").into(),
        false => GraphName::DefaultGraph,
    };
    let mut quads = Vec::new();
    let mut state = |s: String, p: &str, o: Term| {
        // By the graph alone: a subject's number says in which of three it is.
        let own = s
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .parse::<u64>();
        let graph = match (tie, own) {
            (Tie::Graph, Ok(i)) => ex(&format!("g{}", i % 3)).into(),
            _ => graph.clone(),
        };
        quads.push(Quad::new(ex(&s), ex(p), o, graph));
    };
    // The one subject both sides have, where the tie is one: the first of each.
    let one = matches!(tie, Tie::Subject | Tie::Bind | Tie::Filter);
    let right = |i: u64| match one && i == 0 {
        true => "a0".to_owned(),
        false => format!("b{i}"),
    };
    for i in 0..sides[0] {
        let text = format!("alpha {}", i % literals[0]);
        state(
            format!("a{i}"),
            "p",
            Literal::new_simple_literal(text).into(),
        );
        state(format!("a{i}"), "link", ex(&format!("n{i}")).into());
        state(format!("a{i}"), "self", ex(&format!("a{i}")).into());
        if i < 2 {
            state(
                format!("a{i}"),
                "r",
                Literal::new_simple_literal("gamma").into(),
            );
        }
    }
    for i in 0..sides[1] {
        let text = format!("beta {}", i % literals[1]);
        state(right(i), "q", Literal::new_simple_literal(text).into());
        let step = if tie == Tie::Chain { "next" } else { "link" };
        state(format!("m{i}"), step, ex(&right(i)).into());
    }
    let mut pairs: Vec<(u64, u64)> = Vec::new();
    match tie {
        Tie::Subject | Tie::Bind | Tie::Filter => pairs.push((0, 0)),
        Tie::Rank => {}
        Tie::Nothing | Tie::Graph => {
            pairs.extend((0..sides[0]).flat_map(|a| (0..sides[1]).map(move |b| (a, b))));
            pairs.retain(|(a, b)| tie == Tie::Nothing || a % 3 == b % 3);
        }
        _ => pairs.extend((0..sides[0].min(sides[1]).min(1 + rng.below(3))).map(|i| (i, i))),
    }
    for &(a, b) in &pairs {
        match tie {
            Tie::Statement => state(format!("a{a}"), "link", ex(&right(b)).into()),
            Tie::Chain => {
                state(format!("a{a}"), "link", ex(&format!("k{a}")).into());
                state(format!("k{a}"), "next", ex(&right(b)).into());
            }
            _ => {}
        }
    }
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in &quads {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let mut search = |subject: &str, property: &str, word: &str, rank: &str| {
        let own = format!("?{word}");
        match tie == Tie::Rank || rng.below(2) == 0 {
            true => format!("{own} bds:search \"{word}\"{rank} . {subject} ex:{property} {own} ."),
            false => format!("{subject} text:query (ex:{property} \"{word}\") ."),
        }
    };
    let rank = if tie == Tie::Rank {
        " ; bds:rank ?rank"
    } else {
        ""
    };
    let first = search("?a", "p", "alpha", rank);
    let second = search(
        if tie == Tie::Subject { "?a" } else { "?b" },
        "q",
        "beta",
        rank,
    );
    let more = match third {
        true => search("?a", "r", "gamma", ""),
        false => String::new(),
    };
    // A statement of one variable, twice: it ties nothing.
    let more = match rng.below(4) {
        0 => format!("{more} ?a ex:self ?a . ?a ex:self ?again . ?again ex:self ?again ."),
        _ => more,
    };
    let between = match tie {
        Tie::Statement => "?a ex:link ?b .".to_owned(),
        Tie::Chain => "?a ex:link ?via . ?via ex:next ?b .".to_owned(),
        Tie::Bind => "BIND(?a AS ?b)".to_owned(),
        Tie::Filter => "FILTER(?a = ?b)".to_owned(),
        _ => String::new(),
    };
    let body = match tie {
        Tie::Bind => format!("{first} {more} {between} {second}"),
        _ => format!("{first} {second} {between} {more}"),
    };
    let body = if in_graph || tie == Tie::Graph {
        format!("GRAPH ?g {{ {body} }}")
    } else {
        body
    };
    let ends = if tie == Tie::Subject { "?a" } else { "?a ?b" };
    let row = |&(a, b): &(u64, u64)| match tie {
        Tie::Subject => vec![format!("a{a}")],
        _ => vec![format!("a{a}"), right(b)],
    };
    pairs.retain(|&(a, _)| !third || a < 2);
    let hits = sides[0] + sides[1] + if third { sides[0].min(2) } else { 0 };
    Drawn {
        engine,
        query: format!("SELECT {ends} {{ {body} }}"),
        want: (tie != Tie::Rank).then(|| sorted(pairs.iter().map(row).collect())),
        hits: usize::try_from(hits).unwrap(),
        shape: format!("{tie:?}, in a graph: {in_graph}, {sides:?} subjects over {literals:?}"),
    }
}

/// Spec: a query of two or three text searches needs memory in proportion to the subjects
/// they match and to its answer, whatever [`Tie`] they have: `PER_ROW` bytes each beside a fixed
/// part. So no two searches' matches are paired whole while something still ties them. Its
/// rows are those the drawing knows, and those of the evaluation without a limit.
#[test]
fn seeded_searches_need_memory_in_proportion_to_their_matches_and_answers() {
    const PER_ROW: usize = 256;
    const FIXED: usize = 64 << 10;
    let ties = [
        Tie::Statement,
        Tie::Chain,
        Tie::Subject,
        Tie::Bind,
        Tie::Rank,
        Tie::Filter,
        Tie::Graph,
        Tie::Hub,
        Tie::Nothing,
    ];
    let mut rng = Rng::seeded(0x5ea2c4);
    let mut wrong = Vec::new();
    for case in 0..180 {
        let tie = ties[case % ties.len()];
        let drawn = drawn(&mut rng, tie, case / ties.len());
        let free = QueryOptions {
            as_written: true,
            ..QueryOptions::default()
        };
        let free = sorted(rows(&drawn.engine, &drawn.query, &free));
        let bytes = FIXED + PER_ROW * (drawn.hits + free.len());
        let within = rows_within(&drawn.engine, bytes, &drawn.query).map(|rows| {
            let local = |value: &String| value.trim_matches(['<', '>']).replace(EX, "");
            sorted(
                rows.iter()
                    .map(|row| row.iter().map(local).collect())
                    .collect(),
            )
        });
        if drawn.want.as_ref().is_some_and(|want| *want != free) {
            wrong.push(format!("ANSWER {}: {}", drawn.shape, drawn.query));
        } else if tie != Tie::Filter && within.as_ref() != Ok(&free) {
            let got = within.map(|rows| rows.len());
            wrong.push(format!(
                "MEMORY {}, {bytes} bytes: {}: {got:?}",
                drawn.shape, drawn.query
            ));
        }
    }
    assert!(wrong.is_empty(), "{} of 180: {wrong:#?}", wrong.len());
}

/// Spec: a search that matches nothing answers no rows, whatever value stands for its rank. The
/// value, 1 MiB here, is held for the matches alone: within 1 MiB of memory the search answers,
/// in the default graph and under `GRAPH ?g`.
#[test]
fn a_search_without_a_match_holds_no_value_put_in() {
    let (engine, rank) = (engine(), "x".repeat(1 << 20));
    let search = format!(r#"?l bds:search "nowhere" ; bds:rank "{rank}""#);
    for group in [search.clone(), format!("GRAPH ?g {{ {search} }}")] {
        let found = rows_within(&engine, 1 << 20, &format!("SELECT * {{ {group} }}"));
        assert_eq!(found, Ok(Vec::new()));
    }
}
