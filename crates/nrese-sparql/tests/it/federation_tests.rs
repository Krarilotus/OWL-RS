//! SERVICE (native/federation.rs) against a client whose "endpoint" is a second engine:
//! the answers equal the same data read locally through GRAPH, joins send the bound
//! values as VALUES in chunks, and SILENT turns failures into one empty solution.

use std::sync::{Arc, Mutex};

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{BlankNode, GraphName, Literal, NamedNode, Quad, Term, Triple, Variable};
use nrese_sparql::{
    CancellationToken, QueryEvaluationError, QueryOptions, QueryResults, ServiceCall,
    ServiceClient, ServiceResults, Services, evaluate_query, explain_query,
};
use nrese_sparql_syntax::SparqlParser;

const EX: &str = "http://example.com/";
const REMOTE: &str = "http://remote.example/sparql";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

/// An endpoint that is an engine in the same process, recording the queries it gets.
struct Endpoint {
    engine: Engine,
    queries: Mutex<Vec<String>>,
    fail: bool,
}

impl ServiceClient for Endpoint {
    fn select(
        &self,
        endpoint: &str,
        query: &str,
        _call: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        assert_eq!(endpoint, REMOTE);
        self.queries.lock().unwrap().push(query.to_owned());
        if self.fail {
            return Err(QueryEvaluationError::Service("the endpoint is down".into()));
        }
        let parsed = SparqlParser::new()
            .parse_query(query)
            .map_err(|error| QueryEvaluationError::Service(error.into()))?;
        let snapshot = self.engine.snapshot();
        let QueryResults::Solutions(solutions) =
            evaluate_query(&snapshot, &parsed, &QueryOptions::default())?
        else {
            return Err(QueryEvaluationError::Service("not a SELECT".into()));
        };
        let variables = solutions.variables().to_vec();
        let mut rows = Vec::new();
        for solution in solutions {
            let solution = solution?;
            rows.push(variables.iter().map(|v| solution.get(v).cloned()).collect());
        }
        Ok(ServiceResults { variables, rows })
    }
}

/// Local data: people and where they live. Remote data: cities and their countries.
fn data() -> (Vec<Quad>, Vec<Quad>) {
    let mut local = Vec::new();
    let mut remote = Vec::new();
    for i in 0..600 {
        local.push(Quad::new(
            ex(&format!("person{i}")),
            ex("livesIn"),
            ex(&format!("city{}", i % 450)),
            GraphName::DefaultGraph,
        ));
    }
    for c in 0..400 {
        remote.push(Quad::new(
            ex(&format!("city{c}")),
            ex("country"),
            ex(&format!("country{}", c % 7)),
            GraphName::DefaultGraph,
        ));
        remote.push(Quad::new(
            ex(&format!("city{c}")),
            ex("name"),
            Literal::new_simple_literal(format!("City {c}")),
            GraphName::DefaultGraph,
        ));
    }
    (local, remote)
}

/// Spec (SPARQL 1.1 Federated Query §4; docs/design/ql-rewriting.md §3): an `EXISTS` that calls an endpoint calls it as
/// often under OWL 2 QL as without it, also where one solution outside has a value for a search's node and one hasn't.
#[test]
fn an_exists_with_a_search_and_a_service_asks_it_as_often_when_rewritten() {
    use nrese_sparql::ql::{Closure, QlRewriting};
    let mut tx_data = data();
    let label = Literal::new_simple_literal("alpha");
    tx_data.0.push(Quad::new(
        ex("a"),
        ex("label"),
        label,
        GraphName::DefaultGraph,
    ));
    let local = engine(&tx_data.0);
    let schema = "PREFIX ex: <http://example.com/> PREFIX owl: <http://www.w3.org/2002/07/owl#>
        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> INSERT DATA { ex:a a ex:C .
        ex:C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom owl:Thing ] }";
    let update = SparqlParser::new().parse_update(schema).unwrap();
    let mut tx = local.transaction();
    nrese_sparql::apply_update(&mut tx, &update, &nrese_sparql::UpdateOptions::default()).unwrap();
    tx.commit().unwrap();
    let text = format!(
        "PREFIX ex: <http://example.com/> PREFIX luc: <http://www.ontotext.com/owlim/lucene#>
        SELECT ?k {{ VALUES (?k ?z) {{ (1 ex:a) (2 UNDEF) }} FILTER EXISTS {{ ?z ex:p _:m ; luc:idx \"alpha\" .
        ex:a ex:p _:m ; luc:score ?r . SERVICE <{REMOTE}> {{ ex:city1 ex:country ?c }} }} }}"
    );
    let asked = [false, true].map(|ql| {
        let endpoint = Arc::new(Endpoint {
            engine: engine(&tx_data.1),
            queries: Mutex::default(),
            fail: false,
        });
        let options = QueryOptions {
            services: Some(Services(endpoint.clone())),
            ql: ql.then(|| Arc::new(QlRewriting::new(Closure { lists: true }))),
            ..QueryOptions::default()
        };
        rows(&local, &text, &options).unwrap();
        endpoint.queries.lock().unwrap().len()
    });
    assert!(asked[0] > 0 && asked[0] == asked[1], "{asked:?}");
}

/// Spec (SPARQL 1.1 §18.6): no solution is left to test, so no endpoint is asked: also where the query itself chooses
/// between two by `BOUND`, and the call stands in an `EXISTS` inside the one chosen.
#[test]
fn a_choice_by_bound_over_no_solutions_asks_no_endpoint() {
    let call = format!("SERVICE <{REMOTE}> {{ ?s ?p ?o }}");
    for (text, asked) in [
        (
            format!(
                "SELECT ?x {{ VALUES ?x {{}} FILTER(IF(BOUND(?x), true, EXISTS {{ FILTER EXISTS {{ {call} }} }})) }}"
            ),
            0,
        ),
        (
            format!(
                "SELECT ?x {{ VALUES ?x {{}} FILTER(IF(BOUND(?x), EXISTS {{ {call} }}, EXISTS {{ {call} }})) }}"
            ),
            0,
        ),
        (
            format!(
                "SELECT ?k {{ VALUES ?k {{ 1 }} FILTER(IF(BOUND(?x), true, EXISTS {{ {call} }})) }}"
            ),
            1,
        ),
    ] {
        for as_written in [false, true] {
            let endpoint = Arc::new(Endpoint {
                engine: engine(&data().1),
                queries: Mutex::default(),
                fail: false,
            });
            let options = QueryOptions {
                services: Some(Services(endpoint.clone())),
                as_written,
                ..QueryOptions::default()
            };
            rows(&engine(&[]), &text, &options).unwrap();
            assert_eq!(
                endpoint.queries.lock().unwrap().len(),
                asked,
                "{as_written}: {text}"
            );
        }
    }
}

