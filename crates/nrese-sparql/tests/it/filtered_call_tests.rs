//! A FILTER outside a group with a vector search: the search ranks every row of the group, and
//! an endpoint written after the search is asked for the rows that pass, and for no others.

use std::sync::{Arc, Mutex};

use nrese_engine::vector::{DATATYPE, lexical};
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{
    GraphAccess, QueryEvaluationError, QueryOptions, QueryResults, ResultCache, ServiceCall,
    ServiceClient, ServiceResults, Services, UpdateOptions, apply_update, evaluate_query,
    explain_query,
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
        // What all items are has one name, and so has something that none is.
        for kind in ["item", "empty"] {
            local.push(Quad::new(
                ex(kind),
                ex("named"),
                ex("one"),
                GraphName::DefaultGraph,
            ));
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
        let result_cache = cache.cloned();
        self.answer_by(
            query,
            QueryOptions {
                result_cache,
                ..QueryOptions::default()
            },
        )
    }

    /// [`Self::answer`] with the caller's `options`.
    fn answer_by(&self, query: &str, options: QueryOptions) -> (Result<String, String>, usize) {
        *self.far.requests.lock().unwrap() = 0;
        let query = SparqlParser::new()
            .parse_query(&format!("{PREFIXES}{query}"))
            .unwrap();
        let options = QueryOptions {
            services: Some(Services(self.far.clone())),
            ..options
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

/// Where a call may stand in a group with a search: each with the group's text, and whether `?ep` is
/// bound where the FILTER stands.
fn placed(call: &str) -> [(&'static str, String, bool); 10] {
    let items = "?a :emb ?v ; :ep ?ep .";
    let apart = format!("?a :is ?k ; :ep ?ep . {call}");
    [
        ("after", format!("{items} {SEARCH} {call}"), true),
        ("before", format!("{items} {call} {SEARCH}"), true),
        (
            "OPTIONAL after",
            format!("{items} {SEARCH} OPTIONAL {{ {call} }}"),
            true,
        ),
        (
            "OPTIONAL before",
            format!("{items} OPTIONAL {{ {call} }} {SEARCH}"),
            true,
        ),
        (
            "GRAPH after",
            format!("?a :emb ?v . {SEARCH} GRAPH :g {{ {apart} }}"),
            true,
        ),
        (
            "GRAPH before",
            format!("?a :emb ?v . GRAPH :g {{ {apart} }} {SEARCH}"),
            true,
        ),
        (
            "subquery after",
            format!("?a :emb ?v . {SEARCH} {{ SELECT ?a ?c {{ {apart} }} }}"),
            false,
        ),
        (
            "subquery before",
            format!("?a :emb ?v . {{ SELECT ?a ?c {{ {apart} }} }} {SEARCH}"),
            false,
        ),
        (
            "UNION beside",
            format!("?a :emb ?v . {SEARCH} {{ {apart} }} UNION {{ ?a :no ?c }}"),
            false,
        ),
        (
            "before an OPTIONAL search",
            format!("{items} {SEARCH} {call} OPTIONAL {{ {SEARCH} }}"),
            true,
        ),
    ]
}

/// Groups of two items, of twenty and of seventy, the search first from fifty on.
const SIZES: [usize; 3] = [0, 20, 70];

/// Spec: SPARQL 1.1 §18.5: where no row of a group passes the FILTER around it, no answer of an
/// endpoint adds one, wherever its call stands: it isn't asked, so one that is down fails no query.
#[test]
fn no_endpoint_is_asked_where_no_row_of_the_group_passes() {
    let mut wrong = Vec::new();
    for more in SIZES {
        let world = World::new(DOWN, None, more);
        for name in ["?ep".to_owned(), format!("<{DOWN}>")] {
            for (place, group, bound) in placed(&format!("SERVICE {name} {{ ?a :q ?c }}")) {
                let filters = [
                    "?a = :none",
                    "?a = :none && ?a != :f",
                    "!isIRI(?a)",
                    "?ep = :none",
                ];
                for filter in &filters[..if bound { 4 } else { 3 }] {
                    for around in [
                        format!("{{ SELECT * {{ {group} }} }}"),
                        format!("GRAPH :g {{ {group} }}"),
                    ] {
                        for select in ["SELECT", "SELECT DISTINCT"] {
                            let query = format!("{select} ?a ?c {{ {around} FILTER({filter}) }}");
                            let got = world.answer(&query, None);
                            if got != (Ok(String::new()), 0) {
                                wrong.push(format!("{more} {place}: {query}: {got:?}"));
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong: {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(5)]
    );
}

/// Spec: SPARQL 1.1 §18.5: the FILTER chooses among the rows of the group, whose search ranks all of
/// them: `:n` with its answer where the FILTER lets it pass, whether the FILTER picks few rows, many or
/// none, and however many there are.
#[test]
fn a_filter_around_a_group_gives_the_rows_of_the_group_that_pass() {
    let mut wrong = Vec::new();
    for more in SIZES {
        let world = World::new(UP, None, more);
        for (place, group, _) in placed(&format!("SERVICE <{UP}> {{ ?a :q ?c }}")) {
            for (filter, passes) in [
                ("?a = :none", false),
                ("?a = :f", false),
                ("?a = :n", true),
                (":n = ?a", true),
                ("sameTerm(?a, :n)", true),
                ("?a IN (:n, :f)", true),
                ("?a != :none", true),
                ("?a != :n", false),
                ("?a = :n && RAND() < 2", true),
                ("?a = :n || ?a = :f", true),
                ("STRENDS(STR(?a), \"n\")", true),
                ("STRENDS(STR(?a), \"none\")", false),
                ("?a = :n && EXISTS { ?a :is ?k2 }", true),
                ("?a = :n && NOT EXISTS { ?a :is ?k2 }", false),
            ] {
                let query =
                    format!("SELECT ?a ?c {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}");
                let (got, _) = world.answer(&query, None);
                if got.as_deref() != Ok(if passes { "n on" } else { "" }) {
                    wrong.push(format!("{more} {place}: {query}: {got:?}"));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong: {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(5)]
    );
}

/// Spec: SPARQL 1.1 §17.4.1.4 and §18.6: an `EXISTS` is tested for the rows of the group, and a call
/// in it made for them: once for the one row the search leaves, not once more to see whether any row
/// passes. A part of the FILTER that draws a value is evaluated for the group's rows alone as well,
/// beside a part that lets none pass too; `NOW()` is one value in the whole query.
#[test]
fn a_filter_that_calls_or_draws_is_evaluated_for_the_rows_of_the_group_alone() {
    let mut wrong = Vec::new();
    for more in SIZES {
        let world = World::new(UP, None, more);
        let own = format!("?a :emb ?v ; :ep ?ep . {SEARCH}");
        let called = format!("{own} SERVICE <{UP}> {{ ?a :q ?c }}");
        let before =
            format!("?a :emb ?v ; :ep ?ep . SERVICE SILENT <{UP}> {{ ?a :q ?c }} {SEARCH}");
        let calls = format!("EXISTS {{ SERVICE <{UP}> {{ ?a :q ?o }} }}");
        let searches = format!(
            "EXISTS {{ ?a :emb ?v2 . {} }}",
            SEARCH.replace("?v ", "?v2 ")
        );
        let kinds = [
            (calls.as_str(), 1),
            (searches.as_str(), 0),
            ("RAND() < 2", 0),
            ("STRLEN(STR(UUID())) > 9", 0),
            ("STRLEN(STRUUID()) > 9", 0),
            ("ISBLANK(BNODE())", 0),
            ("NOW() = NOW()", 0),
        ];
        for (part, requests) in kinds {
            for (group, asked) in [(&own, 0), (&called, 1), (&before, usize::MAX)] {
                for (filter, rows) in [
                    (part.to_owned(), "n"),
                    (format!("?a = :n && {part}"), "n"),
                    (format!("?a = :none && {part}"), ""),
                    (format!("?a = IF({part}, :n, :none)"), "n"),
                ] {
                    // Before a search that goes first a call is made for the hits it tries.
                    let most = match (rows, asked) {
                        ("", _) => 0,
                        (_, usize::MAX) => usize::MAX,
                        _ => asked + requests,
                    };
                    for query in [
                        format!("SELECT ?a {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}"),
                        format!("SELECT ?a {{ {group} FILTER({filter}) }}"),
                    ] {
                        let (got, sent) = world.answer(&query, None);
                        if got.as_deref() != Ok(rows) || sent > most {
                            wrong.push(format!("{more}: {query}: {got:?}, {sent} requests"));
                        }
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong: {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(5)]
    );
}

/// Spec: docs/ops/http-api.md, Vector similarity search: options are taken as given or refused. A
/// search that refuses its own is an error, whether or not a row passes the FILTER around its group.
#[test]
fn a_search_that_is_refused_is_an_error_where_no_row_passes_too() {
    for more in SIZES {
        let world = World::new(UP, None, more);
        for (option, why) in [
            ("nrv:k 0", "nrv:k"),
            ("nrv:nosuch 1", "nosuch"),
            ("nrv:metric \"no\"", "nrv:metric"),
        ] {
            let search = SEARCH.replace("nrv:k 1", option);
            // The group's own search, and one in a part that isn't evaluated where none passes.
            for own in [search.clone(), format!("OPTIONAL {{ {search} }} {SEARCH}")] {
                let query = format!(
                    "SELECT ?a {{ {{ SELECT * {{ ?a :emb ?v . {own} }} }} FILTER(?a = :none) }}"
                );
                let (got, _) = world.answer(&query, None);
                assert!(
                    got.as_ref().is_err_and(|e| e.contains(why)),
                    "{more}: {query}: {got:?}"
                );
            }
        }
    }
}

/// Spec: SPARQL 1.1 §18.5: a group of which no row passes the FILTER around it is empty, whatever
/// joins its parts: a search needs no value for the vector a call would have brought it, and a call
/// that shares no name with the rows isn't made.
#[test]
fn a_group_of_which_no_row_passes_is_not_gone_through() {
    for more in SIZES {
        let world = World::new(UP, None, more);
        let near = SEARCH.replace("\"[1.0, 0.0]\"^^<urn:nrese:vector:vector>", "?c");
        assert_ne!(near, SEARCH);
        for name in ["?ep".to_owned(), format!("<{UP}>")] {
            for (item, search) in [("?a", near.as_str()), ("?other", SEARCH)] {
                let call = format!("SERVICE {name} {{ {item} :q ?c }}");
                for filter in ["?a = :none", "!isIRI(?a)"] {
                    let query = format!(
                        "SELECT ?a {{ {{ SELECT * {{ ?a :emb ?v ; :ep ?ep . {call} {search} }} }} \
                         FILTER({filter}) }}"
                    );
                    let answer = world.answer(&query, None);
                    assert_eq!(answer, (Ok(String::new()), 0), "{more}: {query}");
                }
            }
        }
    }
}

/// Spec: docs/ops/config-reference.md, federation: a call is an error where the server makes none, and
/// for a requester who may make none. A query that names its endpoint is refused though no row passes
/// the FILTER around it; where the rows name it, there is an endpoint to refuse only if one passes. So
/// it is in a GRAPH, whose pattern is evaluated only where there is such a graph.
#[test]
fn a_call_nobody_may_make_is_refused_where_an_endpoint_is_named() {
    for more in SIZES {
        let world = World::new(UP, None, more);
        let mut reader = GraphAccess::default();
        reader.patterns.default_graph = true;
        reader.patterns.graphs = vec!["http://example.com/g".into()];
        for (services, access, why) in [
            (None, None, "federation is not enabled"),
            (
                Some(Services(world.far.clone())),
                Some(Arc::new(reader)),
                "may not call other endpoints",
            ),
        ] {
            for (name, filter, refused) in [
                (format!("<{UP}>"), "?a = :none", true),
                ("?ep".into(), "?a = :none", false),
                (format!("<{UP}>"), "?a = :n", true),
                ("?ep".into(), "?a = :n", true),
            ] {
                let call = format!("SERVICE {name} {{ ?a :q ?c }}");
                for (place, group, _) in &placed(&call) {
                    let refused = refused && (filter == "?a = :n" || !place.starts_with("GRAPH"));
                    let query = format!(
                        "{PREFIXES}SELECT ?a ?c {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}"
                    );
                    let parsed = SparqlParser::new().parse_query(&query).unwrap();
                    let options = QueryOptions {
                        services: services.clone(),
                        access: access.clone(),
                        ..QueryOptions::default()
                    };
                    let snapshot = world.local.snapshot();
                    let got = match evaluate_query(&snapshot, &parsed, &options) {
                        Ok(QueryResults::Solutions(rows)) => {
                            rows.collect::<Result<Vec<_>, _>>().map(|rows| rows.len())
                        }
                        Ok(_) => panic!("a SELECT"),
                        Err(error) => Err(error),
                    };
                    let got = got.map_err(|error| error.to_string());
                    // `?ep` may have no value yet where its call stands: an error as well.
                    let right = match refused {
                        true => got
                            .as_ref()
                            .is_err_and(|e| e.contains(why) || name == "?ep"),
                        false => got == Ok(0),
                    };
                    assert!(right, "{more} {place} {why}: {query}: {got:?}");
                }
            }
        }
    }
}

/// Spec: SPARQL 1.1 §18.5: what is never evaluated makes no error. A call that nobody may make, in a
/// graph that isn't there, or in an EXISTS or right of a LATERAL that no row reaches, leaves the rest of
/// the query its rows.
#[test]
fn a_call_that_is_never_reached_is_not_refused_in_a_group_of_which_no_row_passes() {
    let call = format!("SERVICE <{UP}> {{ ?a :q ?c }}");
    for more in SIZES {
        let world = World::new(UP, None, more);
        for part in [
            format!("GRAPH :absent {{ ?a :is ?k . {call} }}"),
            format!("?a :emb ?v . OPTIONAL {{ GRAPH :absent {{ ?a :is ?k . {call} }} }}"),
            format!("?a :emb ?v . OPTIONAL {{ ?a :no ?k FILTER EXISTS {{ {call} }} }}"),
            format!("VALUES ?a {{ :n }} {{ ?s :no ?o LATERAL {{ {call} }} }}"),
        ] {
            let query = format!(
                "{PREFIXES}SELECT ?a {{ {{ {{ SELECT * {{ {part} {SEARCH} }} }} FILTER(?a = :none) }}
                 UNION {{ VALUES ?a {{ :ok }} }} }}"
            );
            let parsed = SparqlParser::new().parse_query(&query).unwrap();
            let snapshot = world.local.snapshot();
            let rows = match evaluate_query(&snapshot, &parsed, &QueryOptions::default()) {
                Ok(QueryResults::Solutions(rows)) => rows.collect::<Result<Vec<_>, _>>(),
                Ok(_) => panic!("a SELECT"),
                Err(error) => Err(error),
            };
            let rows = rows
                .map(|rows| rows.len())
                .map_err(|error| error.to_string());
            assert_eq!(rows, Ok(1), "{more}: {query}");
        }
    }
}

/// Spec: docs/ops/http-api.md, `explain=true`: a step for each operator that ran, and for each call
/// whether it was made, with its requests, or not, and why.
#[test]
fn explain_tells_the_calls_made_and_those_no_row_needed() {
    let world = World::new(UP, None, 20);
    let steps = |group: &str, filter: &str| {
        let query =
            format!("{PREFIXES}SELECT ?a ?c {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}");
        let query = SparqlParser::new().parse_query(&query).unwrap();
        let options = QueryOptions {
            services: Some(Services(world.far.clone())),
            ..QueryOptions::default()
        };
        let ran = explain_query(&world.local.snapshot(), &query, &options).unwrap();
        let steps = ran
            .steps
            .into_iter()
            .map(|step| (step.operator, step.detail));
        steps.collect::<Vec<(String, String)>>()
    };
    // The call leaves only `:f`, which doesn't pass: it was made, and only the one behind the search wasn't.
    let group = format!(
        "?a :is ?i ; :ep ?ep . SERVICE <{UP}> {{ ?a :q :of }} {SEARCH} SERVICE ?ep {{ ?a :q ?c }}"
    );
    let mut told = steps(&group, "?a = :n");
    told.retain(|(step, _)| step.ends_with("called"));
    let named = |step: &str, detail: String| (step.to_owned(), detail);
    assert_eq!(
        told,
        [
            named("called", format!("<{UP}>")),
            named("not called", "?ep: no row needed it".to_owned())
        ]
    );
    for name in ["?ep".to_owned(), format!("<{UP}>")] {
        for (filter, call, detail) in [
            ("?a = :n", "called", format!("<{UP}>")),
            (
                "?a = :none",
                "not called",
                format!("{name}: no row needed it"),
            ),
        ] {
            let group = format!("?a :emb ?v ; :ep ?ep . {SEARCH} SERVICE {name} {{ ?a :q ?c }}");
            let steps = steps(&group, filter);
            let told: Vec<_> = steps
                .iter()
                .filter(|(step, _)| step.ends_with("called"))
                .collect();
            assert_eq!(
                told,
                [&(call.to_owned(), detail)],
                "{name} {filter}: {steps:?}"
            );
            // The group's own join and the one with the call.
            let joins = steps
                .iter()
                .filter(|(step, detail)| step == "join" && detail.is_empty());
            assert_eq!(joins.count(), 2, "{name} {filter}: {steps:?}");
        }
    }
    // A call that was made, and left no row that passes, was needed.
    let call = format!("{{ SELECT ?a ?c {{ ?a :is ?k . SERVICE <{UP}> {{ ?a :no ?c }} }} }}");
    let steps = steps(&format!("?a :emb ?v . {call} {SEARCH}"), "?a = :n");
    let told = steps.iter().map(|(step, _)| step.as_str());
    let told: Vec<_> = told.filter(|step| step.ends_with("called")).collect();
    assert_eq!(told, ["called"], "{steps:?}");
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

/// Spec: SPARQL 1.1 §18.5 (Distinct), §11.1: DISTINCT, and an aggregate that ignores duplicates, are of the group's own
/// solutions. So a search in the group ranks the group's rows there too, and a call is made to the endpoint they name.
/// Of the items only `:f`, the farthest, is listed in the group.
#[test]
fn a_search_under_distinct_or_a_grouping_ranks_the_rows_of_its_group() {
    let world = World::new(UP, None, 20);
    let listed = "VALUES ?a { :f } ?a :emb ?v ; :ep ?ep .";
    let call = "SERVICE ?ep { ?a :q ?c }";
    let named = format!("SERVICE <{UP}> {{ ?a :q ?c }}");
    for (group, answer, requests) in [
        (format!("{listed} {SEARCH}"), "f -", 0),
        (format!("{listed} {call}"), "f of", 1),
        (format!("{listed} {call} {SEARCH}"), "f of", 1),
        (format!("{listed} {named} {SEARCH}"), "f of", 1),
        (
            format!("{listed} {SEARCH} OPTIONAL {{ {call} }}"),
            "f of",
            1,
        ),
        // The endpoint's name comes from an OPTIONAL of its own.
        (
            format!(
                "{listed} OPTIONAL {{ ?a :ep ?from }} OPTIONAL {{ SERVICE ?from {{ ?a :q ?c }} }}"
            ),
            "f of",
            1,
        ),
        (
            format!(
                "{listed} OPTIONAL {{ ?a :ep ?from }} OPTIONAL {{ SERVICE SILENT ?from {{ ?a :q ?c }} }}"
            ),
            "f of",
            1,
        ),
        (
            format!("{{ {listed} {named} {SEARCH} }} UNION {{ ?a :other ?c }}"),
            "f of",
            1,
        ),
    ] {
        for query in [
            format!("SELECT DISTINCT ?a ?c {{ {group} }}"),
            format!("SELECT DISTINCT ?a ?c {{ {group} FILTER(?a != :none) }}"),
            format!("SELECT ?a ?c {{ {group} }} GROUP BY ?a ?c"),
            format!("SELECT ?a (SAMPLE(?c) AS ?d) {{ {group} }} GROUP BY ?a"),
        ] {
            assert_eq!(
                world.answer(&query, None),
                (Ok(answer.to_owned()), requests),
                "{query}"
            );
        }
    }
    // An aggregate that only orders or chooses the groups reads the call too, and with it the endpoint's name.
    let group =
        "VALUES ?a { :f } OPTIONAL { ?a :ep ?from } OPTIONAL { SERVICE ?from { ?a :q ?c } }";
    for end in ["HAVING (SAMPLE(?c) = :of)", "ORDER BY MIN(?c)"] {
        let query = format!("SELECT ?a {{ {group} }} GROUP BY ?a {end}");
        assert_eq!(world.answer(&query, None), (Ok("f".into()), 1), "{query}");
    }
    // A call after them leaves an OPTIONAL that names its own endpoint as it is.
    let own = "OPTIONAL { ?a :ep ?ep . SERVICE ?ep { ?a :q ?b } }";
    let query = format!(
        "SELECT DISTINCT ?a ?b ?c {{ ?a :emb ?v . {SEARCH} {own} OPTIONAL {{ {named} }} }}"
    );
    assert_eq!(
        world.answer(&query, None),
        (Ok("n on on".into()), 2),
        "{query}"
    );
    // So does a later one whose EXISTS, true for any value, looks at what the call brings.
    let own = "OPTIONAL { ?a :ep ?ep . SERVICE ?ep { ?a :q ?b } }";
    let later =
        "OPTIONAL { ?a :is ?c FILTER EXISTS { ?d :is ?c FILTER(!BOUND(?b) || ?b != :none) } }";
    let query = format!(
        "SELECT ?a (COUNT(DISTINCT ?b) AS ?n) (COUNT(DISTINCT ?c) AS ?m) {{ VALUES ?a {{ :f }} {own} {later} }} GROUP BY ?a"
    );
    let one = Literal::from(1_i32);
    assert_eq!(
        world.answer(&query, None),
        (Ok(format!("f {one} {one}")), 1),
        "{query}"
    );
}

/// Spec: as above, and what stands outside a search's group chooses among what it finds: braces with a BIND find
/// `:n`, the nearest item, which the FILTER around them drops.
#[test]
fn a_filter_around_braces_with_a_search_does_not_narrow_it_under_distinct() {
    let world = World::new(UP, None, 20);
    let group = format!("?a :ep ?ep . {{ ?a :is ?i ; :emb ?v . {SEARCH} BIND(1 AS ?d) }}");
    for (filter, answer) in [("", "n"), ("FILTER(?a = :n)", "n"), ("FILTER(?a = :f)", "")] {
        for query in [
            format!("SELECT DISTINCT ?a {{ {group} {filter} }}"),
            format!("SELECT (MIN(?a) AS ?b) {{ {group} {filter} }} GROUP BY ?a"),
        ] {
            assert_eq!(
                world.answer(&query, None),
                (Ok(answer.to_owned()), 0),
                "{query}"
            );
        }
    }
}

/// Spec: SPARQL 1.1 §11.2: a grouping gives its keys and aggregates; an OPTIONAL that neither reads removes no row, so
/// its endpoint, here down, needs no request.
#[test]
fn an_optional_call_that_a_grouping_does_not_read_is_not_made() {
    let world = World::new(DOWN, None, 20);
    let one = "?a :ep ?ep OPTIONAL { SERVICE ?ep { ?a :q ?c } }";
    // The second reads the first one's variable, the third example only in its EXISTS, but nothing reads the second.
    let two = format!(
        "OPTIONAL {{ SERVICE <{DOWN}> {{ ?a :via ?ep }} }} OPTIONAL {{ SERVICE ?ep {{ ?a :q ?c }} }}"
    );
    let exists = format!(
        "OPTIONAL {{ SERVICE <{DOWN}> {{ ?a :q ?c }} }} OPTIONAL {{ ?a :is ?d FILTER EXISTS {{ ?c :ok ?d }} }}"
    );
    for group in [one, &two, &exists] {
        for key in ["?a", "(MIN(?a) AS ?b)"] {
            let query = format!("SELECT {key} {{ VALUES ?a {{ :f }} {group} }} GROUP BY ?a");
            assert_eq!(
                world.answer(&query, None),
                (Ok("f".to_owned()), 0),
                "{query}"
            );
        }
    }
}

/// Spec: as above, and SPARQL 1.1 §18.5 (Filter): a FILTER around a subquery with a search chooses among the rows it finds.
/// Under DISTINCT too it is asked before the call: where no row passes, the endpoint isn't.
#[test]
fn a_filter_around_a_subquery_with_a_search_is_asked_before_its_call_under_distinct() {
    let world = World::new(UP, None, 20);
    let group = format!("?a :emb ?v ; :ep ?ep . SERVICE ?ep {{ ?a :q ?c }} {SEARCH}");
    for (item, answer, requests) in [("none", "", 0), ("n", "n on", 1), ("f", "", 1)] {
        for query in [
            format!(
                "SELECT DISTINCT ?a ?c {{ {{ SELECT * {{ {group} }} }} FILTER(?a = :{item}) }}"
            ),
            format!(
                "SELECT ?a ?c {{ {{ SELECT * {{ {group} }} }} FILTER(?a = :{item}) }} GROUP BY ?a ?c"
            ),
        ] {
            assert_eq!(
                world.answer(&query, None),
                (Ok(answer.to_owned()), requests),
                "{query}"
            );
        }
    }
}

/// Spec: docs/ops/http-api.md, vector search: the `k` nearest of the vectors joined to it are found, so in a group with no
/// more than `k` different vectors each is found, and a FILTER around the group leaves the same rows if it is asked before the search. Then only
/// the rows that pass are sent to an endpoint, and one that is down for another row fails nothing. A rank is among all the
/// group's rows, so there it isn't asked before; nor in a larger group, or where a call brings what the search looks for.
#[test]
fn an_endpoint_is_sent_the_rows_that_pass_where_a_search_finds_all_of_its_group() {
    let search = |k: usize, more: &str| {
        format!("SERVICE nrv:search {{ ?v nrv:near \"[1.0, 0.0]\"^^nrv:vector ; nrv:k {k}{more} }}")
    };
    let (rows, call) = ("?a :emb ?v ; :ep ?ep .", "SERVICE ?ep { ?a :q ?c }");
    let asked = |more, group: String, filter: &str| {
        let query = format!("SELECT ?a ?c {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}");
        World::new(UP, Some(DOWN), more).answer(&query, None)
    };
    let found = |rows: &str, requests: usize| (Ok(rows.to_owned()), requests);
    // Three rows, but `:n` and `:m` have one vector: two nodes.
    let (all, one) = (search(2, ""), search(1, ""));
    for group in [
        format!("{rows} {call} {all}"),
        format!("{rows} {call} {}", search(100, "")),
        format!("{rows} {call} {all} {}", search(5, "")),
        format!("{rows} {call} OPTIONAL {{ {all} }}"),
        format!(
            "{rows} {call} OPTIONAL {{ {all} }} OPTIONAL {{ {} }}",
            search(5, " ; nrv:score ?s")
        ),
        format!("{rows} OPTIONAL {{ {all} }} {call}"),
    ] {
        assert_eq!(
            asked(0, group.clone(), "?a = :n"),
            found("n on", 1),
            "{group}"
        );
        assert_eq!(
            asked(0, group.clone(), "?a != :m"),
            found("f of, n on", 1),
            "{group}"
        );
    }
    let twice = format!("{rows} {{ ?a :is ?i }} UNION {{ ?a :is ?i }} {call} {all}");
    assert_eq!(
        asked(0, twice, "?a = :n"),
        found("n on, n on", 1),
        "two rows a node"
    );
    // Each of these asks for `:m` as well, whose endpoint is down.
    for (more, group) in [
        (0, format!("{rows} {call} {one}")),
        (1, format!("{rows} {call} {all}")),
        (0, format!("{rows} {call} {all} {one}")),
        (0, format!("{rows} {call} OPTIONAL {{ {one} }}")),
        (
            0,
            format!("{rows} {call} OPTIONAL {{ {all} }} OPTIONAL {{ {one} }}"),
        ),
        (0, format!("{rows} {call} {}", search(3, " ; nrv:rank ?r"))),
        (
            0,
            format!(
                "{rows} {call} OPTIONAL {{ {} }}",
                search(3, " ; nrv:rank ?r")
            ),
        ),
        (
            0,
            format!("{rows} {call} SERVICE nrv:search {{ ?v nrv:near ?c ; nrv:k 3 }}"),
        ),
    ] {
        let (answer, _) = asked(more, group.clone(), "?a = :n");
        let down = "SERVICE call failed: the endpoint is down";
        assert_eq!(answer, Err(down.to_owned()), "{group}");
    }
    let ranked = format!("{rows} {} BIND(?r AS ?c)", search(3, " ; nrv:rank ?r"));
    let first = "\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>";
    let second = first.replace("\"1", "\"2");
    assert_eq!(
        asked(0, ranked, "?a = :f"),
        found(&format!("f {second}"), 0)
    );
}

/// Spec: docs/ops/http-api.md, vector search: a search runs for each query vector the rows give, and a row that leaves
/// it open joins every hit. So a row the FILTER drops may bring the query vector of one it keeps. As written, a
/// FILTER is asked of the group's rows, so that evaluation says what is right.
#[test]
fn a_row_keeps_the_query_vector_that_a_dropped_row_brings() {
    let world = World::new(UP, Some(UP), 0);
    let near = "\"[1.0, 0.0]\"^^nrv:vector";
    let search =
        |k: usize| format!("SERVICE nrv:search {{ ?v nrv:near ?q ; nrv:k {k} ; nrv:exact true }}");
    let row = "n \"[1.0, 0.0]\"^^<urn:nrese:vector:vector>";
    let given = format!("?a :emb ?v OPTIONAL {{ VALUES (?a ?q) {{ (:f {near}) }} }}");
    let one_node = format!(
        "VALUES (?a ?q) {{ (:n UNDEF) (:m {near}) }} ?a :emb ?v . {}",
        search(1)
    );
    let arm = format!(
        "{{ ?a :emb ?v ; :is ?i }} UNION {{ ?a :emb ?v VALUES (?a ?q) {{ (:f {near}) }} }}"
    );
    let as_written = || QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    for group in [
        format!("{given} {}", search(10)),
        format!("{given} OPTIONAL {{ {} }}", search(10)),
        one_node,
        format!("{arm} {}", search(10)),
    ] {
        let query = format!("SELECT ?a ?q {{ {{ SELECT * {{ {group} }} }} FILTER(?a = :n) }}");
        for options in [QueryOptions::default(), as_written()] {
            let (rows, _) = world.answer_by(&query, options);
            assert_eq!(rows, Ok(row.to_owned()), "{group}");
        }
    }
    // The node is the query vector too: a hit of each row's, as many as there are.
    let query = "SELECT ?a { { SELECT * { VALUES ?a { :n :f } ?a :emb ?v
        SERVICE nrv:search { ?v nrv:near ?v ; nrv:k 2 } } } FILTER(?a = :n) }";
    let written = world.answer_by(query, as_written());
    assert_eq!(world.answer(query, None), written);
}

/// Spec: `QueryOptions::as_written`: no FILTER is moved, so an OPTIONAL's call is made for each row on its left. `:m`
/// has an endpoint that is down.
#[test]
fn as_written_an_optional_call_is_made_for_rows_that_do_not_pass() {
    let world = World::new(UP, Some(DOWN), 0);
    let query = "SELECT ?a ?c { ?a :emb ?v ; :ep ?ep OPTIONAL { SERVICE ?ep { ?a :q ?c } } FILTER(?a = :n) }";
    assert_eq!(world.answer(query, None), (Ok("n on".to_owned()), 1));
    let options = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    let down = "SERVICE call failed: the endpoint is down";
    assert_eq!(world.answer_by(query, options).0, Err(down.to_owned()));
}

/// Spec: docs/ops/http-api.md, `budgets.query_memory`: what a query holds is charged to it. The call leaves only `:f`, which
/// doesn't pass, so no room is taken for the 10,000 hits the search may give.
#[test]
fn a_search_after_a_call_that_leaves_no_passing_row_takes_no_room() {
    let world = World::new(UP, None, 0);
    let search = "SERVICE nrv:search { ?v nrv:near \"[1.0, 0.0]\"^^nrv:vector ; nrv:k 10000 }";
    let group = format!("?a :is ?i . SERVICE <{UP}> {{ ?a :q :of }} {search}");
    let query = format!("SELECT ?a {{ {{ SELECT * {{ {group} }} }} FILTER(?a = :n) }}");
    let memory = nrese_exec::Envelope::new(None, None);
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: memory.clone(),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    assert_eq!(world.answer_by(&query, options), (Ok(String::new()), 1));
    assert!(memory.peak() < 100_000, "{} bytes", memory.peak());
}

/// Spec: docs/ops/http-api.md, `budgets.query_memory`: what a query holds is charged to it. A question asked ahead only
/// saves time, so a query that never reads a long text isn't refused for it: the group is empty by its first VALUES.
#[test]
fn a_small_part_too_long_to_read_refuses_nothing() {
    let world = World::new(UP, None, 0);
    let nested = "GRAPH :g { SERVICE nrv:search { ?w nrv:near \"[1.0, 0.0]\"^^nrv:vector } }";
    let long = "x".repeat(80 << 10);
    let group = format!("VALUES ?z {{ }} VALUES ?a {{ \"{long}\" }} {nested} {SEARCH}");
    let query = format!("SELECT ?a {{ {{ SELECT * {{ {group} }} }} FILTER(isLiteral(?a)) }}");
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: nrese_exec::Envelope::new(Some(128 << 10), None),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    assert_eq!(world.answer_by(&query, options), (Ok(String::new()), 0));
}

/// Spec: docs/ops/http-api.md, `explain=true`, `rows`. A small count of one pattern says nothing of the rows of its group: `?i :named :one`
/// has two, the group one for each of the 400 items. Where a VALUES gives the items, no other is read; nor where the kind that
/// passes has none. Where nothing says so before the items are read, the answer is empty.
#[test]
fn a_group_with_one_small_pattern_starts_from_its_values() {
    let world = World::new(UP, None, 400);
    let star = "?i :named :one . ?a :is ?i ; :emb ?v ; :ep ?ep .";
    let call = "SERVICE ?ep { ?a :q ?c }";
    for (group, filter, answer) in [
        (format!("{star} {call} {SEARCH}"), "?a = :none", ""),
        (format!("{star} {SEARCH}"), "?a = :none", ""),
        (
            format!("VALUES ?a {{ :n :f :i1 }} {star} {call} {SEARCH}"),
            "?a = :none",
            "",
        ),
        (
            format!("VALUES ?a {{ :n :f :i1 }} {star} {call} {SEARCH}"),
            "?a = :n",
            "n",
        ),
        (
            format!("VALUES ?a {{ :n :f :i1 }} {star} {SEARCH}"),
            "isIRI(?ep)",
            "n",
        ),
        (format!("{star} {call} {SEARCH}"), "?i = :empty", ""),
        (format!("{star} {SEARCH}"), "?i = :empty", ""),
        (
            format!("VALUES ?i {{ :item :empty }} {star} {SEARCH}"),
            "?i = :empty",
            "",
        ),
    ] {
        let query = format!("SELECT ?a {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}");
        assert_eq!(
            world.answer(&query, None).0,
            Ok(answer.to_owned()),
            "{group}"
        );
        let query = SparqlParser::new()
            .parse_query(&format!("{PREFIXES}{query}"))
            .unwrap();
        let options = QueryOptions {
            services: Some(Services(world.far.clone())),
            ..QueryOptions::default()
        };
        let ran = explain_query(&world.local.snapshot(), &query, &options).unwrap();
        let most = ran.steps.iter().max_by_key(|step| step.rows).unwrap();
        let few = most.rows <= 11 || !group.starts_with("VALUES") && filter == "?a = :none";
        assert!(few, "{group}: {} {}", most.operator, most.rows);
    }
}

/// Spec: as above, for a kind that itself has 10,100 vectors: where the one that passes has none, they aren't read to ask.
#[test]
fn a_thing_with_many_values_of_its_own_is_not_read_to_ask_a_filter() {
    let world = World::new(UP, None, 0);
    let mut tx = world.local.transaction();
    for i in 0..10_100 {
        let datatype = Datatype::new(NamedNode::new_unchecked(DATATYPE)).unwrap();
        let part = Literal::new_typed_literal(lexical(&[1.0, i as f32]), datatype);
        tx.insert(Quad::new(ex("item"), ex("part"), part, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let group = format!("?i :named :one ; :part ?v . {SEARCH}");
    let query =
        format!("{PREFIXES}SELECT ?i {{ {{ SELECT * {{ {group} }} }} FILTER(?i = :empty) }}");
    let query = SparqlParser::new().parse_query(&query).unwrap();
    let ran = explain_query(&world.local.snapshot(), &query, &QueryOptions::default()).unwrap();
    assert_eq!(ran.rows, 0);
    let most = ran.steps.iter().max_by_key(|step| step.rows).unwrap();
    assert!(most.rows <= 11, "{} {}", most.operator, most.rows);
}

/// Spec: SPARQL 1.1 §18.5: as for the places above, where another part stands between the call and an
/// OPTIONAL that is a search.
#[test]
fn an_endpoint_is_not_asked_past_another_part_before_an_optional_search() {
    let group = "?a :emb ?v ; :ep ?ep . SERVICE ?ep { ?a :q ?c }";
    for more in SIZES {
        let world = World::new(DOWN, None, more);
        for left in [
            format!("{group} OPTIONAL {{ ?a :is ?k }}"),
            format!("{group} BIND(1 AS ?one)"),
            format!("{group} MINUS {{ ?a :no ?k }}"),
            format!("{{ SELECT ?a ?v ?c {{ {group} }} }}"),
            format!("{{ SELECT DISTINCT ?a ?v ?c {{ {group} }} }}"),
            format!("{{ {group} }} UNION {{ ?a :emb ?v ; :no ?c }}"),
        ] {
            let query = format!(
                "SELECT ?a ?c {{ {{ SELECT * {{ {left} OPTIONAL {{ {SEARCH} }} }} }} FILTER(?a = :none) }}"
            );
            assert_eq!(
                world.answer(&query, None),
                (Ok(String::new()), 0),
                "{more}: {query}"
            );
        }
    }
}

/// `SELECT ?x ?o` of the rows of all items joined to `call` and then to the `k` nearest, under `filter`. The kind has one name,
/// so the group starts there, and no search goes first.
fn beside_a_call(call: &str, k: usize, filter: &str) -> String {
    let near =
        format!("SERVICE nrv:search {{ ?v nrv:near \"[1.0, 0.0]\"^^<{DATATYPE}> ; nrv:k {k} }}");
    format!(
        "SELECT ?x ?o {{ {{ SELECT * {{ VALUES ?kind {{ :item }} ?x :is ?kind ; :emb ?v . {call} {near} }} }} FILTER({filter}) }}"
    )
}

/// An endpoint that refuses an answer of more rows than `most`; the rows it has given.
struct Short {
    far: Arc<Endpoints>,
    most: usize,
    given: Mutex<usize>,
}

impl ServiceClient for Short {
    fn select(
        &self,
        endpoint: &str,
        query: &str,
        call: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        let answer = self.far.select(endpoint, query, call)?;
        if answer.rows.len() > self.most {
            return Err(QueryEvaluationError::Service(
                "more rows than allowed".into(),
            ));
        }
        *self.given.lock().unwrap() += answer.rows.len();
        Ok(answer)
    }
}

impl Short {
    /// The rows of `query` in `world`, as [`World::answer`] tells them, by an endpoint that gives `most` rows a request at most; and
    /// all rows it gave.
    fn answer(world: &World, most: usize, query: &str) -> (Result<String, String>, usize) {
        let far = Arc::new(Short {
            far: Arc::clone(&world.far),
            most,
            given: Mutex::default(),
        });
        let options = QueryOptions {
            services: Some(Services(far.clone())),
            ..QueryOptions::default()
        };
        let query = SparqlParser::new()
            .parse_query(&format!("{PREFIXES}{query}"))
            .unwrap();
        let snapshot = world.local.snapshot();
        let rows = evaluate_query(&snapshot, &query, &options).and_then(|found| {
            let QueryResults::Solutions(found) = found else {
                panic!("a SELECT")
            };
            let local = |t: Option<&Term>| {
                t.map_or("-".to_owned(), |t| {
                    t.to_string()
                        .rsplit('/')
                        .next()
                        .unwrap()
                        .trim_end_matches('>')
                        .to_owned()
                })
            };
            let rows: Result<Vec<_>, _> = found
                .map(|row| {
                    row.map(|row| format!("{} {}", local(row.get("x")), local(row.get("o"))))
                })
                .collect();
            rows.map(|mut rows| {
                rows.sort();
                rows.join(", ")
            })
        });
        let given = *far.given.lock().unwrap();
        (rows.map_err(|error| error.to_string()), given)
    }
}

/// Spec: docs/ops/config-reference.md, `federation.max_rows` and the values a call before a vector search is sent: the endpoint
/// is asked about the nearest rows, so a group of more rows than it may answer with, and more than are sent as values, is answered.
#[test]
fn a_call_before_a_search_asks_about_the_nearest_rows_of_a_large_group() {
    let world = World::new(UP, None, 20_100);
    for silent in ["", "SILENT "] {
        let call = format!("SERVICE {silent}<{UP}> {{ ?x :q ?o }}");
        let (rows, given) = Short::answer(&world, 1_000, &beside_a_call(&call, 1, "?x = :n"));
        assert_eq!(rows, Ok("n on".into()), "{silent}");
        assert!(given <= 201, "{silent}: {given}");
    }
}

/// Spec: SPARQL 1.1 Federated Query §4 and the module documentation of the vector search: the search ranks the nodes the call
/// leaves. So a row that passes is there only while fewer than `k` nearer nodes are known, and a failed `SILENT` call leaves every node.
#[test]
fn a_call_before_a_search_leaves_the_nearest_nodes_that_the_endpoint_knows() {
    let world = World::new(UP, None, 1_300);
    let knows = |items: &str| format!("SERVICE <{UP}> {{ ?x :q ?o FILTER(?x IN ({items})) }}");
    let (some, silent) = (
        knows(":i5, :i700, :i900"),
        format!("SERVICE SILENT <{DOWN}> {{ ?x :q ?o }}"),
    );
    for (call, k, filter, rows, requests) in [
        (&some, 1, "?x = :i5", "i5 oi5", 2),
        (&some, 1, "?x = :i700", "", 2),
        (&some, 2, "?x = :i700", "i700 oi700", 5),
        (&some, 2, "?x != :i5", "i700 oi700", 4),
        // Known, and three nodes are asked for: nothing is sent past it.
        (&some, 3, "?x = :i5", "i5 oi5", 2),
        // The endpoint knows no row that passes.
        (&some, 3, "?x = :i6", "", 1),
        (&silent, 1, "?x = :n", "n -", 1),
        (&silent, 1, "?x = :f", "", 1),
    ] {
        let query = beside_a_call(call, k, filter);
        assert_eq!(
            world.answer(&query, None),
            (Ok(rows.into()), requests),
            "{query}"
        );
    }
}

/// Spec: as above. 20,001 items more have the vector of `:n`, which alone of them the endpoint knows: a node is known by any of its
/// rows, and each row has its own values, over as many requests as they need.
#[test]
fn a_node_of_very_many_rows_is_asked_about_in_several_requests() {
    let world = World::new(UP, None, 1_100);
    let mut tx = world.local.transaction();
    for i in 0..20_001 {
        let vector = Literal::new_typed_literal(
            lexical(&[1.0, 0.0]),
            Datatype::new(NamedNode::new_unchecked(DATATYPE)).unwrap(),
        );
        for (p, o) in [("emb", Term::from(vector)), ("is", ex("item").into())] {
            tx.insert(
                Quad::new(ex(&format!("same{i}")), ex(p), o, GraphName::DefaultGraph).as_ref(),
            );
        }
    }
    tx.commit().unwrap();
    for (filter, rows) in [
        ("?x = :n", "n on"),
        ("?x != :none", "n on"),
        ("?x = :same7", ""),
    ] {
        for silent in ["", "SILENT "] {
            let query = beside_a_call(&format!("SERVICE {silent}<{UP}> {{ ?x :q ?o }}"), 1, filter);
            assert_eq!(
                Short::answer(&world, 1_000, &query).0,
                Ok(rows.into()),
                "{query}"
            );
        }
    }
}

/// Spec: SPARQL 1.1 §18.5, the FILTER around both searches: an OPTIONAL one after them ranks each row they leave, those
/// that don't pass too. The endpoint knows `:i5` and `:i700`, and of the two `:i700` is nearest to the last vector.
#[test]
fn an_optional_search_ranks_every_row_that_a_call_before_a_search_leaves() {
    let world = World::new(UP, None, 1_300);
    let call = format!("SERVICE <{UP}> {{ ?x :q ?o FILTER(?x IN (:i5, :i700)) }}");
    let near = |vector: &str, k: usize, score: &str| {
        format!(
            "SERVICE nrv:search {{ ?v nrv:near \"{vector}\"^^nrv:vector ; nrv:k {k} ; nrv:score {score} }}"
        )
    };
    let (nearest, last) = (near("[1.0, 0.0]", 2, "?s"), near("[0.0, 1.0]", 1, "?t"));
    for (item, ranked) in [("i5", false), ("i700", true)] {
        let query = format!(
            "SELECT ?x ?o (BOUND(?t) AS ?ranked) {{ {{ SELECT * {{ VALUES ?kind {{ :item }} ?x :is ?kind ; :emb ?v . {call} {nearest} \
             OPTIONAL {{ {last} }} }} }} FILTER(?x = :{item}) }}"
        );
        let rows = format!("{item} o{item} {}", Literal::from(ranked));
        assert_eq!(world.answer(&query, None).0, Ok(rows), "{query}");
    }
}

/// Spec: docs/ops/http-api.md, `budgets.query_memory`: a query that needs more than it is refused. Of two kinds `:item` has
/// 1,000 parts and 1,000 tags, a million rows together; `:empty`, which passes, has none, so its answer needs no room.
#[test]
fn a_group_too_large_to_hold_is_asked_whether_a_row_passes() {
    let world = World::new(UP, None, 0);
    let mut tx = world.local.transaction();
    for i in 0..1_000 {
        let datatype = Datatype::new(NamedNode::new_unchecked(DATATYPE)).unwrap();
        let part = Literal::new_typed_literal(lexical(&[1.0, i as f32]), datatype);
        tx.insert(Quad::new(ex("item"), ex("part"), part, GraphName::DefaultGraph).as_ref());
        let tag = ex(&format!("t{i}"));
        tx.insert(Quad::new(ex("item"), ex("tag"), tag, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let group = format!("?i :named :one ; :part ?v ; :tag ?t . {SEARCH}");
    for (filter, answers) in [
        ("?i = :empty", true),
        ("?i != :item", true),
        ("?i = :item", false),
    ] {
        let query = format!("SELECT ?i {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}");
        let options = QueryOptions {
            resources: nrese_sparql::Resources {
                memory: nrese_exec::Envelope::new(Some(4 << 20), None),
                ..Default::default()
            },
            ..QueryOptions::default()
        };
        let (answer, _) = world.answer_by(&query, options);
        match answers {
            true => assert_eq!(answer, Ok(String::new()), "{filter}"),
            false => assert!(answer.unwrap_err().contains("memory"), "{filter}"),
        }
    }
}

/// Spec: docs/ops/config-reference.md, `federation`: a `SERVICE` joined to a pattern is sent its values, 200 a request. A name that the
/// block may leave open joins each of them, and vectors make a long request: the 1,302 rows go as they stand, not the nearest first.
#[test]
fn a_call_that_shares_an_open_name_or_the_vector_is_sent_every_value() {
    let world = World::new(UP, None, 1_300);
    for block in [
        format!("?x :q ?o VALUES ?v {{ \"[1.0, 0.0]\"^^<{DATATYPE}> }}"),
        ":n :q ?o OPTIONAL { :n :none ?x }".to_owned(),
    ] {
        let query = beside_a_call(&format!("SERVICE <{UP}> {{ {block} }}"), 1, "?x = :n");
        assert_eq!(
            world.answer(&query, None),
            (Ok("n on".into()), 7),
            "{query}"
        );
    }
}

/// Spec: docs/ops/http-api.md, `budgets.query_memory`: a query is refused if it needs more than it. Ranking the group first only saves
/// requests, so where that has no room the query is answered without.
#[test]
fn a_group_that_has_no_room_to_be_ranked_is_answered() {
    let world = World::new(UP, None, 5_000);
    let call = format!("SERVICE <{UP}> {{ ?x :q ?o FILTER(?x IN (:n, :f)) }}");
    let query = beside_a_call(&call, 2, "?x != :none");
    let within = |limit: Option<usize>| {
        let memory = nrese_exec::Envelope::new(limit, None);
        let resources = nrese_sparql::Resources {
            memory: memory.clone(),
            ..Default::default()
        };
        let (rows, requests) = world.answer_by(
            &query,
            QueryOptions {
                resources,
                ..QueryOptions::default()
            },
        );
        assert_eq!(rows, Ok("f of, n on".into()), "{limit:?}");
        (memory.peak(), requests)
    };
    let (peak, nearest) = within(None);
    let (_, every) = within(Some(peak - 40_000));
    assert!(nearest < every, "{nearest} and {every} requests");
}

/// Spec: the vector search's documentation: the `k` nearest are found. The endpoint knows `:n`, whose vectors are the nearest and one far
/// away, and `:i250`, which lies between them and goes out after both: the two nearest known are the first and that one.
#[test]
fn a_far_vector_of_a_thing_known_early_does_not_take_a_nearer_one_s_place() {
    let world = World::new(UP, None, 1_300);
    let mut tx = world.local.transaction();
    let datatype = Datatype::new(NamedNode::new_unchecked(DATATYPE)).unwrap();
    let vector = Literal::new_typed_literal(lexical(&[0.1, 600.5]), datatype);
    tx.insert(Quad::new(ex("n"), ex("emb"), vector, GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    let call = format!("SERVICE <{UP}> {{ ?x :q ?o FILTER(?x IN (:n, :i250)) }}");
    for (k, rows) in [
        (1, "n on"),
        (2, "i250 oi250, n on"),
        (3, "i250 oi250, n on, n on"),
    ] {
        let query = beside_a_call(&call, k, "?x != :none");
        assert_eq!(world.answer(&query, None).0, Ok(rows.into()), "{query}");
    }
}

/// Spec: SPARQL 1.1 Federated Query §4: the block is evaluated once for the group, so what it says of a thing is one, whichever of the
/// thing's vectors are found. 201 things have three vectors each, and each is linked to a blank node of its own at the endpoint.
#[test]
fn a_thing_with_several_vectors_is_asked_about_once() {
    let world = World::new(UP, None, 199);
    let (mut local, mut far) = (world.local.transaction(), world.far.data.transaction());
    let items = ["n".to_owned(), "f".to_owned()]
        .into_iter()
        .chain((0..199).map(|i| format!("i{i}")));
    for (n, item) in items.enumerate() {
        for part in 1..3 {
            let datatype = Datatype::new(NamedNode::new_unchecked(DATATYPE)).unwrap();
            let vector =
                Literal::new_typed_literal(lexical(&[0.1, (300 * part + n) as f32]), datatype);
            local.insert(Quad::new(ex(&item), ex("emb"), vector, GraphName::DefaultGraph).as_ref());
        }
        let node = nrese_rdf::BlankNode::new_unchecked(format!("b{n}"));
        far.insert(Quad::new(ex(&item), ex("link"), node, GraphName::DefaultGraph).as_ref());
    }
    local.commit().unwrap();
    far.commit().unwrap();
    let near = |k: usize| {
        format!("SERVICE nrv:search {{ ?v nrv:near \"[1.0, 0.0]\"^^<{DATATYPE}> ; nrv:k {k} }}")
    };
    let call = format!("SERVICE <{UP}> {{ ?x :link ?o }}");
    // The second group has each row twice.
    for (kinds, copies) in [(":item", 1), (":item :item", 2)] {
        for (k, filter) in [
            (603, "?x != :none"),
            (300, "?x != :none"),
            (603, "?x = :i7"),
        ] {
            let group = format!(
                "VALUES ?kind {{ {kinds} }} ?x :is ?kind ; :emb ?v . {call} {}",
                near(k)
            );
            let counted = |what: &str| {
                let query = format!(
                    "SELECT (COUNT({what}) AS ?n) {{ {{ SELECT * {{ {group} }} }} FILTER({filter}) }}"
                );
                let (answer, requests) = world.answer(&query, None);
                (
                    answer
                        .unwrap()
                        .split('"')
                        .nth(1)
                        .unwrap()
                        .parse::<usize>()
                        .unwrap(),
                    requests,
                )
            };
            let (rows, things) = if filter == "?x = :i7" {
                (3, 1)
            } else {
                (k, 201)
            };
            assert_eq!(counted("*").0, rows * copies, "{kinds} {k} {filter}");
            assert_eq!(
                (counted("DISTINCT ?x").0, counted("DISTINCT ?o").0),
                (things, things),
                "{kinds} {k} {filter}"
            );
        }
    }
}

/// Spec: docs/ops/http-api.md, vector search, `nrv:near`: the query vector may be a variable the rest of the query binds. SPARQL
/// 1.1 §18.5, §11.2: under DISTINCT and in a grouping the rows are those of the query without it.
#[test]
fn a_query_vector_from_outside_the_search_is_found_under_distinct_and_in_a_grouping() {
    let world = World::new(UP, None, 20);
    let vector = |text: &str| format!("\"{text}\"^^<{DATATYPE}>");
    let (near, far) = (vector("[1.0, 0.0]"), vector("[0.0, 1.0]"));
    let search = "SERVICE nrv:search { ?v nrv:near ?q ; nrv:k 1 }";
    for (group, rows) in [
        (format!("VALUES ?q {{ {near} }} ?x :emb ?v . {search}"), "n"),
        (format!("?x :emb ?v . {search} VALUES ?q {{ {near} }}"), "n"),
        (
            format!("VALUES ?q {{ {near} {far} }} ?x :emb ?v . {search}"),
            "i19, n",
        ),
        (format!("BIND({near} AS ?q) ?x :emb ?v . {search}"), "n"),
        (
            format!("{{ SELECT ?q {{ VALUES ?q {{ {near} }} }} }} ?x :emb ?v . {search}"),
            "n",
        ),
        (
            format!("VALUES ?q {{ {near} }} {{ ?x :emb ?v . {search} }}"),
            "n",
        ),
        (
            format!("?x :is :item ; :emb ?w . :n :emb ?q . ?x :emb ?v . {search}"),
            "n",
        ),
        (
            format!("{{ VALUES ?q {{ {near} }} ?x :emb ?v . {search} }} UNION {{ ?x :no ?q }}"),
            "n",
        ),
    ] {
        for query in [
            format!("SELECT ?x {{ {group} }}"),
            format!("SELECT DISTINCT ?x {{ {group} }}"),
            format!("SELECT DISTINCT ?x {{ {group} FILTER(?x != :none) }}"),
            format!("SELECT ?x {{ {group} }} GROUP BY ?x"),
            format!("SELECT ?x {{ {group} }} GROUP BY ?x HAVING (COUNT(DISTINCT ?v) = 1)"),
        ] {
            let (answer, _) = world.answer(&query, None);
            assert_eq!(answer, Ok(rows.to_owned()), "{query}");
        }
    }
}
