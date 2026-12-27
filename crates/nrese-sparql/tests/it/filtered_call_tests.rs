//! A FILTER outside a group with a vector search: the search ranks every row of the group, and
//! an endpoint written after the search is asked for the rows that pass, and for no others.

use std::sync::{Arc, Mutex};

use nrese_engine::vector::{DATATYPE, lexical};
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{
    QueryEvaluationError, QueryOptions, QueryResults, ResultCache, ServiceCall, ServiceClient,
    ServiceResults, Services, UpdateOptions, apply_update, evaluate_query,
};
use nrese_sparql_syntax::SparqlParser;

const PREFIXES: &str = "PREFIX : <http://example.com/> PREFIX nrv: <urn:nrese:vector:> ";
const UP: &str = "http://up.example/";
const DOWN: &str = "http://down.example/";
/// The nearest item, `:n`, and with it `:m`, which has the same vector.
const SEARCH: &str =
    "SERVICE nrv:search { ?v nrv:near \"[1.0, 0.0]\"^^<urn:nrese:vector:vector> ; nrv:k 1 }";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{local}"))
}

/// Two endpoints with one statement for each item, `DOWN` failing; the requests so far.
struct Endpoints {
    data: Engine,
    requests: Mutex<usize>,
}

impl ServiceClient for Endpoints {
    fn select(
        &self,
        endpoint: &str,
        query: &str,
        _call: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        *self.requests.lock().unwrap() += 1;
        if endpoint == DOWN {
            return Err(QueryEvaluationError::Service("the endpoint is down".into()));
        }
        let query = SparqlParser::new().parse_query(query).unwrap();
        let snapshot = self.data.snapshot();
        let QueryResults::Solutions(solutions) =
            evaluate_query(&snapshot, &query, &QueryOptions::default())?
        else {
            panic!("a SERVICE sends a SELECT")
        };
        let variables = solutions.variables().to_vec();
        let rows = solutions
            .map(|s| s.map(|s| variables.iter().map(|v| s.get(v).cloned()).collect()))
            .collect::<Result<_, _>>()?;
        Ok(ServiceResults { variables, rows })
    }
}

/// A store and its endpoints.
struct World {
    local: Engine,
    far: Arc<Endpoints>,
}

impl World {
    /// `items`, each with its endpoint, alike in the default graph and in `:g`: `:n` and `:m` at
    /// the search's vector, `:f` and `more` others apart from it.
    fn new(n: &str, m: Option<&str>, more: usize) -> Self {
        let engine = |quads: Vec<Quad>| {
            let engine = Engine::new(EngineConfig::default()).unwrap();
            let mut tx = engine.transaction();
            quads.iter().for_each(|quad| {
                tx.insert(quad.as_ref());
            });
            tx.commit().unwrap();
            engine
        };
        let vector = |y: f32| {
            let datatype = Datatype::new(NamedNode::new_unchecked(DATATYPE)).unwrap();
            Literal::new_typed_literal(lexical(&[if y == 0.0 { 1.0 } else { 0.1 }, y]), datatype)
        };
        let mut items = vec![("n".to_owned(), 0.0, n), ("f".to_owned(), 1.0, n)];
        items.extend(m.map(|m| ("m".to_owned(), 0.0, m)));
        items.extend((0..more).map(|i| (format!("i{i}"), 2.0 + i as f32, n)));
        let (mut local, mut remote) = (Vec::new(), Vec::new());
        for (item, y, endpoint) in &items {
            let endpoint = NamedNode::new_unchecked(*endpoint);
            for graph in [GraphName::DefaultGraph, ex("g").into()] {
                for (p, o) in [
                    ("emb", Term::from(vector(*y))),
                    ("ep", endpoint.clone().into()),
                    ("is", ex("item").into()),
                ] {
                    local.push(Quad::new(ex(item), ex(p), o, graph.clone()));
                }
            }
            let answer = ex(&format!("o{item}"));
            for (p, o) in [("q", answer), ("via", NamedNode::new_unchecked(UP))] {
                remote.push(Quad::new(ex(item), ex(p), o, GraphName::DefaultGraph));
            }
        }
        let requests = Mutex::default();
        let data = engine(remote);
        World {
            local: engine(local),
            far: Arc::new(Endpoints { data, requests }),
        }
    }