fn engine(quads: &[Quad]) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in quads {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

fn rows(engine: &Engine, text: &str, options: &QueryOptions) -> Result<Vec<String>, String> {
    let query = SparqlParser::new().parse_query(text).unwrap();
    let snapshot = engine.snapshot();
    let results = evaluate_query(&snapshot, &query, options).map_err(|e| e.to_string())?;
    let QueryResults::Solutions(solutions) = results else {
        panic!("solutions")
    };
    let variables = solutions.variables().to_vec();
    let mut out: Vec<String> = solutions
        .map(|s| {
            let s = s.unwrap();
            variables
                .iter()
                .map(|v| s.get(v).map_or("-".to_owned(), ToString::to_string))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    out.sort();
    Ok(out)
}

#[test]
fn service_answers_equal_the_same_data_read_locally() {
    let (local, remote) = data();
    let endpoint = Arc::new(Endpoint {
        engine: engine(&remote),
        queries: Mutex::default(),
        fail: false,
    });
    let federated = engine(&local);
    // The same data in one store, the remote part in a named graph.
    let graph = NamedNode::new_unchecked(REMOTE);
    let combined: Vec<Quad> = local
        .iter()
        .cloned()
        .chain(remote.iter().map(|q| {
            Quad::new(
                q.subject.clone(),
                q.predicate.clone(),
                q.object.clone(),
                graph.clone(),
            )
        }))
        .collect();
    let combined = engine(&combined);
    let options = QueryOptions {
        services: Some(Services(endpoint.clone())),
        ..QueryOptions::default()
    };
    for (body, bind_requests) in [
        // Alone: one request.
        (
            "{remote ?city <http://example.com/country> ?country }",
            Some(1),
        ),
        // Joined: the 450 distinct cities go as VALUES in chunks of 200.
        (
            "?person <http://example.com/livesIn> ?city . {remote ?city <http://example.com/country> ?country ; <http://example.com/name> ?name }",
            Some(3),
        ),
        // The SERVICE written first: the local pattern still binds it.
        (
            "{remote ?city <http://example.com/country> <http://example.com/country3> } ?person <http://example.com/livesIn> ?city",
            Some(3),
        ),
        // OPTIONAL: people in cities the endpoint doesn't know keep their row.
        (
            "?person <http://example.com/livesIn> ?city OPTIONAL { {remote ?city <http://example.com/country> ?country } }",
            Some(3),
        ),
        // A filter on both sides, applied locally after the join.
        (
            "?person <http://example.com/livesIn> ?city . {remote ?city <http://example.com/name> ?name } FILTER(STRENDS(?name, \"7\"))",
            None,
        ),
    ] {
        let federated_query = format!(
            "SELECT * WHERE {{ {} }}",
            body.replace("{remote", &format!("SERVICE <{REMOTE}> {{"))
        );
        let local_query = format!(
            "SELECT * WHERE {{ {} }}",
            body.replace("{remote", &format!("GRAPH <{REMOTE}> {{"))
        );
        endpoint.queries.lock().unwrap().clear();
        let answers = rows(&federated, &federated_query, &options).unwrap();
        let expected = rows(&combined, &local_query, &QueryOptions::default()).unwrap();
        assert_eq!(answers, expected, "{federated_query}");
        assert!(!answers.is_empty(), "{federated_query}");
        let sent = endpoint.queries.lock().unwrap().clone();
        if let Some(count) = bind_requests {
            assert_eq!(sent.len(), count, "{federated_query}: {sent:#?}");
        }
        if sent.len() > 1 {
            assert!(sent.iter().all(|q| q.contains("VALUES")), "{sent:#?}");
        }
        let parsed = SparqlParser::new().parse_query(&federated_query).unwrap();
        assert_eq!(
            explain_query(&federated.snapshot(), &parsed, &options)
                .unwrap()
                .executor,
            "native"
        );
    }
}

/// Spec: SPARQL 1.1 Federated Query §2: the endpoint evaluates the block, so its rows are the
/// ones the endpoint's data gives. Here the block's two triples share no variable, only a path
/// links them (`a/:partOf*`, then a pattern on the path's end).
#[test]
fn a_service_block_with_a_pattern_after_a_path_gives_its_rows() {
    let quad = |s: &str, p: NamedNode, o: Term| Quad::new(ex(s), p, o, GraphName::DefaultGraph);
    let a = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let label = |l: &str| Term::from(Literal::new_simple_literal(l));
    let options = QueryOptions {
        services: Some(Services(Arc::new(Endpoint {
            engine: engine(&[
                quad("rex", a.clone(), ex("Dog").into()),
                quad("tom", a, ex("Cat").into()),
                quad("Dog", ex("partOf"), ex("Mammal").into()),
                quad("Cat", ex("partOf"), ex("Mammal").into()),
                quad("Dog", ex("label"), label("dog")),
                quad("Cat", ex("label"), label("cat")),
                quad("Mammal", ex("label"), label("mammal")),
            ]),
            queries: Mutex::default(),
            fail: false,
        }))),
        ..QueryOptions::default()
    };
    let local = engine(&[
        quad("rex", ex("owner"), ex("ann").into()),
        quad("tom", ex("owner"), ex("bob").into()),
    ]);
    let expected = Ok(vec![
        format!("<{EX}rex> \"dog\""),
        format!("<{EX}rex> \"mammal\""),
        format!("<{EX}tom> \"cat\""),
        format!("<{EX}tom> \"mammal\""),
    ]);
    for beside in [String::new(), format!("?x <{EX}owner> ?o .")] {
        let answers = ["", "SILENT"].map(|silent| {
            let query = format!(
                "SELECT ?x ?l WHERE {{ {beside} SERVICE {silent} <{REMOTE}> \
                 {{ ?x a/<{EX}partOf>* ?c . ?c <{EX}label> ?l }} }}"
            );
            rows(&local, &query, &options)
        });
        assert_eq!(answers, [expected.clone(), expected.clone()], "{beside}");
    }
}

#[test]
fn silent_services_fail_into_one_empty_solution() {
    let (local, remote) = data();
    let federated = engine(&local);
    let down = QueryOptions {
        services: Some(Services(Arc::new(Endpoint {
            engine: engine(&remote),
            queries: Mutex::default(),
            fail: true,
        }))),
        ..QueryOptions::default()
    };
    let off = QueryOptions::default();
    let query = |silent: &str| {
        format!(
            "SELECT ?person ?country WHERE {{ ?person <{EX}livesIn> <{EX}city1> . SERVICE {silent} <{REMOTE}> {{ <{EX}city1> <{EX}country> ?country }} }}"
        )
    };
    for options in [&down, &off] {
        let error = rows(&federated, &query(""), options).unwrap_err();
        assert!(
            error.contains("down") || error.contains("not enabled"),
            "{error}"
        );
        // SILENT: the endpoint's part is one solution without bindings.
        let answers = rows(&federated, &query("SILENT"), options).unwrap();
        assert_eq!(answers.len(), 2, "{answers:?}");
        assert!(answers.iter().all(|row| row.ends_with(" -")), "{answers:?}");
    }
}

/// An endpoint whose answer is made from the query text it gets.
struct Canned(Box<dyn Fn(&str) -> ServiceResults + Send + Sync>);

impl ServiceClient for Canned {
    fn select(
        &self,
        endpoint: &str,
        query: &str,
        _call: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        assert_eq!(endpoint, REMOTE);
        Ok((self.0)(query))
    }
}

fn canned(answer: impl Fn(&str) -> ServiceResults + Send + Sync + 'static) -> QueryOptions {
    QueryOptions {
        services: Some(Services(Arc::new(Canned(Box::new(answer))))),
        ..QueryOptions::default()
    }
}

fn count(n: u64) -> Vec<String> {
    vec![Literal::new_typed_literal(n.to_string(), nrese_rdf::vocab::xsd::INTEGER).to_string()]
}

/// Spec: Federated Query §4: an endpoint gets the block as it is written, the options of its searches
/// too, whose meaning is the endpoint's.
#[test]
fn an_endpoint_gets_the_options_of_its_searches_in_the_order_written() {
    let sent = Arc::new(Mutex::new(String::new()));
    let kept = Arc::clone(&sent);
    let options = QueryOptions {
        as_written: true,
        ..canned(move |query| {
            query.clone_into(&mut kept.lock().unwrap());
            ServiceResults {
                variables: Vec::new(),
                rows: Vec::new(),
            }
        })
    };
    let query = format!(
        "PREFIX luc: <http://www.ontotext.com/owlim/lucene#> SELECT * {{ SERVICE <{REMOTE}> {{
         ?x luc:idx \"a\" . ?y luc:idx \"b\" . ?y luc:score ?second . ?x luc:score ?first }} }}"
    );
    assert_eq!(rows(&engine(&[]), &query, &options), Ok(Vec::new()));
    let sent = sent.lock().unwrap();
    let at = |name: &str| sent.rfind(name).unwrap_or_else(|| panic!("{name}: {sent}"));
    assert!(at("?second") < at("?first"), "{sent}");
}

/// A blank node label in an endpoint's answer names a node of that answer only (SPARQL 1.1
/// Query Results JSON §3.2.2 and XML §2.3.1: labels are scoped to the results document): the
/// same label twice in one answer is one node; in two answers, or in an answer and the store,
/// two nodes that don't join. Triple terms holding one are scoped the same way.
#[test]
fn remote_blank_nodes_are_local_to_their_answer() {
    let blank = || BlankNode::new_unchecked("b0");
    // Every answer: two rows, each with `_:b0` for ?x and `<< _:b0 :p :o >>` for ?t,
    // as far as the query mentions them.
    let options = canned(move |query| {
        let mut variables = Vec::new();
        let mut row = Vec::new();
        if query.contains("?x") {
            variables.push(Variable::new_unchecked("x"));
            row.push(Some(Term::from(blank())));
        }
        if query.contains("?t") {
            variables.push(Variable::new_unchecked("t"));
            row.push(Some(Term::Triple(Box::new(Triple::new(
                blank(),
                ex("p"),
                ex("o"),
            )))));
        }
        ServiceResults {
            variables,
            rows: vec![row.clone(), row],
        }
    });
    // The store has a blank node labelled b0 too.
    let local = engine(&[Quad::new(
        blank(),
        ex("p"),
        ex("o"),
        GraphName::DefaultGraph,
    )]);
    for (body, expected) in [
        // One answer: its two rows name one node.
        (
            format!(
                "SELECT (COUNT(DISTINCT ?x) AS ?n) WHERE {{ SERVICE <{REMOTE}> {{ ?x <{EX}p> <{EX}o> }} }}"
            ),
            1,
        ),
        // Two answers: their nodes differ.
        (
            format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ SERVICE <{REMOTE}> {{ ?x <{EX}p> <{EX}o> }} SERVICE <{REMOTE}> {{ ?x <{EX}q> <{EX}o> }} }}"
            ),
            0,
        ),
        // An answer and the store: their nodes differ.
        (
            format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ ?x <{EX}p> <{EX}o> SERVICE <{REMOTE}> {{ ?x <{EX}q> <{EX}o> }} }}"
            ),
            0,
        ),
        // Inside triple terms of two answers: they differ.
        (
            format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ SERVICE <{REMOTE}> {{ ?t <{EX}p> <{EX}o> }} SERVICE <{REMOTE}> {{ ?t <{EX}q> <{EX}o> }} }}"
            ),
            0,
        ),
    ] {
        assert_eq!(
            rows(&local, &body, &options).unwrap(),
            count(expected),
            "{body}"
        );
    }
}

