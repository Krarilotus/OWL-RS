//! Every way a query names a term of an `owl:sameAs` class, in every equality answer mode,
//! optimised and as written, against the reference evaluator: strict answers (late and
//! early expansion) against it over the expanded closure; canonical answers against it
//! over a quotient built here by hand, sharing no code with the engine: the fixture's
//! statements written with the representative in a store without equality, the query with
//! its constants written so too. Bags compared exactly. Canonical answers refuse what they
//! can't answer (research-designs §1, "Canonical answers").

use std::sync::Arc;

use nrese_engine::{EncodedTriple, Engine, EngineConfig, Snapshot};
use nrese_rdf::{GraphName, NamedNode, Quad, Term};
use nrese_sparql::{
    QueryEvaluationError, QueryOptions, QueryResults, ServiceCall, ServiceClient, ServiceResults,
    Services, evaluate_query,
};
use nrese_sparql_syntax::SparqlParser;

const EX: &str = "http://example.com/";

#[test]
fn asserted_optional_distinct_does_not_join_same_as_identities() {
    // Spec: SPARQL 1.1 left join and COUNT(DISTINCT), on asserted statements only:
    // a is a Person, b has d, and a sameAs b -> (a, 0), irrespective of optimisation.
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    for quad in [
        Quad::new(
            ex("a"),
            rdf_type.clone(),
            ex("Person"),
            GraphName::DefaultGraph,
        ),
        Quad::new(ex("b"), ex("doc"), ex("d"), GraphName::DefaultGraph),
        Quad::new(ex("a"), same_as.clone(), ex("b"), GraphName::DefaultGraph),
    ] {
        tx.insert(quad.as_ref());
    }
    // Replicated materialisation, not compact equality: the asserted model still sees
    // only the three statements above, while the materialised model is equality closed.
    for quad in [
        Quad::new(ex("b"), rdf_type, ex("Person"), GraphName::DefaultGraph),
        Quad::new(ex("a"), ex("doc"), ex("d"), GraphName::DefaultGraph),
        Quad::new(ex("b"), same_as.clone(), ex("a"), GraphName::DefaultGraph),
        Quad::new(ex("a"), same_as.clone(), ex("a"), GraphName::DefaultGraph),
        Quad::new(ex("b"), same_as, ex("b"), GraphName::DefaultGraph),
    ] {
        let subject = tx.intern(quad.subject.as_ref().into());
        let predicate = tx.intern(quad.predicate.as_ref().into());
        let object = tx.intern(quad.object.as_ref());
        tx.insert_inferred(EncodedTriple::new(subject, predicate, object));
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let query = SparqlParser::new()
        .parse_query(
            "PREFIX ex: <http://example.com/> SELECT ?p (COUNT(DISTINCT ?d) AS ?n)
            WHERE { ?p a ex:Person OPTIONAL { ?p ex:doc ?d } } GROUP BY ?p",
        )
        .unwrap();
    for as_written in [false, true] {
        let options = QueryOptions {
            read_model: nrese_engine::ReadModel::Asserted,
            equality_closed: true,
            as_written,
            ..QueryOptions::default()
        };
        let QueryResults::Solutions(rows) = evaluate_query(&snapshot, &query, &options).unwrap()
        else {
            panic!("SELECT")
        };
        let rows: Vec<_> = rows
            .map(|row| {
                let row = row.unwrap();
                (row.get("p").cloned(), row.get("n").cloned())
            })
            .collect();
        assert_eq!(
            rows,
            [(
                Some(ex("a").into()),
                Some(nrese_rdf::Literal::from(0).into())
            )],
            "as_written={as_written}"
        );
    }
}

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

/// The fixtures: [`PLAIN`], [`NAMED`] (named graphs turn late expansion off, so the late
/// mode is exercised without them), [`QUOTED`] and [`ALIASED`].
const PLAIN: usize = 0;
/// Also `Alias ex:in ex:z` in the graphs `ex:g` and `ex:Alias`.
const NAMED: usize = 1;
/// Also `ex:meta ex:quoted <<( Rep ex:p ex:o )>>`: a triple term over representatives.
const QUOTED: usize = 2;
/// Also `ex:meta ex:quoted <<( Alias ex:p ex:o )>>`: a triple term naming an alias.
const ALIASED: usize = 3;

/// `Rep ex:p ex:o`, `ex:s ex:q Rep`, and what `fixture` adds.
fn statements(fixture: usize) -> Vec<Quad> {
    let mut quads = vec![
        Quad::new(ex("Rep"), ex("p"), ex("o"), GraphName::DefaultGraph),
        Quad::new(ex("s"), ex("q"), ex("Rep"), GraphName::DefaultGraph),
    ];
    match fixture {
        NAMED => {
            quads.push(Quad::new(ex("Alias"), ex("in"), ex("z"), ex("g")));
            quads.push(Quad::new(ex("Alias"), ex("in"), ex("z"), ex("Alias")));
        }
        QUOTED | ALIASED => {
            let part = if fixture == QUOTED { "Rep" } else { "Alias" };
            let quoted = nrese_rdf::Triple::new(ex(part), ex("p"), ex("o"));
            let quad = Quad::new(ex("meta"), ex("quoted"), quoted, GraphName::DefaultGraph);
            quads.push(quad);
        }
        _ => {}
    }
    quads
}

/// [`statements`], `Alias owl:sameAs Rep` inferred (the closure over representatives, `Rep`
/// the smaller id).
fn engine(fixture: usize) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let rep = tx.intern(ex("Rep").as_ref().into());
    let alias = tx.intern(ex("Alias").as_ref().into());
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let same_as = tx.intern(same_as.as_ref().into());
    for quad in &statements(fixture) {
        tx.insert(quad.as_ref());
    }
    tx.insert_inferred(EncodedTriple {
        subject: alias,
        predicate: same_as,
        object: rep,
    });
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    engine
}