    /// The rows of `query`, sorted, a value by its local name and `-` for none, or its error; and
    /// the requests it made.
    fn answer(
        &self,
        query: &str,
        cache: Option<&Arc<ResultCache>>,
    ) -> (Result<String, String>, usize) {
        *self.far.requests.lock().unwrap() = 0;
        let query = SparqlParser::new()
            .parse_query(&format!("{PREFIXES}{query}"))
            .unwrap();
        let options = QueryOptions {
            services: Some(Services(self.far.clone())),
            result_cache: cache.cloned(),
            ..QueryOptions::default()
        };
        let rows = || -> Result<String, QueryEvaluationError> {
            let snapshot = self.local.snapshot();
            let QueryResults::Solutions(solutions) = evaluate_query(&snapshot, &query, &options)?
            else {
                panic!("a SELECT")
            };
            let variables = solutions.variables().to_vec();
            let name = |term: Option<&Term>| match term {
                Some(Term::NamedNode(n)) => n.as_str().rsplit('/').next().unwrap().to_owned(),
                Some(term) => term.to_string(),
                None => "-".into(),
            };
            let mut rows = solutions
                .map(|s| {
                    s.map(|s| {
                        variables
                            .iter()
                            .map(|v| name(s.get(v)))
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            rows.sort();
            Ok(rows.join(", "))
        };
        let rows = rows().map_err(|error| error.to_string());
        (rows, *self.far.requests.lock().unwrap())
    }
}

/// Spec: SPARQL 1.1 §18.5: a FILTER around a group keeps the rows that pass. Only those are sent to
/// an endpoint written after the group's last search. `:n` has an endpoint that is up, `:m`, as near,
/// one that is down; the rows and the number of requests.
#[test]
fn an_endpoint_after_the_last_search_is_sent_only_the_rows_a_filter_around_the_group_leaves() {
    let world = World::new(UP, Some(DOWN), 0);
    let group = format!("?a :emb ?v ; :ep ?ep . {SEARCH}");
    let call = "SERVICE ?ep { ?a :q ?c }";
    for (group, filter, rows, requests) in [
        // No row passes: none is asked, by a variable, by name or for an OPTIONAL.
        (format!("{group} {call}"), "?a = :none", "", 0),
        (
            format!("{group} SERVICE <{DOWN}> {{ ?a :q ?c }}"),
            "?a = :none",
            "",
            0,
        ),
        (
            format!("{group} OPTIONAL {{ {call} }}"),
            "?a = :none",
            "",
            0,
        ),
        // A row passes, and the search doesn't find it.
        (format!("{group} {call}"), "?a = :f", "", 0),
        // One of the two found passes.
        (format!("{group} {call}"), "?a = :n", "n on", 1),
        (
            format!("{group} OPTIONAL {{ {call} }}"),
            "?a = :n",
            "n on",
            1,
        ),
        (
            format!("{group} {call} OPTIONAL {{ ?a :no ?l }} BIND(1 AS ?one)"),
            "?a = :n",
            "n on",
            1,
        ),
        // Past the call of an OPTIONAL to another; two calls, the second's endpoint from the first.
        (
            format!("{group} OPTIONAL {{ SERVICE <{DOWN}> {{ ?a :q ?d }} }} {call}"),
            "?a = :none",
            "",
            0,
        ),
        (
            format!("{group} SERVICE <{UP}> {{ ?a :via ?e }} SERVICE ?e {{ ?a :q ?c }}"),
            "?a = :n",
            "n on",
            2,
        ),
        // A part of the FILTER that reads the endpoint's answer.
        (format!("{group} {call}"), "?a = :n && ?c != :none", "n on", 1),
        // A second search ranks all that the first found, `:n` before `:f`.
        (
            "?a :emb ?v . SERVICE nrv:search { ?v nrv:near \"[1.0, 0.0]\"^^nrv:vector ; nrv:k 2 }
             OPTIONAL { SERVICE nrv:search { ?v nrv:near \"[1.0, 0.0]\"^^nrv:vector ; nrv:k 1 ; nrv:rank ?c } }"
                .into(),
            "?a = :f",
            "f -",
            0,
        ),
        // After both searches; between them it adds to what the second ranks, so for all rows.
        (format!("{group} {SEARCH} {call}"), "?a = :n", "n on", 1),
        (
            format!("{group} SERVICE SILENT ?ep {{ ?a :q ?d }} {SEARCH} {call}"),
            "?a = :n",
            "n on",
            3,
        ),
    ] {
        let query = format!("SELECT ?a ?c {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}");
        assert_eq!(
            world.answer(&query, None),
            (Ok(rows.to_owned()), requests),
            "{query}"
        );
    }
}

/// Spec: the same for an endpoint written before the search: where no row passes, its answer adds
/// none, so one that is down fails no query.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn an_endpoint_before_a_search_is_not_asked_if_no_row_passes_a_filter_around_the_group() {
    let query = format!(
        "SELECT ?a ?c {{ {{ SELECT * {{ ?a :emb ?v ; :ep ?ep . SERVICE ?ep {{ ?a :q ?c }} {SEARCH} }} }}
         FILTER(?a = :none) }}"
    );
    let world = World::new(DOWN, None, 0);
    assert_eq!(
        world.answer(&query, None),
        (Ok(String::new()), 0),
        "{query}"
    );
}

/// Whether a FILTER lets an item pass.
type Passes = fn(&str) -> bool;

/// A query, whether it calls `UP` or `DOWN` by name or by `?ep`, whether SILENT, and the items its
/// FILTER lets pass.
struct Case {
    query: String,
    named: Option<&'static str>,
    silent: bool,
    passes: Passes,
}

/// Every group of a search and a call after it (joined, or the OPTIONAL of the group), with what may
/// end it, in all that a FILTER may stand around.
fn cases() -> Vec<Case> {
    let filters: [(&str, Passes); 6] = [
        ("?a = :none", |_| false),
        ("?a = :f", |a| a == "f"),
        ("?a = :n", |a| a == "n"),
        ("?a != :none", |_| true),
        ("?ep = :none", |_| false),
        ("?ep != :none && ?a = :n", |a| a == "n"),
    ];
    let mut cases = Vec::new();
    for named in [None, Some(UP), Some(DOWN)] {
        for silent in [false, true] {
            let name = named.map_or("?ep".into(), |name| format!("<{name}>"));
            let call = format!(
                "SERVICE {} {name} {{ ?a :q ?c }}",
                if silent { "SILENT" } else { "" }
            );
            for call in [call.clone(), format!("OPTIONAL {{ {call} }}")] {
                for end in [
                    "",
                    "BIND(1 AS ?one)",
                    "OPTIONAL { ?a :no ?l }",
                    "MINUS { ?a :no ?l }",
                    "OPTIONAL { ?a :no ?l } BIND(?a AS ?same)",
                    "FILTER EXISTS { ?a :is ?k }",
                ] {
                    let group = format!("?a :emb ?v ; :ep ?ep . {SEARCH} {call} {end}");
                    for (filter, passes) in filters {
                        // Beside a pattern in braces, and before one, neither with a row that passes.
                        let inner = [
                            format!(
                                "{{ SELECT * {{ ?a :is ?t . {{ {group} BIND(2 AS ?two) }} }} }}"
                            ),
                            format!("{{ SELECT * {{ {group} ?a :is ?t }} }}"),
                        ];
                        let inner = inner.into_iter().filter(|_| filter == "?a = :none");
                        for around in inner.chain([
                            format!("{{ SELECT * {{ {group} }} }}"),
                            format!("{{ SELECT * {{ {group} }} ORDER BY ?a }}"),
                            format!(
                                "{{ SELECT * {{ {{ {group} }} UNION {{ ?a :no ?c ; :ep ?ep }} }} }}"
                            ),
                            format!("GRAPH :g {{ {group} }}"),
                            format!("?a :is ?t . {{ SELECT * {{ {group} }} }}"),
                        ]) {
                            for select in ["SELECT ?a ?c", "SELECT DISTINCT ?a ?c"] {
                                let query = format!("{select} {{ {around} FILTER({filter}) }}");
                                cases.push(Case {
                                    query,
                                    named,
                                    silent,
                                    passes,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    cases
}

/// Spec: SPARQL 1.1 §18.5: a FILTER outside a group keeps of the group's rows those that pass. The
/// group's search finds `:n`, and `:m` where it is as near, whatever the FILTER says; the rows are
/// those of the two that pass, each with its endpoint's answer. An endpoint is asked once if a row
/// that passes needs it, else never: one that is down fails the query only then.
#[test]
fn an_endpoint_after_a_search_is_asked_for_the_rows_that_pass_a_filter_around_the_group() {
    let cases = cases();
    let worlds: Vec<_> = [(UP, None), (DOWN, None), (UP, Some(DOWN)), (DOWN, Some(UP))]
        .into_iter()
        .flat_map(|(n, m)| [0, 70].map(|more| (n, m, more)))
        .collect();
    let wrong = |&(n, m, more): &(&str, Option<&str>, usize)| {
        let world = World::new(n, m, more);
        let mut wrong = Vec::new();
        for case in &cases {
            let passing: Vec<(&str, &str)> = [("m", m), ("n", Some(n))]
                .into_iter()
                .filter_map(|(item, own)| Some((item, case.named.or(own)?)))
                .filter(|(item, _)| own_exists(item, m) && (case.passes)(item))
                .collect();
            let mut asked: Vec<&str> = passing.iter().map(|&(_, endpoint)| endpoint).collect();
            asked.dedup();
            let rows = passing.iter().map(|&(item, endpoint)| match endpoint {
                DOWN => format!("{item} -"),
                _ => format!("{item} o{item}"),
            });
            let want = match asked.contains(&DOWN) && !case.silent {
                true => None,
                false => Some(rows.collect::<Vec<_>>().join(", ")),
            };
            let (got, requests) = world.answer(&case.query, None);
            let right = got.as_ref().ok() == want.as_ref();
            // Of two endpoints, the failure of one may leave the other unasked.
            if !right || requests != asked.len() && (want.is_some() || requests == 0) {
                wrong.push(format!(
                    "{n} {m:?} {more}: {}: {got:?} by {requests}",
                    case.query
                ));
            }
        }
        wrong
    };
    let wrong: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = worlds
            .iter()
            .map(|w| scope.spawn(move || wrong(w)))
            .collect();
        running
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    assert!(
        wrong.is_empty(),
        "{} wrong: {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(5)]
    );
}

/// Whether the store has `item`: `:m` only where it is given an endpoint.
fn own_exists(item: &str, m: Option<&str>) -> bool {
    item != "m" || m.is_some()
}

/// Spec: what a query leaves in the result cache is right for every later one. After each query
/// whose FILTER no row passes, and whose endpoint is down, the patterns beside its search answer
/// with the same cache as without one.
#[test]
fn a_call_not_made_leaves_the_cache_right() {
    let world = World::new(DOWN, None, 70);
    for case in cases().iter().step_by(7).filter(|case| !(case.passes)("n")) {
        let cache = Arc::new(ResultCache::new(16 << 20).admitting_all());
        let (query, cached) = (&case.query, Some(&cache));
        assert_eq!(
            world.answer(query, cached),
            (Ok(String::new()), 0),
            "{query}"
        );
        for later in [
            "SELECT * { ?a :emb ?v ; :ep ?ep }",
            "SELECT * { GRAPH :g { ?a :emb ?v ; :ep ?ep } }",
        ] {
            assert_eq!(
                world.answer(later, cached),
                world.answer(later, None),
                "{query}"
            );
        }
    }
}

/// Spec: SPARQL 1.1 Update §3.1.3: an INSERT writes its template for each row of its WHERE, so
/// what that gives as a query: `:n` with its answer where it passes the FILTER, else nothing.
#[test]
fn an_update_writes_for_the_rows_that_pass_a_filter_around_the_group() {
    let world = World::new(UP, None, 70);
    let update = |text: &str| {
        let update = SparqlParser::new()
            .parse_update(&format!("{PREFIXES}{text}"))
            .unwrap();
        let options = UpdateOptions {
            services: Some(Services(world.far.clone())),
            ..UpdateOptions::default()
        };
        let mut tx = world.local.transaction();
        apply_update(&mut tx, &update, &options).unwrap_or_else(|error| panic!("{error}: {text}"));
        tx.commit().unwrap();
    };
    for case in cases().iter().step_by(7) {
        let passes = (case.passes)("n");
        if passes && case.named == Some(DOWN) {
            continue;
        }
        let pattern = &case.query[case.query.find('{').unwrap()..];
        update(&format!("INSERT {{ ?a :got ?c }} WHERE {pattern}"));
        let written = if passes { "n on" } else { "" };
        assert_eq!(
            world.answer("SELECT ?a ?c { ?a :got ?c }", None).0,
            Ok(written.to_owned()),
            "{pattern}"
        );
        update("DELETE WHERE { ?a :got ?c }");
    }
}