/// A nested triple term of an answer stays as it is but for its blank nodes' names: each
/// level's subject and predicate with its own object.
#[test]
fn a_remote_triple_term_keeps_its_levels() {
    let deep = (0..4).fold(
        Term::from(BlankNode::new_unchecked("b")),
        |object, level| {
            let part = |name| ex(&format!("{name}{level}"));
            Triple::new(part("s"), part("p"), object).into()
        },
    );
    let answer = deep.clone();
    let options = canned(move |_| ServiceResults {
        variables: vec![Variable::new_unchecked("t")],
        rows: vec![vec![Some(answer.clone())]],
    });
    let query = format!("SELECT ?t WHERE {{ SERVICE <{REMOTE}> {{ ?t <{EX}p> <{EX}o> }} }}");
    let row = rows(&engine(&[]), &query, &options).unwrap().remove(0);
    let label = row.split(' ').find(|word| word.starts_with("_:")).unwrap();
    assert_ne!(label, "_:b");
    assert_eq!(row.replace(label, "_:b"), deep.to_string());
}

/// `SERVICE SILENT ?e`: a row whose ?e is no IRI (a literal, or unbound) can't be sent
/// anywhere, so it is joined to one empty solution, as a failed call's rows are: kept once,
/// and joined to no other endpoint's answer. Joined and OPTIONAL alike.
#[test]
fn silent_service_variables_keep_rows_without_an_endpoint() {
    let typed = |s: &str| {
        Quad::new(
            ex(s),
            NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            ex("T"),
            GraphName::DefaultGraph,
        )
    };
    let local = engine(&[
        typed("s1"),
        typed("s2"),
        typed("s3"),
        Quad::new(
            ex("s1"),
            ex("ep"),
            NamedNode::new_unchecked(REMOTE),
            GraphName::DefaultGraph,
        ),
        Quad::new(
            ex("s2"),
            ex("ep"),
            Literal::new_simple_literal("elsewhere"),
            GraphName::DefaultGraph,
        ),
    ]);
    // The endpoint knows one city's name.
    let options = canned(|_| ServiceResults {
        variables: vec![Variable::new_unchecked("x"), Variable::new_unchecked("c")],
        rows: vec![vec![
            Some(ex("city").into()),
            Some(Literal::new_simple_literal("one").into()),
        ]],
    });
    let expected = vec![
        format!("<{EX}s1> \"one\""),
        format!("<{EX}s2> -"),
        format!("<{EX}s3> -"),
    ];
    for service in [
        "SERVICE SILENT ?e { ?x <http://example.com/name> ?c }",
        "OPTIONAL { SERVICE SILENT ?e { ?x <http://example.com/name> ?c } }",
    ] {
        let query = format!(
            "SELECT ?s ?c WHERE {{ ?s a <{EX}T> OPTIONAL {{ ?s <{EX}ep> ?e }} {service} }}"
        );
        assert_eq!(rows(&local, &query, &options).unwrap(), expected, "{query}");
    }
}

/// The endpoint evaluates the block under the query's BASE: `IRI("rel")` there resolves
/// against it, as it would locally (SPARQL 1.1 §17.4.2.8).
#[test]
fn service_blocks_resolve_against_the_query_base() {
    let endpoint = Arc::new(Endpoint {
        engine: engine(&[]),
        queries: Mutex::default(),
        fail: false,
    });
    let options = QueryOptions {
        services: Some(Services(endpoint)),
        ..QueryOptions::default()
    };
    let query = format!(
        "BASE <http://base.example/> SELECT ?x WHERE {{ SERVICE <{REMOTE}> {{ BIND(IRI(\"rel\") AS ?x) }} }}"
    );
    assert_eq!(
        rows(&engine(&[]), &query, &options).unwrap(),
        vec!["<http://base.example/rel>".to_owned()]
    );
}

/// The query sent to a `SERVICE` endpoint under `BASE` reads back to the same IRIs the
/// local reader parsed, including IRIs with dot segments from `PREFIX` before `BASE` or
/// escaped local names.
#[test]
fn service_sends_the_same_iris_under_base() {
    let remote = engine(&[
        Quad::new(
            NamedNode::new_unchecked("http://p.example/./a/x"),
            NamedNode::new_unchecked("http://e.example/p"),
            Literal::new_simple_literal("prefixed"),
            GraphName::DefaultGraph,
        ),
        Quad::new(
            NamedNode::new_unchecked("http://p.example/a/b/."),
            NamedNode::new_unchecked("http://e.example/p"),
            Literal::new_simple_literal("escaped"),
            GraphName::DefaultGraph,
        ),
    ]);
    let endpoint = Arc::new(Endpoint {
        engine: remote,
        queries: Mutex::default(),
        fail: false,
    });
    let options = QueryOptions {
        services: Some(Services(endpoint.clone())),
        ..QueryOptions::default()
    };
    let cases = [
        (
            format!(
                "PREFIX : <http://p.example/./a/> BASE <http://b.example/x/y/> \
                 SELECT ?o WHERE {{ SERVICE <{REMOTE}> {{ :x <http://e.example/p> ?o }} }}"
            ),
            "\"prefixed\"",
            "<http://p.example/./a/x>",
        ),
        (
            format!(
                "BASE <http://b.example/x/y/> PREFIX : <http://p.example/a/b/> \
                 SELECT ?o WHERE {{ SERVICE <{REMOTE}> {{ :\\. <http://e.example/p> ?o }} }}"
            ),
            "\"escaped\"",
            "<http://p.example/a/b/.>",
        ),
    ];
    let local = engine(&[]);
    for (query, want_row, want_iri) in &cases {
        assert_eq!(
            rows(&local, query, &options).unwrap(),
            vec![(*want_row).to_owned()],
            "{query}"
        );
        let sent = endpoint
            .queries
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("endpoint called");
        let reparsed = SparqlParser::new().parse_query(&sent).unwrap();
        let reparsed_again = SparqlParser::new()
            .parse_query(&reparsed.to_string())
            .unwrap();
        assert_eq!(reparsed_again, reparsed, "{query}");
        assert!(
            reparsed.to_string().contains(want_iri),
            "sent query lost {want_iri}: {sent}"
        );
    }
}