/// The quotient of [`engine`], by hand: [`statements`] with `Rep` for `Alias` (inside triple
/// terms too), in a store without equality.
fn quotient(fixture: usize) -> Engine {
    fn rep(term: Term) -> Term {
        match term {
            Term::NamedNode(n) if n == ex("Alias") => ex("Rep").into(),
            Term::Triple(t) => {
                let subject: nrese_rdf::NamedOrBlankNode = match rep(t.subject.into()) {
                    Term::NamedNode(n) => n.into(),
                    Term::BlankNode(b) => b.into(),
                    _ => unreachable!(),
                };
                nrese_rdf::Triple::new(subject, t.predicate, rep(t.object)).into()
            }
            other => other,
        }
    }
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in statements(fixture) {
        let Term::NamedNode(subject) = rep(quad.subject.into()) else {
            unreachable!()
        };
        let graph = match quad.graph_name {
            GraphName::NamedNode(g) if g == ex("Alias") => GraphName::NamedNode(ex("Rep")),
            other => other,
        };
        tx.insert(Quad::new(subject, quad.predicate, rep(quad.object), graph).as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// A query of [`quotient`]: `query` with `Rep` for each `Alias` it writes.
fn quotient_query(query: &str) -> String {
    query
        .replace("ex:Alias", "ex:Rep")
        .replace("http://example.com/Alias", "http://example.com/Rep")
}

/// What canonical answers give for a row of the table.
#[derive(Clone, Copy)]
enum Canonical {
    /// The answer over the quotient to the quotient's query ([`quotient_query`]).
    Quotient,
    /// The answer over the quotient to this query (where [`quotient_query`] can't write it).
    Query(&'static str),
    /// The answer as stored: the query's default graph isn't the one the equality covers.
    Stored,
    /// Refused.
    Refused,
}
use Canonical::*;

/// An endpoint holding `Alias ex:r ex:z` and `Rep ex:r ex:z`, which knows no classes.
struct Endpoint(Engine);

impl ServiceClient for Endpoint {
    fn select(
        &self,
        _endpoint: &str,
        query: &str,
        _call: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        let parsed = SparqlParser::new()
            .parse_query(query)
            .map_err(|error| QueryEvaluationError::Service(error.into()))?;
        let snapshot = self.0.snapshot();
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

/// The answer as rows (solutions as sorted `var=term`, or triples), sorted unless
/// `ordered` (the query's ORDER BY decides their order), or the error.
fn answer(
    results: Result<QueryResults<'_>, QueryEvaluationError>,
    ordered: bool,
) -> Result<Vec<String>, String> {
    let mut rows: Vec<String> = match results.map_err(|e| e.to_string())? {
        QueryResults::Solutions(solutions) => solutions
            .map(|solution| {
                let solution = solution.unwrap();
                let mut row: Vec<String> =
                    solution.iter().map(|(v, t)| format!("{v}={t}")).collect();
                row.sort();
                row.join(" ")
            })
            .collect(),
        QueryResults::Boolean(b) => vec![b.to_string()],
        QueryResults::Graph(triples) => triples.map(|t| t.unwrap().to_string()).collect(),
    };
    if !ordered {
        rows.sort();
    }
    Ok(rows.into_iter().map(|r| r.replace(EX, "")).collect())
}

fn representative_of(snapshot: &Snapshot, term: &str) -> Term {
    let classes = snapshot.equality_classes().unwrap();
    let id = snapshot.lookup(ex(term).as_ref().into()).unwrap();
    snapshot.decode(classes.representative(id)).unwrap()
}

#[test]
fn every_way_of_naming_a_term_answers_by_its_class_in_every_mode() {
    // (case, query, the reference's query where it can't evaluate the case's, fixture,
    // canonical answers)
    #[rustfmt::skip]
    let cases: &[(&str, &str, Option<&str>, usize, Canonical)] = &[
        ("inline, probe", "SELECT * { ex:Alias ex:p ex:o }", None, PLAIN, Quotient),
        ("inline, object", "SELECT * { ex:s ex:q ex:Alias }", None, PLAIN, Quotient),
        ("inline, join", "SELECT ?o { ex:Alias ex:p ?o . ex:s ex:q ex:Alias }", None, PLAIN, Quotient),
        ("VALUES, scan", "SELECT ?x { VALUES ?x { ex:Alias } ?x ex:p ex:o }", None, PLAIN, Quotient),
        ("VALUES, join", "SELECT ?x { VALUES ?x { ex:Alias } ?x ex:p ?o . ?s ex:q ?x }", None, PLAIN, Quotient),
        ("=, scan", "SELECT ?x { ?x ex:p ex:o FILTER(?x = ex:Alias) }", None, PLAIN, Quotient),
        ("=, join", "SELECT ?x { ?x ex:p ?o . ?s ex:q ?x FILTER(?x = ex:Alias) }", None, PLAIN, Quotient),
        ("sameTerm", "SELECT ?x { ?x ex:p ex:o FILTER(sameTerm(?x, ex:Alias)) }", None, PLAIN, Quotient),
        ("IN", "SELECT ?y { ex:s ex:q ?y FILTER(?y IN (ex:none, ex:Alias)) }", None, PLAIN, Quotient),
        ("!=", "SELECT ?x { ?x ex:p ex:o FILTER(?x != ex:Alias) }", None, PLAIN, Quotient),
        ("NOT IN", "SELECT ?x { ?x ex:p ex:o FILTER(?x NOT IN (ex:Alias)) }", None, PLAIN, Quotient),
        ("BIND, join", "SELECT ?x { BIND(ex:Alias AS ?x) ?x ex:p ex:o }", None, PLAIN, Quotient),
        ("BIND IRI(), join", "SELECT ?x { BIND(IRI(CONCAT(\"http://example.com/\", \"Alias\")) AS ?x) ?x ex:p ex:o }", None, PLAIN, Query("SELECT ?x { BIND(IRI(CONCAT(\"http://example.com/\", \"Rep\")) AS ?x) ?x ex:p ex:o }")),
        ("= IRI()", "SELECT ?x { ?x ex:p ex:o FILTER(?x = IRI(\"http://example.com/Alias\")) }", None, PLAIN, Quotient),
        ("STR", "SELECT ?s { BIND(STR(ex:Alias) AS ?s) }", None, PLAIN, Quotient),
        ("STR of IRI()", "SELECT ?s { BIND(STR(IRI(\"http://example.com/Alias\")) AS ?s) }", None, PLAIN, Quotient),
        ("STR =", "SELECT * { FILTER(STR(ex:Alias) = \"http://example.com/Rep\") }", None, PLAIN, Quotient),
        ("STRENDS", "SELECT * { FILTER(STRENDS(STR(ex:Alias), \"Rep\")) }", None, PLAIN, Quotient),
        ("subquery", "SELECT ?x { { SELECT ?x { VALUES ?x { ex:Alias } } } ?x ex:p ex:o }", None, PLAIN, Quotient),
        ("OPTIONAL", "SELECT ?x ?o { VALUES ?x { ex:Alias } OPTIONAL { ?x ex:p ?o FILTER(?x = ex:Alias) } }", None, PLAIN, Quotient),
        ("MINUS", "SELECT ?x { ?x ex:p ex:o MINUS { VALUES ?x { ex:Alias } } }", None, PLAIN, Quotient),
        ("EXISTS", "SELECT ?x { ?x ex:p ex:o FILTER EXISTS { ex:s ex:q ?x FILTER(?x = ex:Alias) } }", None, PLAIN, Quotient),
        ("NOT EXISTS", "SELECT ?x { ?x ex:p ex:o FILTER NOT EXISTS { ex:s ex:q ?x FILTER(?x = ex:Alias) } }", None, PLAIN, Quotient),
        ("EXISTS at an alias", "SELECT ?x { VALUES ?x { ex:Alias ex:s ex:none } FILTER EXISTS { ?x ex:p ?o } }", None, PLAIN, Quotient),
        ("EXISTS at a made alias", "SELECT ?x { BIND(IRI(CONCAT(\"http://example.com/\", \"Alias\")) AS ?x) FILTER EXISTS { ?s ex:q ?x } }", None, PLAIN, Query("SELECT ?x { BIND(IRI(CONCAT(\"http://example.com/\", \"Rep\")) AS ?x) FILTER EXISTS { ?s ex:q ?x } }")),
        ("MINUS at an alias", "SELECT ?x { VALUES ?x { ex:Alias ex:s ex:none } MINUS { ?x ex:p ?o } }", None, PLAIN, Quotient),
        ("path, subject", "SELECT ?o { ex:Alias ex:p+ ?o }", None, PLAIN, Quotient),
        ("path, object", "SELECT ?s { ?s ex:q+ ex:Alias }", None, PLAIN, Quotient),
        ("path, zero length", "SELECT ?s { ex:Alias ex:p* ?s }", None, PLAIN, Quotient),
        ("path, two ends", "SELECT * { ex:Alias ex:p+ ex:o }", None, PLAIN, Quotient),
        ("path, two ends, the last", "SELECT * { ex:s ex:q+ ex:Alias }", None, PLAIN, Quotient),
        ("path, a class to itself", "SELECT * { ex:Alias ex:p* ex:Rep }", None, PLAIN, Quotient),
        ("DISTINCT", "SELECT DISTINCT ?x { VALUES ?x { ex:Alias ex:Rep } }", None, PLAIN, Quotient),
        ("COUNT DISTINCT", "SELECT (COUNT(DISTINCT ?x) AS ?n) { VALUES ?x { ex:Alias ex:Rep } }", None, PLAIN, Quotient),
        ("COUNT, bag", "SELECT (COUNT(?x) AS ?n) { VALUES ?x { ex:Alias ex:Rep } }", None, PLAIN, Quotient),
        ("ORDER BY STR", "SELECT ?x { VALUES ?x { ex:Alias ex:Q } } ORDER BY STR(?x)", None, PLAIN, Quotient),
        ("DESCRIBE", "DESCRIBE ex:Alias", None, PLAIN, Quotient),
        ("CONSTRUCT", "CONSTRUCT { ex:Alias ex:out ?x } { ?x ex:p ex:o }", None, PLAIN, Quotient),
        ("CONSTRUCT VALUES", "CONSTRUCT { ?x ex:out ex:Alias } { VALUES ?x { ex:Alias } }", None, PLAIN, Quotient),
        ("SERVICE, joined", "SELECT ?x { ?x ex:p ex:o SERVICE <http://remote.example/sparql> { ?x ex:r ex:z } }",
            Some("SELECT ?x { ?x ex:p ex:o VALUES ?x { ex:Alias ex:Rep } }"), PLAIN, Quotient),
        ("SERVICE, own filter", "SELECT ?x { SERVICE <http://remote.example/sparql> { ?x ex:r ex:z FILTER(?x = ex:Alias) } ?x ex:p ex:o }",
            Some("SELECT ?x { VALUES ?x { ex:Alias } ?x ex:p ex:o }"), PLAIN, Quotient),
        ("GRAPH, inner =", "SELECT ?x { GRAPH ex:g { ?x ex:in ex:z FILTER(?x = ex:Alias) } }", None, NAMED, Quotient),
        ("GRAPH, outer =", "SELECT ?x { GRAPH ex:g { ?x ex:in ex:z } FILTER(?x = ex:Alias) }", None, NAMED, Quotient),
        ("GRAPH, outer !=", "SELECT ?x { GRAPH ex:g { ?x ex:in ex:z } FILTER(?x != ex:Alias) }", None, NAMED, Quotient),
        ("GRAPH, outer STR", "SELECT ?x { GRAPH ex:g { ?x ex:in ex:z } FILTER(STR(?x) = \"http://example.com/Rep\") }", None, NAMED, Quotient),
        ("GRAPH, outer sameTerm", "SELECT ?x { GRAPH ex:g { ?x ex:in ex:z } FILTER(sameTerm(?x, ex:Alias)) }", None, NAMED, Quotient),
        ("GRAPH, outer IRI()", "SELECT ?x { GRAPH ex:g { ?x ex:in ex:z } FILTER(?x = IRI(\"http://example.com/Alias\")) }", None, NAMED, Quotient),
        ("GRAPH, inner constant", "SELECT ?g { GRAPH ?g { ex:Rep ex:in ex:z } }", None, NAMED, Quotient),
        ("GRAPH <g>, inline probe", "SELECT ?z { GRAPH ex:g { ex:Alias ex:in ?z } }", None, NAMED, Quotient),
        ("GRAPH <g>, VALUES", "SELECT ?x ?z { VALUES ?x { ex:Alias } GRAPH ex:g { ?x ex:in ?z } }", None, NAMED, Quotient),
        ("GRAPH <g>, FILTER scan", "SELECT ?x ?z { GRAPH ex:g { ?x ex:in ?z FILTER(?x = ex:Alias) } }", None, NAMED, Quotient),
        ("GRAPH ?g, inline probe", "SELECT ?g ?z { GRAPH ?g { ex:Alias ex:in ?z } }", None, NAMED, Quotient),
        ("GRAPH ?g, VALUES", "SELECT ?g ?x { VALUES ?x { ex:Alias } GRAPH ?g { ?x ex:in ?z } }", None, NAMED, Quotient),
        ("GRAPH ?g, FILTER scan", "SELECT ?g ?x { GRAPH ?g { ?x ex:in ?z FILTER(?x = ex:Alias) } }", None, NAMED, Quotient),
        ("FROM NAMED, inline probe", "SELECT ?g ?z FROM ex:none FROM NAMED ex:g { GRAPH ?g { ex:Alias ex:in ?z } }", None, NAMED, Stored),
        ("FROM NAMED, VALUES", "SELECT ?g ?x FROM ex:none FROM NAMED ex:g { VALUES ?x { ex:Alias } GRAPH ?g { ?x ex:in ?z } }", None, NAMED, Stored),
        ("FROM NAMED, FILTER scan", "SELECT ?g ?x FROM ex:none FROM NAMED ex:g { GRAPH ?g { ?x ex:in ?z FILTER(?x = ex:Alias) } }", None, NAMED, Stored),
        ("GRAPH named in a class", "SELECT ?x { GRAPH ex:Alias { ?x ex:in ex:z } }", None, NAMED, Quotient),
        ("GRAPH, then default", "SELECT ?x { GRAPH ex:g { ?x ex:in ex:z } ?x ex:p ex:o }", None, NAMED, Quotient),
        ("default, then GRAPH", "SELECT ?x { ?x ex:p ex:o GRAPH ex:g { ?x ex:in ex:z } }", None, NAMED, Quotient),
        ("GRAPH in EXISTS", "SELECT ?x { ?x ex:p ex:o FILTER EXISTS { GRAPH ex:g { ?x ex:in ex:z } } }", None, NAMED, Quotient),
        ("GRAPH in MINUS", "SELECT ?x { ?x ex:p ex:o MINUS { GRAPH ex:g { ?x ex:in ex:z } } }", None, NAMED, Quotient),
        ("GRAPH ?g, VALUES", "SELECT ?g { VALUES ?g { ex:Alias } GRAPH ?g { ?x ex:in ex:z } }", None, NAMED, Quotient),
        ("FROM a named graph", "SELECT ?x FROM ex:g { ?x ex:in ex:z }", None, NAMED, Stored),
        ("union default graph", "SELECT ?x { ?x ex:in ?z . ?x ex:p ex:o }", None, NAMED, Quotient),
        ("triple term, value", "SELECT ?t { ex:meta ex:quoted ?t }", None, QUOTED, Quotient),
        ("SUBJECT, join", "SELECT ?x { ex:meta ex:quoted ?t BIND(SUBJECT(?t) AS ?x) ?x ex:p ex:o }", None, QUOTED, Quotient),
        ("triple pattern, open", "SELECT ?s { ex:meta ex:quoted <<( ?s ex:p ex:o )>> }", None, QUOTED, Quotient),
        ("quoted constant", "SELECT * { ex:meta ex:quoted <<( ex:Alias ex:p ex:o )>> }", None, QUOTED, Quotient),
        ("quoted VALUES", "SELECT ?t { VALUES ?t { <<( ex:Alias ex:p ex:o )>> } ex:meta ex:quoted ?t }", None, QUOTED, Quotient),
        ("= TRIPLE()", "SELECT ?t { ex:meta ex:quoted ?t FILTER(?t = TRIPLE(ex:Alias, ex:p, ex:o)) }", None, QUOTED, Quotient),
        ("CONSTRUCT, quoted variable", "CONSTRUCT { ex:m ex:q <<( ?x ex:p ex:o )>> } WHERE { VALUES ?x { ex:Alias } }", None, QUOTED, Quotient),
        ("CONSTRUCT, quoted constant", "CONSTRUCT { ex:m ex:q <<( ex:Alias ex:p ex:o )>> } WHERE { }", None, QUOTED, Quotient),
        ("a stored triple term names an alias", "SELECT ?x { ?x ex:p ex:o }", None, ALIASED, Refused),
    ];
    let remote = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = remote.transaction();
    for s in ["Alias", "Rep"] {
        tx.insert(Quad::new(ex(s), ex("r"), ex("z"), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let services = Services(Arc::new(Endpoint(remote)));
    let engines = [PLAIN, NAMED, QUOTED, ALIASED].map(engine);
    let quotients = [PLAIN, NAMED, QUOTED, ALIASED].map(quotient);
    let parse = |text: &str| {
        SparqlParser::new()
            .parse_query(&format!("PREFIX ex: <{EX}> {text}"))
            .unwrap()
    };
    let modes = [
        ("late", false, false),
        ("early", true, false),
        ("canonical", false, true),
    ];
    let mut wrong = Vec::new();
    for &(case, query, reference_query, fixture, canonical_answer) in cases {
        let snapshot = engines[fixture].snapshot();
        let ordered = query.contains("ORDER BY");
        assert_eq!(representative_of(&snapshot, "Alias"), ex("Rep").into());
        for (mode, early, canonical) in modes {
            // By the estimates, as written, and with index joins forced.
            for (as_written, index_joins) in [(false, None), (true, None), (false, Some(true))] {
                let options = QueryOptions {
                    equality_early_expansion: early,
                    equality_canonical: canonical,
                    as_written,
                    index_joins,
                    union_default_graph: case == "union default graph",
                    services: Some(services.clone()),
                    ..QueryOptions::default()
                };
                let got = answer(evaluate_query(&snapshot, &parse(query), &options), ordered);
                let reference = |snapshot: &Snapshot, text: &str, options: &QueryOptions| {
                    let results =
                        nrese_sparql_reference::evaluate_query(snapshot, &parse(text), options);
                    answer(results, ordered)
                };
                let strict = reference_query.unwrap_or(query);
                let plain = QueryOptions {
                    union_default_graph: options.union_default_graph,
                    ..QueryOptions::default()
                };
                let over_quotient = quotients[fixture].snapshot();
                let expected = match (canonical, canonical_answer) {
                    (false, _) | (true, Stored) => reference(&snapshot, strict, &options),
                    (true, Refused) => Err("refused".to_owned()),
                    (true, Quotient) => reference(&over_quotient, &quotient_query(strict), &plain),
                    (true, Query(text)) => reference(&over_quotient, text, &plain),
                };
                let agrees = match (&got, &expected) {
                    (Err(error), Err(_)) => error.contains("canonical equality answers"),
                    (got, expected) => got == expected,
                };
                if !agrees {
                    wrong.push(format!(
                        "{mode:9} as_written={as_written:5} index_joins={index_joins:?} {case}: {got:?}, expected {expected:?}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The engine's side of the same contract, for its other readers (spatial and text
/// indexes): a canonical snapshot reads every graph over representatives, so a pattern's
/// constant, the graph's name included, names its class in every read, whatever the
/// graph selector or the access path.
#[test]
fn canonical_reads_take_a_constant_by_its_class_in_every_graph() {
    use nrese_engine::{GraphSelector, QuadPattern, ReadModel, TermId};
    let engine = engine(NAMED);
    let snapshot = engine.snapshot().with_canonical_equality();
    let id = |local: &str| snapshot.lookup(ex(local).as_ref().into()).unwrap();
    let (alias, rep, input, z) = (id("Alias"), id("Rep"), id("in"), id("z"));
    let model = ReadModel::Materialised;
    for graph in [
        GraphSelector::Exact(id("g")),
        GraphSelector::Exact(alias),
        GraphSelector::AnyNamed,
        GraphSelector::Any,
    ] {
        let pattern = |subject: TermId| QuadPattern {
            subject: Some(subject),
            predicate: Some(input),
            object: None,
            graph,
        };
        let reads = |subject: TermId| {
            let pattern = pattern(subject);
            let mut cursor = snapshot.probe_cursor(model);
            let mut probed = Vec::new();
            cursor.for_each(&pattern, |quad| probed.push(quad));
            let mut scanned: Vec<_> = snapshot.quads_for_pattern_in(model, &pattern).collect();
            scanned.sort_unstable();
            probed.sort_unstable();
            (
                scanned,
                probed,
                snapshot.count_in(model, &pattern),
                snapshot.exists_in(model, &pattern),
                cursor.count(&pattern),
                cursor.exists(&pattern),
            )
        };
        let (by_alias, by_rep) = (reads(alias), reads(rep));
        assert!(!by_rep.0.is_empty(), "{graph:?}: the class's statements");
        assert!(
            by_rep.0.iter().all(|q| q.subject == rep),
            "{graph:?}: {:?}",
            by_rep.0
        );
        assert_eq!(by_alias, by_rep, "{graph:?}");
    }
    let quad =
        |subject: TermId, graph: TermId| nrese_engine::EncodedQuad::new(subject, input, z, graph);
    assert!(snapshot.contains_in(model, &quad(alias, id("g"))));
    assert!(snapshot.contains_in(model, &quad(alias, alias)));
    // The asserted model, and the snapshot read as stored, read the statements as stored.
    let stored = QuadPattern {
        graph: GraphSelector::AnyNamed,
        ..QuadPattern::all()
    };
    for (read, model) in [
        (&snapshot, ReadModel::Asserted),
        (&snapshot.stored(), ReadModel::Asserted),
        (&snapshot.stored(), ReadModel::Materialised),
    ] {
        let subjects: Vec<_> = read
            .quads_for_pattern_in(model, &stored)
            .map(|q| (q.subject, q.graph))
            .collect();
        assert_eq!(subjects.len(), 2, "{model:?}");
        assert!(
            subjects.iter().all(|&(s, _)| s == alias),
            "{model:?}: {subjects:?}"
        );
        assert!(
            subjects.iter().any(|&(_, g)| g == alias),
            "{model:?}: {subjects:?}"
        );
    }
}

/// A COUNT whose answer is past what 64 bits hold fails as the engine's range limit; it
/// never answers a wrong number. `owl:sameAs owl:sameAs owl:sameAs` over a class of n
/// identities is n³ statements, past 2^64 from n = 2,642,246 on.
#[test]
#[ignore = "about 2.7 M statements: run with --ignored, in release (the package's release proof)"]
fn a_count_past_64_bits_fails_as_a_range_limit() {
    const IDENTITIES: u64 = 2_700_000;
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    // Interned first, owl:sameAs has the smallest id: its class's representative.
    let same_as = tx.intern(same_as.as_ref().into());
    let same_as_rep = |subject| EncodedTriple {
        subject,
        predicate: same_as,
        object: same_as,
    };
    tx.insert_inferred(same_as_rep(same_as));
    for i in 1..IDENTITIES {
        let identity = tx.intern(ex(&format!("i{i}")).as_ref().into());
        tx.insert_inferred(same_as_rep(identity));
    }
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    let snapshot = engine.snapshot();
    let query = SparqlParser::new()
        .parse_query("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")
        .unwrap();
    let early = QueryOptions {
        equality_early_expansion: true,
        as_written: true,
        ..QueryOptions::default()
    };
    for options in [QueryOptions::default(), early] {
        let count = || -> Result<Option<Term>, QueryEvaluationError> {
            let QueryResults::Solutions(mut solutions) =
                evaluate_query(&snapshot, &query, &options)?
            else {
                unreachable!("a SELECT")
            };
            Ok(solutions
                .next()
                .transpose()?
                .and_then(|s| s.get("n").cloned()))
        };
        match count() {
            Err(QueryEvaluationError::CountBeyondRange { .. }) => {}
            other => panic!(
                "early expansion {}: {other:?}",
                options.equality_early_expansion
            ),
        }
    }
}