/// Spec: `ServiceClient::select`: SILENT ignores a failed call, whosever fault it is. It doesn't
/// ignore the query's cancellation, and a call that fails once the query is cancelled is that.
#[test]
fn every_failed_call_is_silenced_alike_but_none_that_a_cancellation_stopped() {
    type Kind = fn(Box<dyn std::error::Error + Send + Sync>) -> QueryEvaluationError;
    /// Fails each call as `.0`, after it cancelled the query if told so.
    struct Failing(Kind, Option<CancellationToken>);
    impl ServiceClient for Failing {
        fn select(
            &self,
            _: &str,
            _: &str,
            _: ServiceCall<'_>,
        ) -> Result<ServiceResults, QueryEvaluationError> {
            self.1.iter().for_each(CancellationToken::cancel);
            Err(self.0("down".into()))
        }
    }
    let kinds: [Kind; 3] = [
        QueryEvaluationError::Service,
        QueryEvaluationError::ServiceTimedOut,
        QueryEvaluationError::ServiceRefused,
    ];
    let local = engine(&[]);
    for kind in kinds {
        for cancels in [false, true] {
            let token = CancellationToken::new();
            let client = Failing(kind, cancels.then(|| token.clone()));
            let options = QueryOptions {
                services: Some(Services(Arc::new(client))),
                resources: nrese_sparql::Resources {
                    cancellation: Some(token),
                    ..Default::default()
                },
                ..QueryOptions::default()
            };
            let told = |service: &str| {
                let query = format!("SELECT * WHERE {{ {service} <{REMOTE}> {{ ?s ?p ?o }} }}");
                rows(&local, &query, &options).map(|rows| rows.len())
            };
            let cancelled = Err(QueryEvaluationError::Cancelled.to_string());
            let failed = Err(kind("down".into()).to_string());
            // SILENT first: the first call cancels the query for good.
            let silent = if cancels { cancelled.clone() } else { Ok(1) };
            assert_eq!(told("SERVICE SILENT"), silent, "{failed:?}, {cancels}");
            assert_eq!(told("SERVICE"), if cancels { cancelled } else { failed });
        }
    }
}

/// `SERVICE ?e` joined to no solutions: no solution names an endpoint, so nothing is
/// called and the join has no solutions, SILENT or not (SPARQL 1.1 Federated Query §4: the
/// endpoint is each solution's value of ?e).
#[test]
fn service_variables_joined_to_no_solutions_have_none() {
    let options = canned(|query| panic!("no endpoint to call, yet called with {query}"));
    let local = engine(&[]);
    for service in ["SERVICE", "SERVICE SILENT"] {
        for body in [
            format!("?s <{EX}ep> ?e {service} ?e {{ ?x <{EX}name> ?c }}"),
            format!("?s <{EX}ep> ?e OPTIONAL {{ {service} ?e {{ ?x <{EX}name> ?c }} }}"),
        ] {
            let query = format!("SELECT * WHERE {{ {body} }}");
            assert_eq!(rows(&local, &query, &options), Ok(Vec::new()), "{query}");
        }
    }
}

/// Spec: SPARQL 1.1 Federated Query §4 (a SERVICE without SILENT whose call fails makes the
/// query fail) and §18.5. The rows before the last SERVICE are none (the two VALUES give ?x
/// different values; the group's SILENT call fails into one empty solution and BIND adds ?k)
/// and share no variable with it, so it is called on its own, and the endpoint is down: the
/// query fails. With that SERVICE SILENT as well: no rows.
#[test]
fn a_service_after_values_that_share_no_row_is_called() {
    let options = QueryOptions {
        services: Some(Services(Arc::new(Endpoint {
            engine: engine(&[]),
            queries: Mutex::default(),
            fail: true,
        }))),
        ..QueryOptions::default()
    };
    let query = |silent: &str| {
        format!(
            "SELECT * WHERE {{ VALUES ?x {{ 1 }} \
             {{ SERVICE SILENT <{REMOTE}> {{ ?y <urn:p> <urn:o> }} BIND(1 AS ?k) }} \
             VALUES ?x {{ 2 }} SERVICE {silent} <{REMOTE}> {{ ?y <urn:q> ?z }} }}"
        )
    };
    let local = engine(&[]);
    assert_eq!(rows(&local, &query("SILENT"), &options), Ok(Vec::new()));
    match rows(&local, &query(""), &options) {
        Err(error) => assert!(error.contains("down"), "{error}"),
        Ok(answers) => panic!("answered {answers:?} without the endpoint"),
    }
}

/// Endpoints with the same data, each down if its name says so, recording the rows each call
/// answered.
struct Asked {
    data: Engine,
    calls: Mutex<Vec<usize>>,
}

impl ServiceClient for Asked {
    fn select(
        &self,
        endpoint: &str,
        query: &str,
        _call: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        if endpoint.contains("down") {
            self.calls.lock().unwrap().push(0);
            return Err(QueryEvaluationError::Service("the endpoint is down".into()));
        }
        let parsed = SparqlParser::new().parse_query(query).unwrap();
        let snapshot = self.data.snapshot();
        let QueryResults::Solutions(solutions) =
            evaluate_query(&snapshot, &parsed, &QueryOptions::default())?
        else {
            panic!("a SERVICE sends a SELECT: {query}")
        };
        let variables = solutions.variables().to_vec();
        let rows = solutions
            .map(|s| s.map(|s| variables.iter().map(|v| s.get(v).cloned()).collect()))
            .collect::<Result<Vec<_>, _>>()?;
        self.calls.lock().unwrap().push(rows.len());
        Ok(ServiceResults { variables, rows })
    }
}

/// 50 items in a list, each with one of five endpoints but `item0`, whose endpoint is no IRI;
/// the endpoints know the type of 500.
fn items_and_endpoints() -> (Engine, Arc<Asked>) {
    let mut local = Vec::new();
    let mut remote = Vec::new();
    let default = || GraphName::DefaultGraph;
    for i in 0..500 {
        let item = ex(&format!("item{i}"));
        remote.push(Quad::new(item.clone(), ex("type"), ex("T"), default()));
        if i >= 50 {
            continue;
        }
        local.push(Quad::new(item.clone(), ex("in"), ex("list"), default()));
        let endpoint = NamedNode::new_unchecked(format!("http://remote{}.example/", i % 5));
        let endpoint: Term = match i {
            0 => Literal::new_simple_literal("nowhere").into(),
            _ => endpoint.into(),
        };
        local.push(Quad::new(item, ex("endpoint"), endpoint, default()));
    }
    let asked = Asked {
        data: engine(&remote),
        calls: Mutex::default(),
    };
    (engine(&local), Arc::new(asked))
}

/// The whole answer to `text` (an ASK's as one row), its first error, and the rows each call
/// answered.
fn asked(
    local: &Engine,
    endpoints: &Arc<Asked>,
    text: &str,
) -> (Result<Vec<String>, String>, Vec<usize>) {
    let options = QueryOptions {
        services: Some(Services(endpoints.clone())),
        ..QueryOptions::default()
    };
    answered(local, endpoints, text, &options)
}

/// [`asked`] with `options`.
fn answered(
    local: &Engine,
    endpoints: &Arc<Asked>,
    text: &str,
    options: &QueryOptions,
) -> (Result<Vec<String>, String>, Vec<usize>) {
    endpoints.calls.lock().unwrap().clear();
    let query = SparqlParser::new()
        .parse_query(&format!("PREFIX : <{EX}> {text}"))
        .unwrap_or_else(|error| panic!("{error}: {text}"));
    let snapshot = local.snapshot();
    let answer = evaluate_query(&snapshot, &query, options).and_then(|results| match results {
        QueryResults::Solutions(solutions) => {
            let variables = solutions.variables().to_vec();
            let value = |term: Option<&Term>| term.map_or("-".to_owned(), ToString::to_string);
            let row = |s: nrese_sparql::QuerySolution| -> String {
                let values: Vec<String> = variables.iter().map(|v| value(s.get(v))).collect();
                values.join(" ").replace(EX, "")
            };
            solutions.map(|s| s.map(row)).collect()
        }
        QueryResults::Boolean(answer) => Ok(vec![answer.to_string()]),
        QueryResults::Graph(_) => panic!("a graph: {text}"),
    });
    let calls = endpoints.calls.lock().unwrap().clone();
    (answer.map_err(|error| error.to_string()), calls)
}

/// Spec: SPARQL 1.1 §15.5 and §18.5: a LIMIT gives solutions of the whole answer, as many as it
/// says, and §16.3: ASK says whether there is one; Federated Query §4: a call goes where its
/// solution's variable says. docs/ops/config-reference.md, Federation: a SERVICE joined to a
/// pattern is sent the values it binds. So under a LIMIT an OPTIONAL's call is made for the
/// rows the LIMIT needs, and asks for no others: here one row each, of the endpoint's 500.
#[test]
fn a_limit_over_an_optional_call_asks_for_the_rows_it_needs() {
    let (local, endpoints) = items_and_endpoints();
    let mut wrong = Vec::new();
    for silent in ["", "SILENT "] {
        for (left, name) in [
            ("?x :in :list", "<http://remote.example/>"),
            ("?x :in :list ; :endpoint ?e FILTER(isIRI(?e))", "?e"),
            ("?x :endpoint ?e FILTER(isIRI(?e))", "?e"),
        ] {
            let call = format!("SERVICE {silent}{name} {{ ?x :type ?c }}");
            let rows = format!("{left} OPTIONAL {{ {call} }}");
            let odd = format!("{left} OPTIONAL {{ {call} FILTER(?x != :item1) }}");
            let whole = |rows: &str| {
                let (answer, _) = asked(&local, &endpoints, &format!("SELECT ?x ?c {{ {rows} }}"));
                answer.expect("no endpoint is down")
            };
            for (group, whole) in [(&rows, whole(&rows)), (&odd, whole(&odd))] {
                for (slice, given, needed) in [
                    ("LIMIT 5", 5, 5),
                    ("LIMIT 2 OFFSET 3", 2, 5),
                    ("LIMIT 1", 1, 1),
                ] {
                    let query = format!("SELECT ?x ?c {{ {group} }} {slice}");
                    let (answer, calls) = asked(&local, &endpoints, &query);
                    let right = answer.as_ref().is_ok_and(|rows| {
                        let distinct: std::collections::HashSet<_> = rows.iter().collect();
                        distinct.len() == given && rows.iter().all(|row| whole.contains(row))
                    });
                    if !right || calls.iter().sum::<usize>() != needed {
                        wrong.push(format!("{query}: {answer:?}, asked for {calls:?}"));
                    }
                }
            }
            let query = format!("ASK {{ {rows} }}");
            let (answer, calls) = asked(&local, &endpoints, &query);
            if answer != Ok(vec!["true".to_owned()]) || calls != [1] {
                wrong.push(format!("{query}: {answer:?}, asked for {calls:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §18.5: LeftJoin keeps every left row. Under SILENT, one whose endpoint is no
/// IRI is kept without the call's answer; a LIMIT past the last row gives the whole answer.
#[test]
fn a_limit_keeps_the_rows_a_silent_call_has_no_endpoint_for() {
    let (local, endpoints) = items_and_endpoints();
    let group = "?x :endpoint ?e OPTIONAL { SERVICE SILENT ?e { ?x :type ?c } }";
    let sorted = |text: String| {
        let (answer, _) = asked(&local, &endpoints, &text);
        let mut rows = answer.expect("SILENT");
        rows.sort();
        rows
    };
    let whole = sorted(format!("SELECT ?x ?c {{ {group} }}"));
    assert_eq!(whole.len(), 50);
    assert!(whole.contains(&"<item0> -".to_owned()), "{whole:?}");
    assert_eq!(
        sorted(format!("SELECT ?x ?c {{ {group} }} LIMIT 100")),
        whole
    );
}

/// Spec: SPARQL 1.1 Federated Query §2.3: a call that is made and fails fails the query. A LIMIT
/// asks the endpoint of an OPTIONAL for the rows it needs, and where there are none on its own
/// ([`a_named_endpoint_beside_no_rows_is_sent_no_values`]); so does an ASK.
#[test]
fn a_limit_over_an_optional_call_that_fails_fails_the_query() {
    let (local, endpoints) = items_and_endpoints();
    for left in ["?x :in :list", "?x :none ?y"] {
        let group =
            format!("{left} OPTIONAL {{ SERVICE <http://down.example/> {{ ?x :type ?c }} }}");
        for query in [
            format!("SELECT * {{ {group} }} LIMIT 0"),
            format!("SELECT * {{ {group} }} LIMIT 5"),
            format!("ASK {{ {group} }}"),
        ] {
            let (answer, _) = asked(&local, &endpoints, &query);
            assert!(answer.is_err_and(|e| e.contains("down")), "{query}");
        }
    }
}

/// Spec: docs/ops/config-reference.md, Federation: for an OPTIONAL call under a LIMIT up to 200 values go
/// with the request, and beyond that the block goes once, without them. A vector search in a later
/// OPTIONAL ranks all rows, so there the LIMIT cuts none. So it goes where it may leave a value
/// unbound, which would join each of its rows. The endpoint has a type for each of the 1,000 items.
#[test]
fn a_limit_over_an_optional_call_sends_one_request() {
    let quads = |p: &str, o: &str| -> Vec<Quad> {
        let quad = |i| {
            Quad::new(
                ex(&format!("item{i}")),
                ex(p),
                ex(o),
                GraphName::DefaultGraph,
            )
        };
        (0..1_000).map(quad).collect()
    };
    let local = engine(&quads("in", "list"));
    let endpoints = Arc::new(Asked {
        data: engine(&quads("type", "T")),
        calls: Mutex::default(),
    });
    let search = "OPTIONAL { SERVICE <urn:nrese:vector:search> { ?y <urn:nrese:vector:near> \"[1, 0]\"^^<urn:nrese:vector:vector> } }";
    let mut wrong = Vec::new();
    for silent in ["", "SILENT "] {
        let call = format!("OPTIONAL {{ SERVICE {silent}<http://up.example/> {{ ?x :type ?c }} }}");
        for (group, limit, answered) in [
            (call.clone(), 200, 200),
            (call.clone(), 201, 1_000),
            (call.clone(), 1_000, 1_000),
            (format!("{call} {search}"), 1, 1_000),
            (
                call.replace("?x :type ?c", "?s :type ?c OPTIONAL { ?s :none ?x }"),
                3,
                1_000,
            ),
        ] {
            let query = format!("SELECT ?x ?c {{ ?x :in :list {group} }} LIMIT {limit}");
            let (answer, calls) = asked(&local, &endpoints, &query);
            let rows = answer.map(|rows| rows.iter().filter(|row| row.ends_with("<T>")).count());
            if rows != Ok(limit) || calls != [answered] {
                wrong.push(format!("{query}: {rows:?}, asked for {calls:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §15.5: a LIMIT gives at most so many of the solutions. The call in an EXISTS of
/// an OPTIONAL is made for a row of the left side: here not for the first one, which matches
/// nothing, so a LIMIT that reads that row alone makes no call, and an endpoint that is down fails
/// nothing. After a BIND it reads all rows, as without the LIMIT: then the row that needs the call
/// has it made, and its failure fails the query (Federated Query §2.3), unless SILENT.
#[test]
fn a_limit_makes_no_call_in_an_exists_of_an_optional_for_a_row_it_leaves_out() {
    let (local, endpoints) = items_and_endpoints();
    let mut wrong = Vec::new();
    for silent in ["", "SILENT "] {
        let matched = format!(
            "?x :endpoint <http://remote4.example/> FILTER EXISTS {{ SERVICE {silent}<http://down.example/> {{ ?u :type ?w }} }}"
        );
        for bind in ["", "BIND(1 AS ?k)"] {
            for right in [matched.clone(), format!("{{ {matched} }}")] {
                let group = format!("?x :in :list {bind} OPTIONAL {{ {right} }}");
                for (query, rows, whole) in [
                    (format!("SELECT * {{ {group} }}"), 50, true),
                    (format!("SELECT * {{ {group} }} LIMIT 0"), 0, false),
                    (format!("SELECT * {{ {group} }} LIMIT 1"), 1, false),
                    (format!("ASK {{ {group} }}"), 1, false),
                ] {
                    let made = whole || !bind.is_empty();
                    let (answer, calls) = asked(&local, &endpoints, &query);
                    let right = match &answer {
                        Err(error) => made && silent.is_empty() && error.contains("down"),
                        Ok(given) => given.len() == rows && !(made && silent.is_empty()),
                    };
                    if !right || calls.is_empty() == made {
                        let answer = answer.map(|given| given.len());
                        wrong.push(format!("{query}: {answer:?}, asked for {calls:?}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 Federated Query §2.3: a query with a SERVICE that fails fails as a whole, and
/// §18.6 of SPARQL 1.1 takes a LIMIT's rows of all arms. So where the first arm of a UNION brings
/// enough, a call in another is made as without the LIMIT: once, or not at all where no row stands
/// before it to send ([`a_named_endpoint_beside_no_rows_is_sent_no_values`]).
#[test]
fn a_limit_makes_the_calls_of_a_unions_arms_as_without_it() {
    let (local, endpoints) = items_and_endpoints();
    let call = |silent: &str, name: &str, block: &str| {
        format!("SERVICE {silent}<http://{name}.example/> {{ {block} }}")
    };
    let mut wrong = Vec::new();
    for silent in ["", "SILENT "] {
        let down = call(silent, "down", "?x :type ?c");
        let tested = call(silent, "down", "?u :type ?w");
        for (arm, requests) in [
            (down.clone(), vec![0]),
            (call(silent, "up", "?x :type ?c"), vec![500]),
            (format!("?x :in :list . {down}"), vec![0]),
            (
                format!("?x :in :list FILTER EXISTS {{ {tested} }}"),
                vec![0],
            ),
            (
                format!(
                    "?x :in :list OPTIONAL {{ ?x :endpoint <http://remote4.example/> FILTER EXISTS {{ {tested} }} }}"
                ),
                vec![0],
            ),
            (format!("?x :none ?y . {down}"), vec![]),
            (format!("?x :none ?y OPTIONAL {{ {down} }}"), vec![]),
            (
                format!(
                    "VALUES ?e {{ <http://up.example/> }} SERVICE {silent}?e {{ ?x :type ?c }}"
                ),
                vec![500],
            ),
        ] {
            let fails = silent.is_empty() && requests == [0];
            let group = format!("{{ ?x :in :list }} UNION {{ {arm} }}");
            for (query, given) in [
                (format!("SELECT ?x {{ {group} }} LIMIT 1"), "<item0>"),
                (format!("ASK {{ {group} }}"), "true"),
            ] {
                let (answer, calls) = asked(&local, &endpoints, &query);
                let right = match &answer {
                    Err(error) => fails && error.contains("down"),
                    Ok(answer) => !fails && *answer == [given],
                };
                if !right || calls != requests {
                    wrong.push(format!("{query}: {answer:?}, asked for {calls:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §18.5: a LIMIT gives solutions of the whole answer. A call in a group of an
/// OPTIONAL gets its endpoint, and the values it is sent, from the group's rows; so it does where
/// the LIMIT needs only the first arm of a UNION before the OPTIONAL, which binds what they share.
#[test]
fn a_call_in_an_optionals_group_keeps_its_rows_above_a_union_under_a_limit() {
    let quad = |s: &str, p: &str, o: Term| Quad::new(ex(s), ex(p), o, GraphName::DefaultGraph);
    let number = |n: i32| Term::from(Literal::from(n));
    let up = NamedNode::new_unchecked("http://up.example/");
    let local = engine(&[quad("a", "p", number(1)), quad("a", "ep", up.into())]);
    let endpoints = Arc::new(Asked {
        data: engine(&[quad("a", "q", number(7)), quad("b", "q", number(8))]),
        calls: Mutex::default(),
    });
    let seven = format!("<a> {}", number(7));
    let mut wrong = Vec::new();
    for name in ["?e", "SILENT ?e", "<http://up.example/>"] {
        for between in ["", "BIND(1 AS ?k)", "OPTIONAL { ?x :none ?n }"] {
            let query = format!(
                "SELECT ?x ?z {{ {{ ?x :p 1 }} UNION {{ VALUES ?y {{ 2 }} }} {between} OPTIONAL {{ ?x :ep ?e . SERVICE {name} {{ ?x :q ?z }} }} }} LIMIT 1"
            );
            let (answer, calls) = asked(&local, &endpoints, &query);
            if answer != Ok(vec![seven.clone()]) || calls != [1] {
                wrong.push(format!("{query}: {answer:?}, asked for {calls:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: as above, and docs/ops/config-reference.md, Federation: under a LIMIT an OPTIONAL's call
/// is made for the rows the LIMIT needs. So it is where the UNION before it is read whole for a
/// call in a later OPTIONAL's group: the endpoint of the second arm's row is not asked, up or down.
#[test]
fn a_union_read_whole_for_a_later_call_leaves_an_earlier_ones_rows_limited() {
    let quad = |s: &str, p: &str, o: Term| Quad::new(ex(s), ex(p), o, GraphName::DefaultGraph);
    let number = |n: i32| Term::from(Literal::from(n));
    let up = NamedNode::new_unchecked("http://up.example/");
    let local = engine(&[quad("a", "ep", up.into())]);
    let endpoints = Arc::new(Asked {
        data: engine(&[
            quad("a", "q", number(7)),
            quad("b", "q", number(8)),
            quad("a", "r", number(9)),
        ]),
        calls: Mutex::default(),
    });
    let mut wrong = Vec::new();
    for second in ["down", "two"] {
        let query = format!(
            "SELECT ?x ?z {{ {{ ?x :ep ?e }} UNION {{ VALUES (?x ?e) {{ (:b <http://{second}.example/>) }} }} OPTIONAL {{ SERVICE ?e {{ ?x :q ?z }} }} OPTIONAL {{ ?t :ep ?f . SERVICE <http://other.example/> {{ ?t :r ?w }} }} }} LIMIT 1"
        );
        let (answer, calls) = asked(&local, &endpoints, &query);
        if answer != Ok(vec![format!("<a> {}", number(7))]) || calls != [1, 1] {
            wrong.push(format!("{query}: {answer:?}, asked for {calls:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: as `a_call_in_an_optionals_group_keeps_its_rows_above_a_union_under_a_limit`. The same
/// where the OPTIONALs stand in an arm of a UNION whose first arm seems to be enough and isn't.
#[test]
fn a_call_in_an_optionals_group_keeps_its_rows_in_an_arm_under_a_limit() {
    let quad = |s: &str, p: &str, o: Term| Quad::new(ex(s), ex(p), o, GraphName::DefaultGraph);
    let number = |n: i32| Term::from(Literal::from(n));
    let up = NamedNode::new_unchecked("http://up.example/");
    let local = engine(&[quad("a", "p", number(1)), quad("a", "ep", up.into())]);
    let endpoints = Arc::new(Asked {
        data: engine(&[quad("a", "q", number(7))]),
        calls: Mutex::default(),
    });
    let query = "SELECT ?x ?z { { ?u :p ?u } UNION { { ?x :p 1 } UNION { VALUES ?y { 2 } } OPTIONAL { SERVICE <http://up.example/> { ?t :q ?v } } OPTIONAL { ?x :ep ?e . SERVICE ?e { ?x :q ?z } } } } LIMIT 1";
    let (answer, calls) = asked(&local, &endpoints, query);
    assert_eq!(answer, Ok(vec![format!("<a> {}", number(7))]));
    assert_eq!(calls, [1, 1]);
}

/// Endpoints by name, each with data of its own.
struct Named(Vec<(&'static str, Asked)>);

impl ServiceClient for Named {
    fn select(
        &self,
        endpoint: &str,
        query: &str,
        call: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        let one = self.0.iter().find(|(name, _)| *name == endpoint);
        let (_, one) = one.unwrap_or_else(|| panic!("no endpoint {endpoint}"));
        one.select(endpoint, query, call)
    }
}

/// Spec: SPARQL 1.1 Federated Query §4: the call for a solution goes to the endpoint the
/// solution names, and its answer is joined to that solution. So what one endpoint says of
/// another, or without naming one, never joins the other's solutions. An unbound ?x keeps the
/// block from being sent the values.
#[test]
fn an_endpoint_answers_for_the_rows_that_name_it_alone() {
    let (a, b) = ("http://a.example/", "http://b.example/");
    let number = |n: i32| Term::from(Literal::from(n));
    let quad = |s: &str, p: &str, n: i32| {
        let subject = NamedNode::new_unchecked(s);
        Quad::new(subject, ex(p), number(n), GraphName::DefaultGraph)
    };
    let holding = |quads: &[Quad]| Asked {
        data: engine(quads),
        calls: Mutex::default(),
    };
    let endpoints = Named(vec![
        (
            a,
            holding(&[quad(b, "other", 7), quad(a, "own", 1), quad(a, "any", 1)]),
        ),
        (b, holding(&[quad(b, "own", 2), quad(b, "any", 2)])),
    ]);
    let options = QueryOptions {
        services: Some(Services(Arc::new(endpoints))),
        ..QueryOptions::default()
    };
    let local = engine(&[]);
    let (one, two) = (number(1).to_string(), number(2).to_string());
    let row = |name: &str, value: &str| format!("<{name}> {value}");
    let mut wrong = Vec::new();
    for silent in ["", "SILENT "] {
        for (block, joined, optional) in [
            ("?e :other ?x", vec![], vec![row(a, "-"), row(b, "-")]),
            (
                "?e :own ?x",
                vec![row(a, &one), row(b, &two)],
                vec![row(a, &one), row(b, &two)],
            ),
            (
                "?s :any ?x OPTIONAL { ?s :none ?e }",
                vec![row(a, &one), row(b, &two)],
                vec![row(a, &one), row(b, &two)],
            ),
        ] {
            let call = format!("SERVICE {silent}?e {{ {block} }}");
            for (call, want) in [
                (call.clone(), joined),
                (format!("OPTIONAL {{ {call} }}"), optional),
            ] {
                for limit in ["", "LIMIT 2"] {
                    let query = format!(
                        "PREFIX : <{EX}> SELECT ?e ?x {{ VALUES (?e ?x) {{ (<{a}> UNDEF) (<{b}> UNDEF) }} {call} }} {limit}"
                    );
                    let got = rows(&local, &query, &options);
                    if got.as_ref() != Ok(&want) {
                        wrong.push(format!("{query}: got {got:?}, want {want:?}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A run of BINDs that labels a blank node is evaluated whole before a value from outside is compared
/// with the BIND it is put in for: a call in an EXISTS behind that BIND is made for the row the
/// comparison drops too, and where it fails the query does.
#[test]
fn a_call_behind_a_value_put_in_is_made_for_each_row_of_a_run_with_a_label() {
    let (local, endpoints) = items_and_endpoints();
    let query = |name: &str| {
        format!(
            "SELECT ?x {{ VALUES ?x {{ :item1 :item2 }} FILTER EXISTS {{ \
             BIND(BNODE('k') AS ?a) BIND(:item1 AS ?x) BIND(BNODE('k') AS ?b) \
             BIND(EXISTS {{ SERVICE <http://{name}.example/> {{ :item3 :type ?c }} }} AS ?d) \
             FILTER(sameTerm(?a, ?b)) }} }}"
        )
    };
    let (answer, calls) = asked(&local, &endpoints, &query("up"));
    assert_eq!(answer, Ok(vec!["<item1>".to_owned()]));
    assert_eq!(calls, [1, 1], "a call for each row");
    let (answer, _) = asked(&local, &endpoints, &query("down"));
    assert!(answer.is_err_and(|e| e.contains("down")));
}

/// Such a run in a SERVICE is sent as text: the endpoint gets the comparison with the value from
/// outside as a FILTER, so it answers for the row it fits alone.
#[test]
fn a_run_with_a_label_in_a_service_is_sent_with_its_comparison() {
    let (local, endpoints) = items_and_endpoints();
    let query = "SELECT ?x { VALUES ?x { :item1 :item2 } FILTER EXISTS { SERVICE <http://up.example/> \
                 { BIND(BNODE('k') AS ?a) BIND(:item1 AS ?x) BIND(isBlank(?a) AS ?b) } } }";
    let (answer, _) = asked(&local, &endpoints, query);
    assert_eq!(answer, Ok(vec!["<item1>".to_owned()]));
}

/// The groups in which a call to a written IRI stands beside no rows, `shared` or `apart` as its
/// block shares a variable with them or not, and whether it is made: alone, and under a LIMIT.
fn beside_no_rows(shared: &str, apart: &str, draws: &str) -> Vec<(String, bool, bool)> {
    let search = "OPTIONAL { SERVICE <urn:nrese:vector:search> { ?y <urn:nrese:vector:near> \"[1, 0]\"^^<urn:nrese:vector:vector> } }";
    vec![
        (format!("?x :none ?y . {shared}"), false, false),
        (format!("VALUES ?x {{ }} {shared}"), false, false),
        (format!("?x :none ?y . {apart}"), true, true),
        (format!("?x :none ?y . {draws}"), true, true),
        (format!("?x :none ?y OPTIONAL {{ {shared} }}"), false, true),
        (format!("?x :none ?y OPTIONAL {{ {apart} }}"), true, true),
        (
            format!("?x :none ?y OPTIONAL {{ {shared} }} {search}"),
            false,
            true,
        ),
    ]
}

/// Spec: docs/ops/config-reference.md, Federation: a SERVICE joined to a pattern is sent the values
/// the pattern binds, so where it binds none one that would be sent some isn't asked, and an
/// endpoint that is down fails nothing. One that is made and fails fails the query (Federated Query
/// §2.3), unless SILENT: the call that is sent no values, as it shares no variable or draws one,
/// and the one in an OPTIONAL under a LIMIT or in an ASK, where the standard leaves open whether it
/// is made: it was, once, in each release so far.
#[test]
fn a_named_endpoint_beside_no_rows_is_sent_no_values() {
    let (local, endpoints) = items_and_endpoints();
    let mut wrong = Vec::new();
    for (name, silent) in [
        ("down", ""),
        ("up", ""),
        ("down", "SILENT "),
        ("up", "SILENT "),
    ] {
        let call = |block: &str| format!("SERVICE {silent}<http://{name}.example/> {{ {block} }}");
        let calls = [
            "?x :type ?c",
            "?a :type ?c",
            "?x :type ?c BIND(RAND() AS ?r)",
        ]
        .map(call);
        for (group, made, limited) in beside_no_rows(&calls[0], &calls[1], &calls[2]) {
            for (query, made) in [
                (format!("SELECT * {{ {group} }}"), made),
                (format!("SELECT * {{ {group} }} LIMIT 1"), limited),
                (format!("ASK {{ {group} }}"), limited),
            ] {
                let (answer, calls) = asked(&local, &endpoints, &query);
                let (right, asks) = match (name, silent) {
                    _ if !made => (none(&answer), vec![]),
                    ("down", "") => (answer.as_ref().is_err_and(|e| e.contains("down")), vec![0]),
                    ("down", _) => (none(&answer), vec![0]),
                    _ => (none(&answer), vec![500]),
                };
                if !right || calls != asks {
                    wrong.push(format!(
                        "{query}: {answer:?}, asked for {calls:?}, not {asks:?}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: docs/ops/config-reference.md, Federation: without `federation.allow` a SERVICE is an error,
/// and so it is for a user none of whose roles says `service = true`; SERVICE SILENT is one solution
/// without bindings. So also beside no rows, where the call would send nothing.
#[test]
fn a_service_that_may_not_call_is_an_error_beside_no_rows_too() {
    let (local, endpoints) = items_and_endpoints();
    let off = QueryOptions::default();
    let reader = nrese_sparql::GraphAccess {
        patterns: nrese_sparql::GraphPatterns {
            default_graph: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let denied = QueryOptions {
        services: Some(Services(endpoints.clone())),
        access: Some(Arc::new(reader)),
        ..QueryOptions::default()
    };
    let mut wrong = Vec::new();
    for (options, why) in [
        (&off, "federation is not enabled"),
        (&denied, "may not call other endpoints"),
    ] {
        for silent in ["", "SILENT "] {
            let call = |block| format!("SERVICE {silent}<http://up.example/> {{ {block} }}");
            let (shared, apart) = (call("?x :type ?c"), call("?a :type ?c"));
            for (group, ..) in beside_no_rows(&shared, &apart, &shared) {
                for query in [
                    format!("SELECT * {{ {group} }}"),
                    format!("SELECT * {{ {group} }} LIMIT 1"),
                    format!("ASK {{ {group} }}"),
                ] {
                    let (answer, calls) = answered(&local, &endpoints, &query, options);
                    let right = match silent {
                        "" => answer.as_ref().is_err_and(|e| e.contains(why)),
                        _ => none(&answer),
                    };
                    if !right || !calls.is_empty() {
                        wrong.push(format!("{query}: {answer:?}, not {why}, asked {calls:?}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An `EXISTS` that no row is left to be tested by asks an endpoint for none, whose call would be
/// made for each row. An `EXISTS` inside it is tested by the rows of the pattern around it, so its
/// call is made as for any row (SPARQL 1.1 Federated Query §2.3: once, and a failure fails the
/// query unless SILENT).
#[test]
fn an_exists_that_tests_no_row_makes_the_calls_of_the_one_inside_it_alone() {
    let (local, endpoints) = items_and_endpoints();
    let mut wrong = Vec::new();
    for (name, silent) in [
        ("down", ""),
        ("up", ""),
        ("down", "SILENT "),
        ("up", "SILENT "),
    ] {
        for not in ["", "NOT "] {
            let call = format!("SERVICE {silent}<http://{name}.example/> {{ ?a :type ?c }}");
            let inside = format!("?z :in :list FILTER EXISTS {{ {call} }}");
            for (inner, made) in [(call, 0), (inside, 1)] {
                let query = format!("SELECT * {{ ?x :none ?y FILTER {not}EXISTS {{ {inner} }} }}");
                let (answer, calls) = asked(&local, &endpoints, &query);
                let right = match (name, silent, made) {
                    ("down", "", 1) => answer.as_ref().is_err_and(|e| e.contains("down")),
                    _ => none(&answer),
                };
                if !right || calls.len() != made {
                    wrong.push(format!("{query}: {answer:?}, asked for {calls:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SEP-0006: LATERAL evaluates its right side for each solution of its left, with that
/// solution's values: for none, a call that reads them isn't made. A right side that reads none of
/// them is the same for each solution and is evaluated once. After no solution SEP-0006 asks for no
/// evaluation, and each release so far makes the call there all the same: the row without a left
/// solution whose call shares nothing (`?y`) holds that, not the specification.
#[test]
fn a_call_in_a_lateral_is_made_once_if_it_reads_nothing_of_the_left() {
    let (local, endpoints) = items_and_endpoints();
    let mut wrong = Vec::new();
    for (left, before, block, made) in [
        ("", "", "?a :type ?c", false),
        ("", "VALUES ?x { }", "?x :type ?c", false),
        ("1", "VALUES ?x { }", "?x :type ?c", false),
        ("", "VALUES ?x { }", "?y :type ?c", true),
        ("1", "VALUES ?x { }", "?y :type ?c", true),
    ] {
        for (name, answers) in [("down", 0), ("up", 500)] {
            let call = format!("SERVICE <http://{name}.example/> {{ {block} }}");
            let group = format!("VALUES ?a {{ {left} }} LATERAL {{ {before} {call} }}");
            for query in [
                format!("SELECT * {{ {group} }}"),
                format!("SELECT ?a ?c {{ {group} }} LIMIT 1"),
                format!("SELECT DISTINCT ?c {{ {group} }}"),
                format!("ASK {{ {group} }}"),
            ] {
                let (answer, calls) = asked(&local, &endpoints, &query);
                let right = match (made, name) {
                    (true, "down") => answer.as_ref().is_err_and(|e| e.contains("down")),
                    _ => none(&answer),
                };
                let asks = if made { vec![answers] } else { vec![] };
                if !right || calls != asks {
                    wrong.push(format!(
                        "{query}: {answer:?}, asked for {calls:?}, not {asks:?}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// No solution: no row, or an ASK's `false`.
fn none(answer: &Result<Vec<String>, String>) -> bool {
    (answer.as_ref()).is_ok_and(|rows| rows.is_empty() || rows == &["false".to_owned()])
}

/// Spec: SPARQL 1.1 §17.4.1.2: IF returns the value of the argument its condition picks. In the
/// other one a call beside no rows is not made, and its endpoint, which is down, changes nothing.
#[test]
fn a_call_beside_no_rows_in_an_if_argument_not_returned_is_not_made() {
    let (local, endpoints) = items_and_endpoints();
    let call = "SERVICE <http://down.example/> { ?x :type ?c }";
    for none in ["VALUES ?x { }", "?x :none ?y ."] {
        let query = format!(
            "SELECT (STR(?n) AS ?s) {{ BIND(IF(true, 1, EXISTS {{ {none} {call} }}) AS ?n) }}"
        );
        let (answer, calls) = asked(&local, &endpoints, &query);
        assert_eq!(answer, Ok(vec!["\"1\"".to_owned()]), "{query}");
        assert!(calls.is_empty(), "{query}: {calls:?}");
    }
}
