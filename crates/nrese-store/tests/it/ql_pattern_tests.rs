//! Under the QL rewriting a query answers by its own syntactic basic graph patterns
//! (docs/design/ql-rewriting.md §2, §3): a blank node confined to one basic graph pattern
//! keeps its existential reading among its triples; one that a path in the pattern also uses
//! answers as its named form. A label on both sides of a path or a `VALUES` that don't use it
//! is one existential among the triples of both (SPARQL 1.1 Query's erratum query-17). A
//! path's inner node and a blank node used outside its pattern match what a named variable in
//! its place matches; a variable nothing outside its pattern uses (not returned, not read by
//! `COUNT(*)`) is existential.
//!
//! Each case's header and rows come from an oracle, never from the evaluators agreeing: the
//! data under the chase of `ql_rewriting_tests` (an anonymous successor only where the data
//! names none), its anonymous elements written as fresh IRIs, and the query's oracle form
//! evaluated there with the rewriting off, each variable the answer keeps held to the data's
//! terms in every group that uses it. With the rewriting off the oracle reads the data alone.
//! Every case runs natively, as written and through the store (its result cache on), with the
//! rewriting off and on. Headers are compared as sets, rows as multisets.
//!
//! The cases: a blank node at each position times each construct; fixed witnesses, each with
//! its rows by hand, which the oracle must give before it judges anything; the settings
//! differential's QL records (`ql_pattern/records.txt`). Known reds are listed in
//! `ql_pattern/expected-reds.txt` with their kind, carried ones with their reason: a run fails
//! on a red not listed, on a listed one that now passes, and on one of another kind.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use nrese_engine::{Engine, EngineConfig, Snapshot};
use nrese_rdf::{Term, Variable};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_reasoner::rulesets::Ruleset;
use nrese_sparql::ql::{Closure, PrintForm, Printed, QlRewriting};
use nrese_sparql::{
    QueryEvaluationError, QueryOptions, QueryResults, ServiceCall, ServiceClient, ServiceResults,
    Services, UpdateOptions,
};
use nrese_sparql_results::{QueryResultsFormat, QueryResultsParser, SliceQueryResultsParserOutput};
use nrese_sparql_syntax::SparqlParser;
use nrese_store::{BulkLoadRequest, GraphTarget, SparqlQueryRequest, StoreConfig, StoreService};

use crate::ql_rewriting_tests::{Basic, Chase, Extras, QAtom, Query, Role, T, Tbox};

#[path = "ql_pattern/borders.rs"]
mod borders;
#[path = "ql_pattern/draws.rs"]
mod draws;
#[path = "ql_pattern/searches.rs"]
mod searches;

const PREFIXES: &str = "PREFIX : <http://e/> \
    PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
    PREFIX bds: <http://www.bigdata.com/rdf/search#> PREFIX text: <http://jena.apache.org/text#> \
    PREFIX luc: <http://www.ontotext.com/owlim/lucene#> ";
const TRIG_PREFIXES: &str = "@prefix : <http://e/> . @prefix e: <http://example.com/> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> . @prefix geo: <http://www.opengis.net/ont/geosparql#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> . @prefix owl: <http://www.w3.org/2002/07/owl#> .\n";
const TYPE: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>";
/// The namespace of the chase's anonymous elements in the oracle's data.
const ANONYMOUS: &str = "urn:x-anonymous:";
/// The generated cases' and the witnesses' QL axioms, `C ⊑ ∃p.⊤`.
const AXIOMS: &[(&str, &str)] = &[
    ("http://e/C", "http://e/p"),
    ("http://e/Employee", "http://e/worksFor"),
];

fn restrictions(axioms: &[(&str, &str)]) -> String {
    let restriction = |&(c, p): &(&str, &str)| {
        format!(
            "<{c}> rdfs:subClassOf [ a owl:Restriction ; owl:onProperty <{p}> ; owl:someValuesFrom owl:Thing ] .\n"
        )
    };
    axioms.iter().map(restriction).collect()
}

/// A query's answer: its variables, sorted, and its rows (each blank node `_:`, each unbound
/// variable `UNDEF`), sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Answer {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Answer {
    fn new(variables: &[Variable], rows: Vec<Vec<Option<Term>>>) -> Self {
        let mut order: Vec<usize> = (0..variables.len()).collect();
        order.sort_by_key(|&i| variables[i].as_str().to_owned());
        let cell = |t: &Option<Term>| match t {
            None => "UNDEF".to_owned(),
            Some(Term::BlankNode(_)) => "_:".to_owned(),
            Some(t) => t.to_string(),
        };
        let mut rows: Vec<Vec<String>> = rows
            .iter()
            .map(|r| order.iter().map(|&i| cell(&r[i])).collect())
            .collect();
        rows.sort();
        Self {
            header: order
                .iter()
                .map(|&i| variables[i].as_str().to_owned())
                .collect(),
            rows,
        }
    }

    /// The answer kept to the columns of `header` (a bag: no row merged).
    fn project(&self, header: &[String]) -> Self {
        let at: Vec<usize> = (0..self.header.len())
            .filter(|&i| header.contains(&self.header[i]))
            .collect();
        let mut rows: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|r| at.iter().map(|&i| r[i].clone()).collect())
            .collect();
        rows.sort();
        Self {
            header: at.iter().map(|&i| self.header[i].clone()).collect(),
            rows,
        }
    }

    fn short(&self) -> String {
        let rows: Vec<String> = self
            .rows
            .iter()
            .map(|r| format!("({})", short(&r.join(" "))))
            .collect();
        format!(
            "[{}] {} rows: {}",
            self.header.join(" "),
            rows.len(),
            rows.join(" ")
        )
    }
}

/// Terms as the witnesses write them by hand: `:a`, `e:e1`, integers bare.
fn short(text: &str) -> String {
    let text = text
        .replace("<http://e/", ":")
        .replace("<http://example.com/", "e:")
        .replace('>', "");
    let words = text.split(' ').map(|w| {
        let integer = w.strip_suffix("^^<http://www.w3.org/2001/XMLSchema#integer");
        integer
            .and_then(|w| w.strip_prefix('"')?.strip_suffix('"'))
            .unwrap_or(w)
            .to_owned()
    });
    words.collect::<Vec<_>>().join(" ")
}

fn ql(on: bool) -> Option<Arc<QlRewriting>> {
    on.then(|| Arc::new(QlRewriting::new(Closure { lists: true })))
}

fn parse(text: &str) -> Result<nrese_sparql_syntax::Query, String> {
    SparqlParser::new()
        .parse_query(&format!("{PREFIXES}{text}"))
        .map_err(|e| format!("refused: {e}"))
}

fn evaluate(
    snapshot: &Snapshot,
    query: &nrese_sparql_syntax::Query,
    options: &QueryOptions,
) -> Result<Answer, String> {
    match nrese_sparql::evaluate_query(snapshot, query, options).map_err(|e| e.to_string())? {
        QueryResults::Solutions(solutions) => {
            let variables = solutions.variables().to_vec();
            let rows: Result<Vec<_>, _> = solutions.map(|s| s.map(|s| s.into_values())).collect();
            Ok(Answer::new(&variables, rows.map_err(|e| e.to_string())?))
        }
        QueryResults::Boolean(b) => Ok(Answer {
            header: vec![],
            rows: vec![vec![b.to_string()]],
        }),
        QueryResults::Graph(_) => Err("a graph".to_owned()),
    }
}

fn engine(nquads: &str) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::NQuads).for_reader(nquads.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// A store's JSON results: their variables and rows.
fn solutions(payload: &[u8]) -> (Vec<Variable>, Vec<Vec<Option<Term>>>) {
    match QueryResultsParser::from_format(QueryResultsFormat::Json)
        .for_slice(payload)
        .unwrap()
    {
        SliceQueryResultsParserOutput::Solutions(s) => {
            let variables = s.variables().to_vec();
            (variables, s.map(|s| s.unwrap().values().to_vec()).collect())
        }
        SliceQueryResultsParserOutput::Boolean(b) => {
            let t = Term::from(nrese_rdf::Literal::from(b));
            (
                vec![Variable::new_unchecked("boolean")],
                vec![vec![Some(t)]],
            )
        }
    }
}

fn index(map: &mut HashMap<String, usize>, key: String) -> usize {
    let next = map.len();
    *map.entry(key).or_insert(next)
}

/// One dataset, read four ways: two stores (`owl2-ql`, the rewriting off and on), an engine
/// holding the stores' statements, and the oracle's engine, which holds the chase's anonymous
/// elements too.
struct World {
    off: StoreService,
    on: StoreService,
    nquads: String,
    data: Engine,
    oracle: Engine,
    chase: Chase,
    elements: HashMap<String, usize>,
    classes: HashMap<String, usize>,
    properties: HashMap<String, usize>,
    _dir: tempfile::TempDir,
}

/// A store of `file`, reasoned under `rules`.
fn loaded(file: &std::path::Path, config: StoreConfig, rules: Ruleset) -> StoreService {
    let store = StoreService::new(config).unwrap();
    let load = BulkLoadRequest {
        files: vec![file.to_owned()],
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid: None,
    };
    store.bulk_load(&load).unwrap();
    store.rematerialise(rules).unwrap();
    store
}

impl World {
    /// `trig` (under [`TRIG_PREFIXES`]), whose QL axioms are `axioms` (`C ⊑ ∃p.⊤`, by IRI).
    fn new(trig: &str, axioms: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.trig");
        std::fs::write(&file, format!("{TRIG_PREFIXES}{trig}")).unwrap();
        let store = |ql| {
            let config = StoreConfig {
                ql_rewriting: ql,
                ..StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On)
            };
            loaded(&file, config, Ruleset::Owl2Ql)
        };
        let (off, on) = (
            store(nrese_store::QlRewritingMode::Off),
            store(nrese_store::QlRewritingMode::On),
        );
        let dump = SparqlQueryRequest::all(
            "SELECT ?s ?p ?o ?g WHERE { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }",
        );
        let (variables, quads) = solutions(&off.execute_query(&dump).unwrap().payload);
        let at = |name: &str| variables.iter().position(|v| v.as_str() == name).unwrap();
        let (mut elements, mut classes, mut properties) =
            (HashMap::new(), HashMap::new(), HashMap::new());
        let (mut types, mut edges, mut nquads) = (Vec::new(), Vec::new(), String::new());
        for quad in &quads {
            let [s, p, o] = ["s", "p", "o"].map(|v| quad[at(v)].as_ref().unwrap().to_string());
            let Some(g) = &quad[at("g")] else {
                nquads.push_str(&format!("{s} {p} {o} .\n"));
                let subject = index(&mut elements, s);
                if p == TYPE {
                    types.push((subject, index(&mut classes, o)));
                } else {
                    let object = index(&mut elements, o);
                    edges.push((subject, index(&mut properties, p), object));
                }
                continue;
            };
            nquads.push_str(&format!("{s} {p} {o} {g} .\n"));
        }
        let mut tbox = Tbox::default();
        for &(class, property) in axioms {
            let role = Role {
                property: index(&mut properties, format!("<{property}>")),
                inverse: false,
            };
            tbox.generating.push((
                Basic::Class(index(&mut classes, format!("<{class}>"))),
                role,
                None,
            ));
        }
        let named = elements.len();
        let chase =
            Chase::run_over(named, &tbox, &Extras::default(), &types, &edges, 2, 100_000).unwrap();
        let mut name = vec![String::new(); named];
        elements.iter().for_each(|(k, &v)| name[v] = k.clone());
        let mut property = vec![String::new(); properties.len()];
        properties
            .iter()
            .for_each(|(k, &v)| property[v] = k.clone());
        // An anonymous successor only where the data names none: the restricted chase.
        let mut anonymous = nquads.clone();
        for &(s, p, o) in &chase.edges {
            if s < named && o >= named && !edges.iter().any(|&(x, q, _)| x == s && q == p) {
                anonymous.push_str(&format!("{} {} <{ANONYMOUS}{o}> .\n", name[s], property[p]));
            }
        }
        let (data, oracle) = (engine(&nquads), engine(&anonymous));
        Self {
            off,
            on,
            nquads,
            data,
            oracle,
            chase,
            elements,
            classes,
            properties,
            _dir: dir,
        }
    }

    /// The oracle's answer to `oracle_form`, the rewriting `on` or off, kept to `header`.
    fn expected(&self, oracle_form: &str, on: bool, header: &[String]) -> Answer {
        let engine = if on { &self.oracle } else { &self.data };
        let query = parse(oracle_form).unwrap_or_else(|e| panic!("{oracle_form}: {e}"));
        let answer = evaluate(&engine.snapshot(), &query, &QueryOptions::default())
            .unwrap_or_else(|e| panic!("{oracle_form}: {e}"));
        let anonymous = answer
            .rows
            .iter()
            .flatten()
            .any(|cell| cell.contains(ANONYMOUS));
        assert!(
            !anonymous,
            "the oracle form holds an answer variable to nothing: {oracle_form}"
        );
        answer.project(header)
    }

    /// The answer by each route: native, as written, and the store.
    fn routes(&self, text: &str, on: bool) -> [(&'static str, Result<Answer, String>); 3] {
        let options = |as_written| QueryOptions {
            ql: ql(on),
            as_written,
            ..QueryOptions::default()
        };
        let snapshot = self.data.snapshot();
        let native = |written| parse(text).and_then(|q| evaluate(&snapshot, &q, &options(written)));
        let store = if on { &self.on } else { &self.off };
        let stored = (store.execute_query(&SparqlQueryRequest::all(format!("{PREFIXES}{text}"))))
            .map(|r| solutions(&r.payload))
            .map(|(v, rows)| Answer::new(&v, rows))
            .map_err(|e| e.to_string());
        [
            ("native", native(false)),
            ("written", native(true)),
            ("store", stored),
        ]
    }
}

/// `text` with each of `kept` held to the data's terms in every group that uses it (a
/// subquery's own braces aside): its oracle form.
fn oracle_form(text: &str, kept: &[&str]) -> String {
    let bytes = text.as_bytes();
    let mut closes: BTreeMap<usize, BTreeSet<&str>> = BTreeMap::new();
    for &v in kept {
        for (at, _) in text.match_indices(v) {
            if bytes
                .get(at + v.len())
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                continue;
            }
            let mut depth = 0;
            let open = (0..at).rev().find(|&i| {
                depth += i32::from(bytes[i] == b'}') - i32::from(bytes[i] == b'{');
                depth < 0
            });
            let Some(open) = open.filter(|&o| !text[o + 1..].trim_start().starts_with("SELECT"))
            else {
                continue;
            };
            let mut depth = 0;
            let close = (open..text.len()).find(|&i| {
                depth += i32::from(bytes[i] == b'{') - i32::from(bytes[i] == b'}');
                depth == 0
            });
            closes.entry(close.unwrap()).or_default().insert(v);
        }
    }
    let mut out = text.to_owned();
    for (&close, vars) in closes.iter().rev() {
        for v in vars {
            out.insert_str(
                close,
                &format!("FILTER(COALESCE(!STRSTARTS(STR({v}), \"{ANONYMOUS}\"), true)) "),
            );
        }
    }
    out
}

/// The named variables of `text`, in order of first use.
fn variables(text: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for (at, _) in text.match_indices('?') {
        let rest = &text[at + 1..];
        let end = at
            + 1
            + rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
        if end > at + 1 && !out.contains(&&text[at..end]) {
            out.push(&text[at..end]);
        }
    }
    out
}

/// What a SELECT returns: its bare variables and its `AS` targets (`*`: none).
fn returned(text: &str) -> Vec<&str> {
    let head = &text[..text.find("WHERE").unwrap()];
    let mut depth = 0;
    let mut out = Vec::new();
    for (i, c) in head.char_indices() {
        depth += i32::from(c == '(') - i32::from(c == ')');
        let var = c == '?' && (depth == 0 || head[..i].ends_with("AS "));
        if var {
            out.push(variables(&head[i..])[0]);
        }
    }
    out
}

/// Header variables as answers name them, sorted.
fn names(vars: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = vars
        .iter()
        .map(|v| v.trim_start_matches('?').to_owned())
        .collect();
    names.sort();
    names
}

/// A case: its query, its oracle form, its header, and, if it isn't this change's, why it
/// is carried.
struct Case {
    id: String,
    text: String,
    oracle: String,
    header: Vec<String>,
    carried: Option<&'static str>,
}

/// Where the blank node stands: two elements sharing `_:m`, or one holding it.
const POSITIONS: &[(&str, &str, &str)] = &[
    ("subject", "?x :p _:m", "_:m :q ?y"),
    ("object", "?x :p _:m", "?y :p _:m"),
    ("path-start", "?x :p _:m", "_:m :q* ?y"),
    ("path-end", "?x :p _:m", "?y :q* _:m"),
    ("both-ends", "?x :p _:m", "_:m :q* _:m"),
    ("brackets", "?x :p [ :q* ?y ]", ""),
    ("collection", "?x :p ( ?y )", ""),
    ("triple-term", "?x :p _:m", "?z :t <<( _:m :r ?y )>>"),
];

/// Each construct, with the text between `f` and `g` or around them.
const CONSTRUCTS: &[(&str, &str)] = &[
    ("block", "{f} . {g}"),
    ("cut-star", "{f} . :u :q* :v . {g}"),
    ("cut-plus", "{f} . :u :q+ :v . {g}"),
    ("cut-optional", "{f} . :u :q? :v . {g}"),
    ("cut-alternative", "{f} . :u (:q|:r) :v . {g}"),
    ("cut-negated", "{f} . :u !:s :v . {g}"),
    ("sequence", "{f} . :u :q/^:q :u . {g}"),
    ("filter-after-bind", "BIND(1 AS ?k) {f} FILTER(true) {g}"),
    (
        "filter-after-values",
        "VALUES ?k { 1 } {f} FILTER(true) {g}",
    ),
    (
        "filter-after-optional",
        "OPTIONAL { :u :q ?k } {f} FILTER(true) {g}",
    ),
    (
        "filter-after-minus",
        "MINUS { :u :s ?k } {f} FILTER(true) {g}",
    ),
    ("two-groups", "{ {f} } { {g} }"),
    (
        "optional",
        "VALUES ?x { :a :b :c :d :l } OPTIONAL { {f} . {g} }",
    ),
    ("minus", "VALUES ?x { :a :b :c :d :l } MINUS { {f} . {g} }"),
    (
        "not-exists",
        "VALUES ?x { :a :b :c :d :l } FILTER NOT EXISTS { {f} . {g} }",
    ),
    ("union", "{ {f} . {g} } UNION { VALUES ?x { :e } }"),
    ("graph", "GRAPH :g { {f} . {g} }"),
    ("subquery", "{ SELECT {head} WHERE { {f} . {g} } }"),
    ("count", "{f} . {g}"),
    ("distinct-star", "{f} . {g}"),
    ("label-across-bind", "{f} . BIND(1 AS ?k) {g}"),
    ("label-across-values", "{f} . VALUES ?k { 1 } {g}"),
    ("label-across-optional", "{f} OPTIONAL { :u :q ?k } {g}"),
    ("label-across-minus", "{f} MINUS { :u :s ?k } {g}"),
];

const ACROSS: &str = "a label across OPTIONAL or MINUS: the standard refuses it, its scope is the label scope's own change";

/// The case of `construct` over the position's elements `f` and `g`.
fn case(position: &str, f: &str, g: &str, construct: &str, pattern: &str) -> Option<Case> {
    let across = construct.starts_with("label-across");
    if across && !g.contains("_:m") {
        // One element: no label crosses anything.
        return None;
    }
    // Across a VALUES or a BIND the label is one existential, as across a path.
    let across = across && !["label-across-values", "label-across-bind"].contains(&construct);
    let shared = construct == "two-groups" && g.contains("_:m") || across;
    // A label shared with another group or across an element is the named variable `?m`.
    let (f, g) = if shared {
        (f.replace("_:m", "?m"), g.replace("_:m", "?m"))
    } else {
        (f.to_owned(), g.to_owned())
    };
    let g = if g.is_empty() && construct == "two-groups" {
        ":u :q :v".to_owned()
    } else {
        g
    };
    let body_vars = variables(&format!("{f} {g}"))
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let head: Vec<&str> = ["?x", "?y"]
        .into_iter()
        .filter(|v| body_vars.iter().any(|b| b == v))
        .collect();
    let head = match construct {
        "minus" | "not-exists" => vec!["?x"],
        _ => head,
    };
    let filled = pattern
        .replace("{head}", &head.join(" "))
        .replace("{f}", &f)
        .replace("{g}", &g);
    let (text, header, mut kept): (String, Vec<&str>, Vec<&str>) = match construct {
        "count" => (
            format!("SELECT ?x (COUNT(*) AS ?n) WHERE {{ {filled} }} GROUP BY ?x"),
            vec!["?x", "?n"],
            body_vars
                .iter()
                .map(String::as_str)
                .filter(|v| *v != "?m")
                .collect(),
        ),
        "distinct-star" => {
            let all: Vec<&str> = body_vars.iter().map(String::as_str).collect();
            (
                format!("SELECT DISTINCT * WHERE {{ {filled} }}"),
                all.clone(),
                all,
            )
        }
        _ => (
            format!("SELECT {} WHERE {{ {filled} }}", head.join(" ")),
            head.clone(),
            head.clone(),
        ),
    };
    if shared {
        kept.push("?m");
    }
    // The user's text keeps its label where it crosses an element; its oracle form names it.
    let user = if across {
        text.replace("?m", "_:m")
    } else {
        text.clone()
    };
    Some(Case {
        id: format!("{position}/{construct}"),
        oracle: oracle_form(&text, &kept),
        text: user,
        header: names(&header),
        carried: across.then_some(ACROSS),
    })
}

/// The generated cases' data: chains below `:b` and `:c`; `:a`, a `:C` with no named `:p`
/// successor; `:d`, a `:C` with one; a list; a triple term; a named graph.
const DATA: &str = ":b :p :n1 . :n1 :q :n2 . :n2 :q :n3 . :n1 :r :n4 . :n1 :s :n5 .
:c :p :m1 . :m1 :q :m2 . :a a :C . :d a :C . :d :p :n1 . :u :q :v .
:l :p ( :n2 ) . :z :t <<( :n1 :r :n4 )>> .
:g { :b :p :n1 . :n1 :q :n2 . }\n";

/// The reds found: `case route/rewriting` to how the answer differs ([`kind`]) and the query,
/// today's answer and the oracle's.
type Reds = BTreeMap<String, (&'static str, String)>;

/// How today's answer differs from the oracle's: `beyond` (distinct rows the oracle hasn't),
/// `short` (distinct rows missing), `count` (the same distinct rows, other multiplicities),
/// `other` (both, or another header), `refused`.
fn kind(got: &Result<Answer, String>, expected: &Answer) -> &'static str {
    let Ok(got) = got else {
        return "refused";
    };
    let today: BTreeSet<&Vec<String>> = got.rows.iter().collect();
    let oracle: BTreeSet<&Vec<String>> = expected.rows.iter().collect();
    if got.header != expected.header {
        "other"
    } else if today == oracle {
        "count"
    } else if today.is_superset(&oracle) {
        "beyond"
    } else if today.is_subset(&oracle) {
        "short"
    } else {
        "other"
    }
}

fn red(reds: &mut Reds, key: String, case: &Case, got: Result<Answer, String>, expected: &Answer) {
    let kind = kind(&got, expected);
    let got = got.map_or_else(|e| e, |a| a.short());
    reds.insert(
        key,
        (
            kind,
            format!(
                "{}\n    today:    {got}\n    expected: {}",
                case.text,
                expected.short()
            ),
        ),
    );
}

fn judge(world: &World, case: &Case, reds: &mut Reds) {
    for on in [false, true] {
        let expected = world.expected(&case.oracle, on, &case.header);
        assert_eq!(
            expected.header, case.header,
            "{}: the oracle's header",
            case.id
        );
        for (route, got) in world.routes(&case.text, on) {
            if got.as_ref() != Ok(&expected) {
                red(
                    reds,
                    format!("{} {route}/{}", case.id, if on { "on" } else { "off" }),
                    case,
                    got,
                    &expected,
                );
            }
        }
    }
}

const EXPECTED_REDS: &str = include_str!("ql_pattern/expected-reds.txt");

/// Fails on a red not listed, on a listed one (of `prefix`) that passes, and on a listed one
/// that differs in another way than its line's kind says.
fn compare(prefix: &[&str], reds: &Reds) {
    let listed: BTreeMap<&str, &str> = (EXPECTED_REDS.lines())
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once(" # "))
        .map(|(key, reason)| (key.trim(), reason.split(':').next().unwrap().trim()))
        .filter(|(key, _)| prefix.iter().any(|p| key.starts_with(p)))
        .collect();
    for (key, (kind, line)) in reds {
        eprintln!("RED {key} [{kind}]\n    {line}");
    }
    let new: Vec<&String> = reds
        .keys()
        .filter(|k| !listed.contains_key(k.as_str()))
        .collect();
    let passing: Vec<&&str> = listed.keys().filter(|k| !reds.contains_key(**k)).collect();
    let other: Vec<String> = reds
        .iter()
        .filter_map(|(key, (kind, _))| {
            let listed = listed.get(key.as_str())?;
            (listed != kind).then(|| format!("{key}: listed {listed}, today {kind}"))
        })
        .collect();
    eprintln!(
        "reds: {}; not listed: {}; listed but passing: {}; another kind: {}",
        reds.len(),
        new.len(),
        passing.len(),
        other.len()
    );
    assert!(
        new.is_empty() && passing.is_empty() && other.is_empty(),
        "not listed: {new:#?}\nlisted but passing: {passing:#?}\nanother kind: {other:#?}"
    );
}

/// Spec: a blank node at each position, times each construct, answers its oracle's rows by
/// every route, the rewriting off and on (design §2, §3); the query's and an update's text and
/// the printed QL query read back to the same rows. First, the oracle's answer sets equal the
/// chase's own certain answers on conjunctive queries.
#[test]
fn blank_nodes_at_every_position_answer_by_their_own_pattern() {
    let world = World::new(&format!("{}{DATA}", restrictions(AXIOMS)), AXIOMS);
    let conjunctive: &[(&str, &[&str])] = &[
        ("?x :p _:m . _:m :q ?y", &["?x", "?y"]),
        ("?x :p _:m . ?y :p _:m", &["?x", "?y"]),
        ("?x :p ?w", &["?x"]),
        ("?x :p ?w", &["?x", "?w"]),
        ("?x :p ?w . :a :p ?w", &["?x"]),
        ("?x :p _:m . _:m :q _:k", &["?x"]),
        ("?x a :C . ?x :p ?w . ?w :q ?y", &["?x", "?y"]),
    ];
    for &(body, answers) in conjunctive {
        let text = format!("SELECT DISTINCT {} WHERE {{ {body} }}", answers.join(" "));
        let oracle = world.expected(&oracle_form(&text, answers), true, &names(answers));
        let oracle: BTreeSet<Vec<String>> = oracle.rows.into_iter().collect();
        assert_eq!(
            oracle,
            certain(&world, body, answers),
            "the oracle against the chase: {text}"
        );
    }
    let mut reds = Reds::new();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for &(position, f, g) in POSITIONS {
        for &(construct, pattern) in CONSTRUCTS {
            let Some(case) = case(position, f, g, construct, pattern) else {
                continue;
            };
            *counts
                .entry(if case.carried.is_some() {
                    "carried"
                } else {
                    "this change's"
                })
                .or_default() += 2;
            judge(&world, &case, &mut reds);
            if construct == "block" {
                read_back(&world, &case, &mut reds);
            }
        }
    }
    eprintln!("generated cases (position x construct x rewriting): {counts:?}");
    compare(
        &[
            "subject/",
            "object/",
            "path-",
            "both-ends/",
            "brackets/",
            "collection/",
            "triple-term/",
        ],
        &reds,
    );
}

/// The chase's certain answers to the conjunctive `body` over `answers`, as the oracle writes
/// them (columns sorted by name).
fn certain(world: &World, body: &str, answers: &[&str]) -> BTreeSet<Vec<String>> {
    let mut vars: HashMap<String, usize> = HashMap::new();
    let mut term = |t: &str| {
        if t.starts_with('?') || t.starts_with("_:") {
            T::Var(index(&mut vars, t.to_owned()))
        } else {
            T::Ind(world.elements[&format!("<http://e/{}>", &t[1..])])
        }
    };
    let mut atoms = Vec::new();
    for triple in body.split(" . ") {
        let [s, p, o] = triple.split(' ').collect::<Vec<_>>()[..] else {
            panic!("{triple}")
        };
        atoms.push(if p == "a" {
            QAtom::Class(term(s), world.classes[&format!("<http://e/{}>", &o[1..])])
        } else {
            let property = world.properties[&format!("<http://e/{}>", &p[1..])];
            let (s, o) = (term(s), term(o));
            QAtom::Role(s, property, o)
        });
    }
    let mut sorted = answers.to_vec();
    sorted.sort();
    let query = Query {
        atoms,
        vars: vars.len(),
        answers: sorted.iter().map(|v| vars[*v]).collect(),
    };
    let name: HashMap<usize, &String> = world.elements.iter().map(|(k, &v)| (v, k)).collect();
    let cell = |e: &usize| match name[e] {
        blank if blank.starts_with("_:") => "_:".to_owned(),
        named => named.clone(),
    };
    let tuples = world.chase.answers(&query);
    tuples
        .iter()
        .map(|t| t.iter().map(cell).collect())
        .collect()
}

/// The query's `Display`, an update's `Display` and the printed QL query, each read back.
fn read_back(world: &World, case: &Case, reds: &mut Reds) {
    for on in [false, true] {
        let expected = world.expected(&case.oracle, on, &case.header);
        let options = QueryOptions {
            ql: ql(on),
            ..QueryOptions::default()
        };
        let shown = parse(&case.text).map(|q| q.to_string());
        let again = shown.and_then(|t| {
            SparqlParser::new()
                .parse_query(&t)
                .map_err(|e| format!("{t}: {e}"))
        });
        let got = again.and_then(|q| evaluate(&world.data.snapshot(), &q, &options));
        if got.as_ref() != Ok(&expected) {
            red(
                reds,
                format!("{} display/{}", case.id, if on { "on" } else { "off" }),
                case,
                got,
                &expected,
            );
        }
    }
    update_read_back(world, case, reds);
    // The printed QL query, run without reasoning, answers as the oracle with it; a query not
    // printed, or printed as not expressible, is refused.
    let expected = world.expected(&case.oracle, true, &case.header);
    let printed = world
        .on
        .print_query(&format!("{PREFIXES}{}", case.text), PrintForm::Paths);
    let names = ["www.bigdata.com", "jena.apache.org", "www.ontotext.com"];
    let search = names.iter().any(|name| case.text.contains(name));
    let got = match printed {
        // Standard SPARQL 1.1 has no text search: one is refused by name.
        Ok(Printed::Query { .. }) if search => Err("printed, with a text search".to_owned()),
        Ok(Printed::NotExpressible(why)) if search && why.concat().contains("a text search") => {
            return;
        }
        Ok(Printed::Query { text, .. }) => SparqlParser::new()
            .parse_query(&text)
            .map_err(|e| format!("{text}: {e}"))
            .and_then(|q| evaluate(&world.data.snapshot(), &q, &QueryOptions::default())),
        Ok(Printed::NotExpressible(why)) => Err(format!("not expressible: {}", why.join("; "))),
        Err(e) => Err(format!("not printed: {e}")),
    };
    if got.as_ref() != Ok(&expected) {
        red(reds, format!("{} print/on", case.id), case, got, &expected);
    }
}

/// The first group of `text`, braces balanced: a query's pattern without its modifiers.
fn group(text: &str) -> &str {
    let start = text.find('{').unwrap();
    let mut depth = 0;
    for (i, c) in text[start..].char_indices() {
        depth += i32::from(c == '{') - i32::from(c == '}');
        if depth == 0 {
            return &text[start..=start + i];
        }
    }
    &text[start..]
}

/// An update over the query's pattern, read back, inserts the bound rows of its `?x` and `?y`
/// the oracle gives with the rewriting off, each once (a template with an unbound variable
/// inserts nothing); a pattern with neither inserts one constant triple if it has an answer.
fn update_read_back(world: &World, case: &Case, reds: &mut Reds) {
    let pattern = group(&case.text);
    let inserted: Vec<&str> = ["?x", "?y"]
        .into_iter()
        .filter(|v| variables(pattern).contains(v))
        .collect();
    let (template, head) = match inserted[..] {
        [] => (
            "<urn:x-hit> <urn:x-hit> <urn:x-hit>".to_owned(),
            "*".to_owned(),
        ),
        [v] => (format!("{v} <urn:x-hit> {v}"), v.to_owned()),
        _ => ("?x <urn:x-hit> ?y".to_owned(), "?x ?y".to_owned()),
    };
    let got = (|| -> Result<Answer, String> {
        let text = format!("{PREFIXES}INSERT {{ {template} }} WHERE {pattern}");
        let update = SparqlParser::new()
            .parse_update(&text)
            .map_err(|e| e.to_string())?;
        let update = SparqlParser::new()
            .parse_update(&update.to_string())
            .map_err(|e| format!("{update}: {e}"))?;
        let engine = engine(&world.nquads);
        let mut tx = engine.transaction();
        nrese_sparql::apply_update(&mut tx, &update, &UpdateOptions::default())
            .map_err(|e| e.to_string())?;
        tx.commit().unwrap();
        let hits = parse(&format!("SELECT {head} WHERE {{ {template} }}"))?;
        evaluate(&engine.snapshot(), &hits, &QueryOptions::default())
    })();
    let oracle = format!("SELECT {head} WHERE {}", group(&case.oracle));
    let mut expected = world.expected(&oracle, false, &names(&inserted));
    expected
        .rows
        .retain(|row| !row.iter().any(|cell| cell == "UNDEF"));
    expected.rows.dedup();
    if got.as_ref() != Ok(&expected) {
        red(
            reds,
            format!("{} update/off", case.id),
            case,
            got,
            &expected,
        );
    }
}

const WITNESSES: &str = include_str!("ql_pattern/witnesses.txt");

/// The witnesses of `ql_pattern/witnesses.txt`, each its fields by name.
fn witnesses() -> Vec<HashMap<&'static str, &'static str>> {
    let mut out = vec![HashMap::new()];
    for line in WITNESSES.lines().filter(|l| !l.starts_with('#')) {
        match line.split_once(": ") {
            Some((field, value)) => {
                out.last_mut().unwrap().insert(field, value);
            }
            None => out.push(HashMap::new()),
        }
    }
    out.retain(|w| !w.is_empty());
    out
}

/// Spec: every witness answers its rows by hand by every route, and its query's and an
/// update's text and the printed QL query read back to the same rows; the oracle gives them
/// first, alone, or nothing is judged.
#[test]
fn witnesses_answer_their_rows_by_hand() {
    let mut cases = Vec::new();
    let mut misses = Vec::new();
    for (i, w) in witnesses().into_iter().enumerate() {
        let data = format!("{}{}", restrictions(AXIOMS), w["data"]);
        let world = World::new(&data, AXIOMS);
        let (text, kept) = (
            w["query"],
            w.get("kept").map_or(vec![], |k| k.split(' ').collect()),
        );
        let star = text.starts_with("SELECT *") || text.starts_with("SELECT DISTINCT *");
        let header = names(&if star { kept.clone() } else { returned(text) });
        let oracle = oracle_form(w.get("oracle").unwrap_or(&text), &kept);
        let found = world.expected(&oracle, true, &header);
        let mut rows: Vec<String> = found.rows.iter().map(|r| short(&r.join(" "))).collect();
        rows.sort();
        let hand = w["hand"];
        let matches = match (hand, hand.strip_prefix("count ")) {
            ("none", _) => rows.is_empty(),
            (_, Some(n)) => rows.len().to_string() == n,
            _ => {
                let mut hand: Vec<&str> = hand.split(" | ").collect();
                hand.sort_unstable();
                rows == hand
            }
        };
        if !matches {
            misses.push(format!(
                "{} ({text}): the oracle gives {rows:?}, by hand {hand}",
                w["name"]
            ));
        }
        let (id, text) = (format!("witness-{i:02}"), text.to_owned());
        cases.push((
            world,
            Case {
                id,
                text,
                oracle,
                header,
                carried: w.get("carried").copied(),
            },
        ));
    }
    assert!(
        misses.is_empty(),
        "the oracle misses a hand answer:\n{}",
        misses.join("\n")
    );
    let mut reds = Reds::new();
    for (world, case) in &cases {
        judge(world, case, &mut reds);
        read_back(world, case, &mut reds);
    }
    // The engine's own prepared query reads back as a query.
    let world = World::new(&format!("{}:a a :Employee .", restrictions(AXIOMS)), AXIOMS);
    for text in [
        "SELECT ?x WHERE { ?x :worksFor [] }",
        "SELECT ?x WHERE { ?x :worksFor _:m . _:m :q ?y }",
    ] {
        let options = QueryOptions {
            ql: ql(true),
            ..QueryOptions::default()
        };
        let query = parse(text).unwrap();
        let (prepared, _) =
            nrese_sparql::prepare_ql_query(&world.data.snapshot(), &query, &options).unwrap();
        if let Err(e) = SparqlParser::new().parse_query(&prepared.to_string()) {
            reds.insert(
                format!("prepared {text}"),
                ("refused", format!("{prepared}\n    refused: {e}")),
            );
        }
    }
    compare(&["witness-", "prepared "], &reds);
}

/// Spec (docs/design/ql-rewriting.md §7): an answer that may miss rows never says `complete`.
/// A label on both sides of a path or a `VALUES` is one existential (SPARQL 1.1 Query's erratum
/// query-17): `:a`, whose `:p` successor is anonymous, answers, and completely where no solution
/// is counted (§3), as within one pattern. So is one on both sides of a `BIND`, unless somebody reads its value, and it draws
/// that or neither side can move across it (design §3). There, and where a path that says something
/// leads from the label to another node, it matches stored terms only, and the answer says so: `sound-only`, and
/// `unsound` where it is subtracted. With the rewriting off there is no such status.
#[test]
fn a_shared_label_answers_completely_or_says_that_it_does_not() {
    let world = World::new(
        &format!("{}:a a :C . :b :p :n . :u :q :v .", restrictions(AXIOMS)),
        AXIOMS,
    );
    let shared = "a blank node that a property path or a second basic graph pattern shares";
    let mut wrong = Vec::new();
    for (pattern, rows, word) in [
        ("?x :p _:m . :a :p _:m", Some(":a"), "complete"),
        ("?x :p _:m . :u :q+ :v . :a :p _:m", Some(":a"), "complete"),
        (
            "?x :p _:m . VALUES ?k { 1 } :a :p _:m",
            Some(":a"),
            "complete",
        ),
        (
            "?x :p _:m . BIND(1 AS ?k) :a :p _:m",
            Some(":a"),
            "complete",
        ),
        (
            "?x :p _:m . BIND(:a AS ?k) ?k :p _:m",
            Some(":a"),
            "complete",
        ),
        (
            "?x :p _:m . BIND(STR(?y) AS ?k) ?y :p _:m . :b :p _:m",
            Some(":b"),
            "complete",
        ),
        (
            "?x :p _:m . BIND(RAND() AS ?k) :b :p _:m",
            Some(":b"),
            "complete",
        ),
        (
            "?x :p _:m . BIND(RAND() AS ?k) :b :p _:m . FILTER(?k < 2)",
            Some(":b"),
            "sound-only",
        ),
        ("?x :p _:m . _:m :q* ?y", Some(":b"), "sound-only"),
        (
            "?x :p _:m . :a :p _:m . _:m :q* _:m",
            Some(":a"),
            "complete",
        ),
        (
            "?x :p _:m . :a :p _:m . _:m :q? _:m",
            Some(":a"),
            "complete",
        ),
        ("?x :p _:m . _:m :q+ _:m", None, "sound-only"),
        (
            "?x :p :n MINUS { ?x :p _:m . _:m :q* ?y }",
            None,
            "complete",
        ),
        (
            "?x :p :n MINUS { ?x :p _:m . _:m :q+ ?y }",
            Some(":b"),
            "unsound",
        ),
    ] {
        let select = match word {
            "complete" => "SELECT DISTINCT",
            _ => "SELECT",
        };
        let request =
            SparqlQueryRequest::all(format!("{PREFIXES}{select} ?x WHERE {{ {pattern} }}"));
        let result = world.on.execute_query(&request).unwrap();
        let (header, found) = solutions(&result.payload);
        let got = Answer::new(&header, found).short();
        let told = result.completeness.expect("a status").header();
        let named = told.contains(shared) == (word != "complete");
        let right = rows.map_or("[x] 0 rows: ".into(), |r| format!("[x] 1 rows: ({r})"));
        if got != right || !told.starts_with(&format!("{word};")) || !named {
            wrong.push(format!("{pattern}: {got}, {told}"));
        }
        assert!(world.off.execute_query(&request).unwrap().ql.is_none());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/ops/http-api.md, Full-text search): a search reads the basic graph pattern it is
/// written in, with the rewriting on as with it off, whatever a label connects it with: beyond a
/// path or a `VALUES` a score is the stored statement, or none. `{ ?n :p [] }` is rewritten, so
/// the query runs as the rewriting leaves it.
#[test]
fn a_label_brings_a_search_nothing_from_another_pattern() {
    let data = ":a a :C . :n :p :m . :u :q :v . :s :label \"alpha\" ; :link :z .";
    let world = |more: &str| World::new(&format!("{}{data}{more}", restrictions(AXIOMS)), AXIOMS);
    let score = "<http://www.ontotext.com/owlim/lucene#score>";
    let (unscored, scored) = (world(""), world(&format!(" :s {score} 7 .")));
    let search = "?s <http://www.ontotext.com/owlim/lucene#idx> \"alpha\" ; :link _:m .";
    let listed = "?s <http://jena.apache.org/text#query> (:label \"alpha\") ; :link _:m .";
    let mut wrong = Vec::new();
    for (world, pattern, rows) in [
        (
            &unscored,
            format!("{search} ?s {score} ?r . VALUES ?k {{ 1 }} ?s :link _:m"),
            "1",
        ),
        (
            &unscored,
            format!("{search} VALUES ?k {{ 1 }} ?s :link _:m ; {score} ?r"),
            "0",
        ),
        (
            &scored,
            format!("{search} VALUES ?k {{ 1 }} ?s :link _:m ; {score} ?r"),
            "7",
        ),
        (
            &scored,
            format!("{search} :u :q+ :v . ?s :link _:m ; {score} ?r"),
            "7",
        ),
        (
            &scored,
            format!("{listed} VALUES ?k {{ 1 }} ?s :link _:m ; {score} ?r"),
            "7",
        ),
        (
            &scored,
            format!("?s :link _:m ; {score} ?r . VALUES ?k {{ 1 }} {listed}"),
            "7",
        ),
    ] {
        let want = match rows {
            "0" => "[r s] 0 rows: ".to_owned(),
            "1" => "[r s] 1 rows: (\"1\"^^<http://www.w3.org/2001/XMLSchema#double :s)".to_owned(),
            r => format!("[r s] 1 rows: ({r} :s)"),
        };
        for on in [false, true] {
            let query = format!("SELECT DISTINCT ?r ?s WHERE {{ {pattern} {{ ?n :p [] }} }}");
            for (route, got) in world.routes(&query, on) {
                let got = got.map(|a| a.short().replace("\"1.0E0\"", "\"1\""));
                if got.as_ref() != Ok(&want) {
                    wrong.push(format!(
                        "{route}, rewriting {on}: {got:?}, right {want}: {pattern}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (`nrese-sparql` `search`, Jena's `text:query`): a call leaves its graph output unbound,
/// and a slot of its lists is no statement. So a `BIND` after it reads the output unbound,
/// whatever binds it later, and a path from the slot's blank node to itself pairs every node.
#[test]
fn an_output_a_search_leaves_unbound_holds_no_label() {
    const BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
    let mut wrong = Vec::new();
    let data = ":a a :C . :n :p :m . :s :label \"alpha\" ; :link :z .";
    let world = World::new(&format!("{}{data}", restrictions(AXIOMS)), AXIOMS);
    let search = |g: &str| format!("(?s ?r ?l {g}) <http://jena.apache.org/text#query> \"alpha\"");
    let bound = format!(
        "SELECT DISTINCT ?g ?k ?n WHERE {{ {} . ?s :link _:m . BIND(BOUND(?g) AS ?k) \
         ?g :link _:m {{ ?n :p [] }} }}",
        search("?g")
    );
    let loops = format!(
        "SELECT ?n WHERE {{ {} . _:m :label* _:m {{ ?n :p [] }} }}",
        search("_:m")
    );
    for on in [false, true] {
        for (route, got) in world.routes(&bound, on) {
            let got = got.unwrap().short();
            let row = |n: &str| format!("(:s \"false\"^^<{BOOLEAN} :{n})");
            let right = match on {
                true => format!("[g k n] 2 rows: {} {}", row("a"), row("n")),
                false => format!("[g k n] 1 rows: {}", row("n")),
            };
            if got != right {
                wrong.push(format!("{route}, rewriting {on}: {got}, right {right}"));
            }
        }
    }
    let every = parse("SELECT ?n WHERE { ?n :label* ?n }").unwrap();
    let every = evaluate(&world.data.snapshot(), &every, &QueryOptions::default()).unwrap();
    assert!(every.rows.len() > 1);
    for on in [false, true] {
        for (route, got) in world.routes(&loops, on) {
            let rows = got.unwrap().rows.len();
            let right = every.rows.len() * if on { 2 } else { 1 };
            if rows != right {
                wrong.push(format!(
                    "{route}, rewriting {on}: {rows} rows, right {right}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §18.6): a variable the solution outside leaves unbound is free in an `EXISTS`,
/// so an anonymous individual may stand for it. The rewriting holds it to the data's terms, and the
/// answer says so (docs/design/ql-rewriting.md §7).
const LEFT_UNBOUND: [&str; 2] = [
    "SELECT ?l WHERE { ?l bds:search \"alpha\", ?g . FILTER NOT EXISTS { :a :p ?g } }",
    "SELECT ?l WHERE { VALUES ?q { \"alpha\" } LATERAL { ?l bds:search ?q ; bds:rank ?g, ?r .
        FILTER NOT EXISTS { :a :p ?g } } }",
];

/// The rows of `text` over a `:C` and a label, and its status.
fn read(more: &str, text: &str) -> (Vec<Vec<Option<Term>>>, String) {
    let data = format!(
        "{}:a a :C . :s :label \"alpha\" . {more}",
        restrictions(AXIOMS)
    );
    let world = World::new(&data, AXIOMS);
    let request = SparqlQueryRequest::all(format!("{PREFIXES}{text}"));
    let result = world.on.execute_query(&request).unwrap();
    let told = result.completeness.expect("a status").header();
    (solutions(&result.payload).1, told)
}

/// [`read`] by its number of rows.
fn told(more: &str, text: &str) -> (usize, String) {
    let (rows, told) = read(more, text);
    (rows.len(), told)
}

#[test]
fn an_exists_over_a_variable_left_unbound_is_not_told_complete() {
    for text in LEFT_UNBOUND {
        let (rows, told) = told("", text);
        assert!(rows == 0 || told.starts_with("unsound;"), "{text}: {told}");
    }
}

#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn an_exists_reads_an_output_a_search_leaves_unbound_freely() {
    assert_eq!(told("", LEFT_UNBOUND[0]).0, 0);
}

#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn an_exists_reads_a_rank_a_later_search_leaves_unbound_freely() {
    assert_eq!(told("", LEFT_UNBOUND[1]).0, 0);
}

/// The value put in makes the search two statements, which bind `?g`: the row is certain.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn an_exists_over_a_statement_a_lateral_makes_of_a_search_is_told_complete() {
    let stored = ":b <http://www.bigdata.com/rdf/search#search> \"alpha\" .";
    let text = "SELECT ?g WHERE { VALUES ?l { :b } LATERAL { ?l bds:search \"alpha\", ?g .
        FILTER NOT EXISTS { :a :p ?g } } }";
    let (rows, told) = told(stored, text);
    assert!(rows == 1 && told.starts_with("complete;"), "{rows}, {told}");
}

/// Spec (SPARQL 1.1 §18.6, SEP-0006): a value put in from outside a `LATERAL` or an `EXISTS` holds
/// in an `EXISTS` inside it too. No node is known to have `:zz`, `:a` or `:b` as its `:p`.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn an_exists_inside_a_lateral_reads_the_value_put_in() {
    let text = "SELECT ?z ?n WHERE { VALUES ?z { :a :zz } LATERAL { ?n :p [] .
        FILTER NOT EXISTS { ?x :p ?z } } }";
    assert_eq!(told("", text).0, 2);
}

#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_not_exists_inside_a_not_exists_reads_the_value_put_in() {
    let text = "SELECT ?y WHERE { VALUES ?y { :b } FILTER NOT EXISTS { ?n :p [] .
        FILTER NOT EXISTS { :a :p ?y } } }";
    assert_eq!(told("", text).0, 0);
}

#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn an_exists_inside_an_exists_reads_the_value_put_in() {
    let text = "SELECT ?y WHERE { VALUES ?y { :b } FILTER EXISTS { ?n :p [] .
        FILTER EXISTS { :a :p ?y } } }";
    assert_eq!(told("", text).0, 0);
}

/// Spec (docs/design/ql-rewriting.md §2, docs/ops/http-api.md, Full-text search): a call takes its
/// list, whose blank nodes are no statement's, also where a `LATERAL` completes it: the label used
/// again beyond a `VALUES` or a `BIND` is the other pattern's own, and `:a` has an anonymous `:p`.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_label_on_the_list_of_a_call_a_lateral_completes_is_free_elsewhere() {
    let text = "SELECT ?x ?y WHERE { VALUES ?w { \"alpha\" } LATERAL { _:m rdf:first ?y ;
        rdf:rest rdf:nil ; text:query ?w . BIND(1 AS ?k) ?x :p _:m } }";
    assert_eq!(told("", text).0, 1);
}

#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_label_among_the_outputs_of_a_call_a_lateral_completes_is_free_elsewhere() {
    let text = "SELECT ?x ?y WHERE { VALUES ?w { \"alpha\" } LATERAL {
        (?y ?r ?o _:m) text:query ?w . VALUES ?k { 1 } ?x :p _:m } }";
    assert_eq!(told("", text).0, 1);
}

/// Spec (docs/design/ql-rewriting.md §2): a label on both sides of a `BIND` is one existential. The
/// `BIND` reads a rank that every hit has, whatever word the `LATERAL` puts in.
#[test]
fn a_label_across_a_bind_that_reads_a_rank_a_lateral_completes_is_one_existential() {
    let text = "SELECT ?x WHERE { VALUES ?w { \"alpha\" } LATERAL { ?l bds:search ?w ;
        bds:rank ?r . ?x :p _:m . BIND(BOUND(?x) && BOUND(?r) AS ?k) ?x :p _:m ; :rank ?r } }";
    assert_eq!(told(":a :rank 1 .", text).0, 1);
}

/// Spec (OWL 2 QL): where an axiom gives every individual a `:p`, two nodes with one anonymous `:p`
/// are the same node, however many hits either search has, and also where a search leaves its own
/// unbound (the second object of `bds:search`).
#[test]
fn two_searches_nodes_with_one_anonymous_successor_are_one_node() {
    let every = "owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
        owl:someValuesFrom owl:Thing ] .";
    let apart = ":a :label \"alpha\" . :b :label \"beta\" .";
    let several = ":a :label \"alpha\", \"beta\" . :b :label \"alpha\", \"beta\" .
        :c :label \"beta\" . :d :label \"alpha\" .";
    let two = "?x text:query \"alpha\" ; :p _:m . ?y text:query \"beta\" ; :p _:m";
    let mut wrong = Vec::new();
    for (data, pattern, rows) in [
        (apart, two, ""),
        (several, two, "(:a :a) (:b :b)"),
        (
            apart,
            "?x text:query \"alpha\" ; :p _:m . ?l bds:search \"beta\", ?y . ?y :p _:m",
            "(:a :a)",
        ),
        (
            apart,
            "?l bds:search \"beta\", ?y . ?y :p _:m . ?x text:query \"alpha\" ; :p _:m",
            "(:a :a)",
        ),
    ] {
        let world = World::new(&format!("{every} {data}"), &[]);
        for (route, got) in world.routes(&format!("SELECT ?x ?y WHERE {{ {pattern} }}"), true) {
            let got = got.map(|got| got.short());
            if !matches!(&got, Ok(got) if got.split_once("rows: ").is_some_and(|got| got.1 == rows))
            {
                wrong.push(format!("{route}: {got:?}, right {rows}: {pattern}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/design/ql-rewriting.md §2, docs/ops/http-api.md, Full-text search): a score belongs to
/// the node it is written on. `?z` has no search and `:s` no stored score, so there is no row, also
/// where the rewriting makes `?z` and the search's node one.
const SCORE_OF_ANOTHER: &str = "?x luc:idx \"alpha\" ; :p _:m . ?z :p _:m ; luc:score ?r";

#[test]
fn a_score_of_another_node_stays_its_own_where_a_lateral_gives_the_word() {
    let pattern = SCORE_OF_ANOTHER.replace("\"alpha\"", "?w");
    let text =
        format!("SELECT ?x ?z ?r WHERE {{ VALUES ?w {{ \"alpha\" }} LATERAL {{ {pattern} }} }}");
    assert_eq!(told(":s a :C .", &text).0, 0);
}

#[test]
fn a_score_of_another_node_stays_its_own_where_a_lateral_repeats_its_text() {
    let text = format!(
        "SELECT ?x ?z ?r WHERE {{ {{ {SCORE_OF_ANOTHER} }} UNION {{ VALUES ?z {{ :none }}
        LATERAL {{ ?q luc:idx \"none\" . ?z luc:score ?r }} }} }}"
    );
    assert_eq!(told(":s a :C .", &text).0, 0);
}

/// Spec (the same): each of two searches reads its own score, also where the rewriting makes their
/// nodes one. `:a` has a stored score too, which neither reads, so the two scores are equal.
#[test]
fn two_searches_of_one_node_each_read_their_own_score() {
    let stored = ":a :label \"alpha\" ; <http://www.ontotext.com/owlim/lucene#score> 7 .";
    let text = "SELECT ?x ?y WHERE { ?x luc:idx \"alpha\" ; luc:score ?r ; :p _:m .
        ?y luc:idx \"alpha\" ; luc:score ?t ; :p _:m . FILTER(sameTerm(?r, ?t)) }";
    assert_eq!(told(stored, text).0, 1);
}

/// Spec (the same): the score each of them reads is its own word's, whoever gives the words or the node.
/// `:a` has a stored score too, which neither reads.
#[test]
fn two_searches_of_one_node_read_the_scores_of_their_words() {
    let stored = ":a :label \"alpha\", \"beta gamma delta\" ; <http://www.ontotext.com/owlim/lucene#score> 7 .
        :a rdf:first :q . :c :label \"beta\" .";
    let score = |word: &str| {
        let text = format!("SELECT ?r {{ :a luc:idx \"{word}\" ; luc:score ?r }}");
        read(stored, &text).0.concat()
    };
    let right = [[score("alpha"), score("beta")].concat()];
    assert!(
        right[0].len() == 2 && right[0][0] != right[0][1],
        "{right:?}"
    );
    for (outside, one, two) in [
        ("", "\"alpha\"", "\"beta\""),
        (
            "VALUES (?w ?v) { (\"alpha\" \"beta\") } LATERAL",
            "?w",
            "?v",
        ),
        (
            "VALUES (?w ?v ?y) { (\"alpha\" \"beta\" :a) } LATERAL",
            "?w",
            "?v",
        ),
    ] {
        let text = format!(
            "SELECT ?r ?t {{ {outside} {{ ?x luc:idx {one} ; luc:score ?r ; :p _:m .
            ?y luc:idx {two} ; luc:score ?t ; :p _:m }} }}"
        );
        assert_eq!(read(stored, &text).0, right, "{text}");
    }
    // A value for `?y` in another part of the query is none here.
    let text = "SELECT ?r ?t { { ?x luc:idx \"alpha\" ; luc:score ?r ; :p _:m .
        ?y luc:idx \"beta\" ; luc:score ?t ; :p _:m }
        UNION { VALUES ?y { :none } LATERAL { ?q luc:idx \"none\" . ?y luc:score ?r } } }";
    assert_eq!(read(stored, text).0, right, "{text}");
    // An `rdf:first` of the node itself makes it no list, nor does one without an `rdf:rest` a blank node.
    for text in [
        "SELECT ?r ?t { ?x luc:idx \"alpha\" ; luc:score ?r ; rdf:first ?q ; :p _:m .
            ?y luc:idx \"beta\" ; luc:score ?t ; :p _:m }",
        "SELECT ?r ?t { VALUES (?w ?v) { (\"alpha\" \"beta\") } LATERAL { :a :p _:m .
            _:h luc:idx ?w ; luc:score ?r ; rdf:first ?q ; :p _:m .
            _:i luc:idx ?v ; luc:score ?t ; rdf:first ?q ; :p _:m } }",
        // Nor is a name that gets a value, which the first node is made one with, the second search's.
        "SELECT ?r ?t { VALUES ?u { :a } LATERAL { ?u :p _:m .
            ?x luc:idx \"alpha\" ; luc:score ?r ; :p _:m . :a luc:idx \"beta\" ; luc:score ?t } }",
    ] {
        assert_eq!(read(stored, text).0, right, "{text}");
    }
}

/// Spec (the same: a score is a variable, and a list stands on blank nodes): `:a` is found and has an anonymous
/// `:p`, so it is every node of these patterns. Statements that a search doesn't read join as statements, what it
/// reads stays its own, and a solution outside that gives nothing changes nothing.
#[test]
fn a_search_beside_statements_of_its_own_predicates_finds_its_node() {
    let word = "luc:idx \"alpha\"";
    let list = "_:h rdf:first ?x ; rdf:rest rdf:nil";
    let scored = ":a <http://www.ontotext.com/owlim/lucene#score> :a .";
    let listed = ":a rdf:first :a ; rdf:rest rdf:nil .";
    let mut wrong = Vec::new();
    for (stored, outside, pattern) in [
        // A score with a blank node: the stored one, whose object is a node of the pattern too.
        (
            scored,
            "",
            format!("?y {word} ; :p _:m . ?x {word} ; luc:score _:s . _:s :p _:m"),
        ),
        (
            scored,
            "",
            format!("?x {word} ; luc:score _:s . _:s :p _:m . ?y {word} ; :p _:m"),
        ),
        (
            scored,
            "VALUES ?w { \"alpha\" } LATERAL",
            "?y luc:idx ?w ; :p _:m . ?x luc:idx ?w ; luc:score _:s . _:s :p _:m".to_owned(),
        ),
        // A list whose item comes from outside, and whose node is written beside it.
        (
            listed,
            "VALUES ?x { :a } LATERAL",
            format!("{list} ; {word} ; :p _:m . :a :p _:m ; luc:score ?r"),
        ),
        (
            "",
            "VALUES ?x { :a } LATERAL",
            format!("{list} ; {word} ; :p _:m . :a :p _:m ; luc:score ?r"),
        ),
        (
            "",
            "",
            format!("{list} ; {word} ; :p _:m . :a :p _:m . ?x luc:score ?r"),
        ),
        // An item of the search's node, which is a list's node of another search.
        (
            ":a rdf:first :b .",
            "VALUES ?w { \"alpha\" } LATERAL",
            format!(
                "?x luc:idx ?w ; rdf:first _:h . _:h rdf:first ?y ; rdf:rest rdf:nil ; {word} .
                ?y luc:score ?r ; :p _:m . :a :p _:m"
            ),
        ),
        // No value, and one, for the node of one search.
        (
            "",
            "VALUES ?x { UNDEF } LATERAL",
            format!("?x {word} ; luc:score ?r ; :p _:m . ?y {word} ; :p _:m"),
        ),
        (
            "",
            "VALUES ?x { UNDEF :a :b } LATERAL",
            format!("?x {word} ; luc:score ?r ; :p _:m . ?y {word} ; :p _:m"),
        ),
        // The predicate from outside: of a call beside a list, of a list's cell, of a score with a blank node.
        (
            "",
            "VALUES ?op { luc:idx } LATERAL",
            format!("?x {word} ; :p _:m . (?y) ?op \"alpha\" . ?y :p _:m"),
        ),
        (
            "",
            "VALUES ?op { text:query } LATERAL",
            format!("?y {word} ; :p _:m . ?x ?op (:label \"alpha\") ; :p _:m"),
        ),
        (
            "",
            "VALUES ?op { rdf:first } LATERAL",
            format!("?y {word} ; :p _:m . _:h ?op ?x ; rdf:rest rdf:nil ; {word} . ?x :p _:m"),
        ),
        (
            scored,
            "VALUES ?op { luc:score } LATERAL",
            format!("?y {word} ; :p _:m . ?x {word} ; ?op _:s . _:s :p _:m"),
        ),
    ] {
        let more = format!(":a :label \"alpha\" . {stored}");
        let text =
            format!("SELECT DISTINCT ?x {{ {outside} {{ {pattern} }} FILTER(sameTerm(?x, :a)) }}");
        let (got, told) = told(&more, &text);
        if got != 1 {
            wrong.push(format!("{got} rows, right 1, {told}: {text} {stored}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (docs/ops/http-api.md, `bds:rank`; SPARQL 1.1 §17.4.1.8): of two ranks the last is given, so `?y` has a value
/// only where a statement gives it one. A condition that holds it to `?x` then drops the row, or asks nothing of it.
#[test]
fn a_condition_on_an_output_left_empty_gives_it_no_value() {
    let stored = ":s :q :s, :b .";
    let found = "?l bds:search \"alpha\" ; bds:rank ?y, ?r . ?x :label ?l .";
    for (more, condition, right) in [
        ("", "!BOUND(?y) || sameTerm(?x, ?y)", 1),
        ("", "!BOUND(?y) || sameTerm(?y, ?x)", 1),
        ("", "sameTerm(?y, ?x)", 0),
        ("?x :q ?y .", "!BOUND(?y) || sameTerm(?y, ?x)", 1),
        ("?x :q ?y .", "sameTerm(?y, ?x)", 1),
        ("?x :q ?y .", "sameTerm(?y, :b)", 1),
        (
            "OPTIONAL { ?x :none ?y }",
            "!BOUND(?y) || sameTerm(?y, ?x)",
            1,
        ),
    ] {
        let text = format!("SELECT ?x ?y {{ {found} {more} FILTER({condition}) }}");
        assert_eq!(told(stored, &text).0, right, "{text}");
    }
}

/// Spec (the same: a list stands on blank nodes): `_:h` is a list of the search where the word is a literal, and a
/// node of the data where it is `:m`; only then has it a value, and is the `:a` that the axiom gives a `:p`.
#[test]
fn a_lists_node_is_held_to_another_only_where_a_statement_gives_it() {
    let stored =
        ":a <http://www.ontotext.com/owlim/lucene#idx> :m ; rdf:first :q ; rdf:rest rdf:nil .
        :n <http://www.ontotext.com/owlim/lucene#idx> :m ; rdf:first :r ; rdf:rest rdf:nil .";
    for (words, right) in [("\"alpha\"", 1), (":m", 1), ("\"alpha\" :m", 2)] {
        let text = format!(
            "SELECT ?w ?x {{ VALUES ?w {{ {words} }} LATERAL {{
            _:h rdf:first ?x ; rdf:rest rdf:nil ; luc:idx ?w ; :p _:m . :a :p _:m }} }}"
        );
        assert_eq!(told(stored, &text).0, right, "{text}");
    }
}

/// Spec (docs/ops/http-api.md, `text:query`'s and `luc:`'s lists): the fourth item of the first search is the graph,
/// which stays unbound, and the list goes on in the second search's. Neither finds the constant `:a`, which has the score
/// written on it, so that is a stored one, and none is stored.
#[test]
fn a_list_that_ends_in_another_searchs_list_leaves_its_node_the_name() {
    let text = "SELECT DISTINCT ?y { _:h rdf:first ?x ; rdf:rest _:i ; luc:idx \"alpha\" .
        _:i rdf:first ?s ; rdf:rest _:j . _:j rdf:first ?o ; rdf:rest _:l .
        _:l rdf:first ?y ; rdf:rest rdf:nil ; luc:idx \"alpha\" . ?y :p _:m . :a :p _:m ; luc:score ?r }";
    assert_eq!(told(":a :label \"alpha\" .", text).0, 0);
    let scored = ":a :label \"alpha\" ; <http://www.ontotext.com/owlim/lucene#score> 7 .";
    assert_eq!(told(scored, text).0, 1);
    // A score on that end alone makes no search begin there: it is a stored one of any node, and the graph's place
    // gives `?y` nothing.
    let text = "SELECT DISTINCT ?y { _:h rdf:first ?x ; rdf:rest _:i ; luc:idx \"alpha\" .
        _:i rdf:first ?s ; rdf:rest _:j . _:j rdf:first ?o ; rdf:rest _:l .
        _:l rdf:first ?y ; rdf:rest rdf:nil ; luc:score ?r . ?y :p _:m . :a :p _:m }";
    let scored = ":a :label \"alpha\" . :n <http://www.ontotext.com/owlim/lucene#score> 7 .";
    assert_eq!(told(scored, text).0, 1);
}

/// Spec (docs/ops/http-api.md, EXPLAIN: the steps that ran): beside a search that finds nothing no pattern is read, and
/// the plan says so. The answer has every column all the same.
#[test]
fn a_plan_says_that_nothing_is_read_beside_an_empty_search() {
    let world = World::new(&format!("{}:s :p :o .", restrictions(AXIOMS)), AXIOMS);
    let text = "SELECT * { ?x luc:idx \"nothing\" ; :p ?o . ?s :p ?y }";
    let (query, snapshot) = (parse(text).unwrap(), world.data.snapshot());
    let plan = nrese_sparql::explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    let steps: Vec<_> = plan.steps.iter().map(|s| (&*s.operator, s.rows)).collect();
    assert!(steps.contains(&("not read", 0)), "{steps:?}");
    assert!(
        !steps.iter().any(|(operator, _)| operator.contains("join")),
        "{steps:?}"
    );
    let answer = evaluate(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert_eq!(
        (answer.header, answer.rows.len()),
        (names(&["?x", "?o", "?s", "?y"]), 0)
    );
}

/// Spec (docs/design/ql-rewriting.md §3): a plan shows which names the rewriting made one, and nothing of how evaluation
/// knows its conditions.
#[test]
fn a_plan_shows_the_names_made_one_as_a_query_writes_it() {
    let data = format!(
        "{}:a a :C ; :label \"alpha\", \"beta\" .",
        restrictions(AXIOMS)
    );
    let world = World::new(&data, AXIOMS);
    let two = "?x luc:idx \"alpha\" ; :p _:m . ?y luc:idx \"beta\" ; luc:score ?r ; :p _:m";
    for text in [
        format!("SELECT ?x ?y {{ {two} }}"),
        format!("SELECT ?ok {{ BIND(EXISTS {{ {two} }} AS ?ok) }}"),
        format!("SELECT ?s {{ ?s :label ?l OPTIONAL {{ ?s :p ?o FILTER EXISTS {{ {two} }} }} }}"),
        format!("SELECT ?s {{ ?s :label ?l }} ORDER BY (EXISTS {{ {two} }})"),
    ] {
        let (query, snapshot) = (parse(&text).unwrap(), world.data.snapshot());
        let options = QueryOptions {
            ql: ql(true),
            ..QueryOptions::default()
        };
        let run = nrese_sparql::explain_query(&snapshot, &query, &options).unwrap();
        let planned = nrese_sparql::plan_query(&snapshot, &query, &options).unwrap();
        for plan in [format!("{:?}", run.steps), format!("{:?}", planned.steps)] {
            let named = ["sameTerm(?y, ?x)", "sameTerm(?x, ?y)"]
                .iter()
                .any(|names| plan.contains(names));
            assert!(named && !plan.contains("held"), "{text}: {plan}");
        }
    }
}

/// Spec (SPARQL 1.1 §18.6; docs/design/ql-rewriting.md §3): which triples are one search is what an `EXISTS` says with
/// the solution's values put in. `:a` has the word: where the value makes the call and the score one node, it is a
/// search with its score; where none is put in there are two, and the score is a stored one. Each solution is tested by
/// itself, in its place and as often as it comes, whether the query's text shows that it has a value or not.
#[test]
fn a_search_in_an_exists_has_the_nodes_of_each_solution() {
    let labels = ":a :label \"alpha\" . :c a :C ; :label \"alpha\" .";
    let stored = format!("{labels} :a <http://www.ontotext.com/owlim/lucene#score> 7 .");
    let one = "?z :p _:m ; luc:idx \"alpha\" . :a :p _:m ; luc:score ?r";
    let two = "?z :p _:m ; luc:idx \"alpha\" . ?y :p _:m ; luc:score ?r";
    let kinds =
        "VALUES (?k ?z ?y) { (1 :a :a) (2 :a UNDEF) (3 UNDEF :a) (4 UNDEF UNDEF) (5 :a :c) }";
    let mut wrong = Vec::new();
    for (data, pattern, outside, all, right) in [
        (
            labels,
            one,
            "VALUES (?k ?i) { (1 \"http://e/a\") (2 \"http://e/c\") } BIND(IRI(?i) AS ?z)",
            "1 2",
            "1",
        ),
        (
            labels,
            one,
            "VALUES ?k { 1 2 3 } OPTIONAL { VALUES (?k ?z) { (1 :a) (3 :c) } }",
            "1 2 3",
            "1",
        ),
        (
            labels,
            one,
            "{ SELECT ?k (SAMPLE(?s) AS ?z) { VALUES (?k ?s) { (1 :a) } } GROUP BY ?k }",
            "1",
            "1",
        ),
        (
            labels,
            one,
            "{ VALUES (?k ?z) { (1 :a) } } UNION { VALUES ?k { 2 } }",
            "1 2",
            "1",
        ),
        (
            labels,
            one,
            "VALUES (?k ?z) { (3 :a) (1 UNDEF) (2 :a) (3 :a) (4 :c) }",
            "3 1 2 3 4",
            "3 2 3",
        ),
        (
            labels,
            one,
            "VALUES (?k ?z) { (1 UNDEF) (2 UNDEF) }",
            "1 2",
            "",
        ),
        (labels, two, kinds, "1 2 3 4 5", "1"),
        (&stored, two, kinds, "1 2 3 4 5", "1 2 3 4"),
    ] {
        let left: Vec<&str> = right.split_whitespace().collect();
        let others = all
            .split(' ')
            .filter(|k| !left.contains(k))
            .collect::<Vec<_>>();
        for (exists, right) in [("EXISTS", &left), ("NOT EXISTS", &others)] {
            let text = format!("SELECT ?k {{ {outside} FILTER {exists} {{ {pattern} }} }}");
            let (rows, _) = read(data, &text);
            let got: Vec<String> = (rows.into_iter().flatten().flatten())
                .map(|term| match term {
                    Term::Literal(k) => k.value().to_owned(),
                    other => other.to_string(),
                })
                .collect();
            if got != *right {
                wrong.push(format!("{got:?}, right {right:?}: {text}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (the same): so it does in an `EXISTS` inside another, where the solution further out has the value: `:a` and only
/// `:a`, and none without one. However deep they stand: with a value at every level or none, and with both, where a
/// solution without one still has the next level's.
#[test]
fn a_search_further_in_has_the_node_of_the_solution_further_out() {
    let data = ":a :label \"alpha\" . :b a :C ; :label \"beta\" . :k1 :is :a . :k2 :is :b .";
    let search = "EXISTS { ?z :p _:m ; luc:idx \"alpha\" . :a :p _:m ; luc:score ?r }";
    let given = "OPTIONAL { ?k :is ?z }";
    let mut cases = Vec::new();
    for (rows, right) in [
        (":k1 :k2", 1),
        (":k1", 1),
        (":k2", 0),
        (":k1 :k3", 1),
        (":k3", 0),
    ] {
        for (between, right) in [("", right), ("NOT ", rows.split(' ').count() - right)] {
            cases.push((
                format!("SELECT ?k {{ VALUES ?k {{ {rows} }} {given} FILTER EXISTS {{ VALUES ?i {{ 1 }} FILTER {between}{search} }} }}"),
                right,
            ));
        }
    }
    let inner = "?z :p _:m ; luc:idx \"alpha\" . :a :p _:m ; luc:score ?r";
    cases.push((format!("SELECT ?z {{ VALUES ?z {{ :b UNDEF }} FILTER EXISTS {{ BIND(1 AS ?k) FILTER EXISTS {{ {inner} }} }} }}"), 0));
    cases.push((format!("SELECT ?z {{ VALUES ?z {{ :a :b }} FILTER EXISTS {{ BIND(1 AS ?k) FILTER EXISTS {{ {inner} }} }} }}"), 1));
    // The search names one subject only, and the pattern holds it to `:a`.
    let one = "?z :p _:m ; luc:idx \"alpha\" ; luc:score ?r . :a :p _:m";
    cases.push((format!("SELECT ?z {{ VALUES ?z {{ :a :b }} FILTER EXISTS {{ BIND(1 AS ?k) FILTER EXISTS {{ {one} }} }} }}"), 1));
    // Two names from outside that only a third, without a value, holds together; one level in it takes a fourth.
    let third =
        "?w :p _:m ; luc:idx \"alpha\" . ?z :p _:m ; luc:idx \"alpha\" . ?y :p _:m ; luc:score ?r";
    let fourth = "?w :p _:m ; luc:idx \"alpha\" . ?v :p _:m . ?z :p _:m ; luc:idx \"alpha\" . ?y :p _:m ; luc:score ?r";
    for (y, right) in [(":a", 1), (":b", 0)] {
        cases.push((format!("SELECT ?z {{ VALUES (?z ?y) {{ (:a {y}) }} FILTER EXISTS {{ VALUES ?i {{ 1 }} FILTER EXISTS {{ {third} }} }} }}"), right));
        cases.push((
            format!(
                "SELECT ?z {{ VALUES (?v ?z ?y) {{ (:a :a {y}) }} FILTER EXISTS {{ {fourth} }} }}"
            ),
            right,
        ));
    }
    for depth in [2, 5, 9] {
        for (values, right) in [
            ("UNDEF", 0),
            (":a", 1),
            (":b", 0),
            (":a UNDEF", 2),
            (":b UNDEF", 0),
        ] {
            let level = format!("VALUES ?z {{ {values} }} FILTER EXISTS {{ ");
            let text = format!(
                "SELECT ?z {{ {}{inner}{} }}",
                level.repeat(depth),
                " }".repeat(depth)
            );
            cases.push((text, right));
        }
    }
    let wrong: Vec<String> = (cases.iter())
        .map(|(text, right)| (told(data, text).0, right, text))
        .filter(|(rows, right, _)| rows != *right)
        .map(|(rows, right, text)| format!("{rows} rows, right {right}: {text}"))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §18.6): so it does for each solution of a `LATERAL`'s left side, however many there are.
#[test]
fn a_search_in_an_exists_has_its_node_for_each_of_many_solutions() {
    let numbers: String = (0..35).map(|i| format!("{i} ")).collect();
    let text = format!(
        "SELECT ?i ?j ?k {{ VALUES ?i {{ {numbers} }} VALUES ?j {{ {numbers} }} LATERAL {{
        VALUES (?k ?z) {{ (1 :a) (2 UNDEF) }} BIND(?i * 100 + ?j AS ?n)
        FILTER EXISTS {{ ?z :p _:m ; luc:idx \"alpha\" . :a :p _:m ; luc:score ?r }} }} }}"
    );
    assert_eq!(told(":a :label \"alpha\" .", &text).0, 35 * 35, "{text}");
}

/// Spec (docs/design/ql-rewriting.md §7: every path ends in a status): an `EXISTS` tests solutions with a value and without
/// one apart, down to a bound in one another. Twelve go past it, and a row may be missing, or under `NOT` one
/// too many: the answer is never told complete.
#[test]
fn an_answer_past_the_bound_on_solutions_tested_apart_is_not_told_complete() {
    let level = "VALUES ?z { :a UNDEF } FILTER EXISTS { ";
    let inner = "?z :p _:m ; luc:idx \"alpha\" . :a :p _:m ; luc:score ?r";
    for (not, all) in [("", 2), ("NOT ", 0)] {
        let first = level.replace("FILTER ", &format!("FILTER {not}"));
        let text = format!(
            "SELECT ?z {{ {first}{}{inner}{} }}",
            level.repeat(11),
            " }".repeat(12)
        );
        let (rows, told) = told(":a :label \"alpha\" .", &text);
        assert!(!told.starts_with("complete"), "{told}: {text}");
        assert!(
            rows == all || told.starts_with("unsound"),
            "{rows} rows, {told}: {text}"
        );
    }
}

/// Spec (docs/ops/config-reference.md, the query cache: it changes no answer): what such an answer may lack is not missing
/// from the answers after it, whose patterns stand in it.
#[test]
fn an_answer_past_that_bound_leaves_the_ones_after_it_whole() {
    let data = format!("{}:a a :C ; :label \"alpha\" .", restrictions(AXIOMS));
    let inner = "?z :p _:m ; luc:idx \"alpha\" . :a :p _:m ; luc:score ?r";
    // With `:a` put in, the score is the search's; without a value it is written for another node, so there is none.
    for (not, only, right) in [("", "FILTER(?u = 1)", [1, 2, 2, 2]), ("NOT ", "", [1; 4])] {
        let world = World::new(&data, AXIOMS);
        let rows = |around: usize| {
            let text = format!(
                "{PREFIXES}SELECT ?z {{ {} {{ SELECT ?z ?u {{ VALUES (?z ?u) {{ (:a 1) (UNDEF 2) }}
                FILTER {not}EXISTS {{ {inner} }} }} }} {only} {} }}",
                "VALUES ?z { :a UNDEF } FILTER EXISTS { ".repeat(around),
                " }".repeat(around)
            );
            let result = world.on.execute_query(&SparqlQueryRequest::all(text));
            solutions(&result.unwrap().payload).1.len()
        };
        rows(12);
        assert_eq!([0, 1, 2, 3].map(rows), right, "{not}EXISTS");
    }
}

/// Spec (docs/ops/http-api.md, Full-text search: a list is `rdf:first` and `rdf:rest` on blank nodes; its items are the node
/// found, its score, the literal and the graph): a search's list is one also where its predicates, or its end, come from
/// outside. Its first item is the node found, and no score of it goes to another one; what the search leaves without a
/// value, as the graph's place or an option it doesn't take, gets it from the rest of the pattern.
#[test]
fn a_searchs_list_may_have_its_predicates_from_outside() {
    let both = "VALUES (?f ?g) { (rdf:first rdf:rest) }";
    let end = "VALUES (?f ?g ?end) { (rdf:first rdf:rest rdf:nil) }";
    let options = "VALUES (?op ?o2) { (bds:maxRank bds:rank) }";
    let one = "_:h ?f ?x ; ?g rdf:nil ; luc:idx \"alpha\" . ?x :p _:m .";
    let two = "_:h ?f ?x ; ?g _:i ; luc:idx \"alpha\" . _:i ?f ?t ; ?g rdf:nil . ?x :p _:m .";
    let four = "_:h ?f ?x ; ?g _:i ; luc:idx \"alpha\" . _:i ?f ?s ; ?g _:j . _:j ?f ?o ; ?g _:k .
        _:k ?f ?y ; ?g rdf:nil . ?y :p _:m . :a :p _:m";
    let mut wrong = Vec::new();
    for (outside, pattern, right) in [
        (both, format!("{one} ?y :p _:m ; luc:score ?r"), 0),
        (both, format!("{two} ?y :p _:m ; luc:score ?r"), 0),
        (both, two.to_owned(), 1),
        (both, four.to_owned(), 1),
        (
            end,
            "_:h ?f ?x ; ?g ?end ; luc:idx \"alpha\" . ?x :p _:m . :a :p _:m ; luc:score ?r"
                .to_owned(),
            0,
        ),
        (
            "VALUES (?call ?op) { (bds:search bds:maxRank) }",
            "_:l ?call \"alpha\" ; ?op ?y . ?y :p _:m . :a :p _:m".to_owned(),
            1,
        ),
        (
            "VALUES (?call ?op ?word) { (bds:search bds:maxRank \"alpha\") }",
            "_:l ?call ?word ; ?op ?y . ?y :p _:m . :a :p _:m".to_owned(),
            1,
        ),
        (
            options,
            "_:l bds:search \"alpha\" ; ?op ?y ; ?o2 _:b . ?y :p _:m . :a :p _:m".to_owned(),
            1,
        ),
    ] {
        let text = format!("SELECT * {{ {outside} LATERAL {{ {pattern} }} }}");
        // There the old rewriting would write `:a` for the item, so it has to be found.
        let label = if outside == end {
            ":a :label \"alpha\" ."
        } else {
            ""
        };
        let rows = told(&format!(":s a :C . {label}"), &text).0;
        if rows != right {
            wrong.push(format!("{rows} rows, right {right}: {text}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §18.6; OWL 2 QL): every individual has a `:q`, `:a` too, whose value two solutions outside put in. A
/// search elsewhere in the query changes nothing of it.
#[test]
fn a_node_given_two_levels_out_has_what_every_individual_has() {
    let every = "owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :q ;
        owl:someValuesFrom owl:Thing ] .";
    for search in ["?l luc:idx \"alpha\" .", ""] {
        for (exists, right) in [("EXISTS", 1), ("NOT EXISTS", 0)] {
            let text = format!(
                "SELECT ?z {{ VALUES ?z {{ :a }} {search} FILTER EXISTS {{ VALUES ?k {{ 1 }}
                FILTER {exists} {{ ?z :q _:m }} }} }}"
            );
            assert_eq!(told(every, &text).0, right, "{text}");
        }
    }
}

/// Spec (OWL 2 RL, `owl:sameAs`; docs/design/ql-rewriting.md §2): `:b` is `:a`, so it has `:a`'s unnamed `:p`, also where
/// two solutions outside put it in, with a search elsewhere in the query and without one.
#[test]
fn a_node_given_two_levels_out_is_the_same_under_its_other_name() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.trig");
    let data = ":a a :C ; owl:sameAs :a, :b ; :label \"alpha\", \"beta\" .";
    let trig = format!("{TRIG_PREFIXES}{}{data}", restrictions(AXIOMS));
    std::fs::write(&file, trig).unwrap();
    let config = StoreConfig {
        ql_rewriting: nrese_store::QlRewritingMode::On,
        ..StoreConfig::in_memory()
    };
    let store = loaded(&file, config, Ruleset::Owl2Rl);
    store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
    let partner = "?z :p _:m . :a :p _:m";
    let scored = "?z :p _:m ; luc:idx \"alpha\" . :a :p _:m ; luc:score ?r";
    let between = "VALUES ?k { 1 } FILTER";
    for (outside, between, inner) in [
        ("?l luc:idx \"alpha\" .", between, partner),
        ("", between, partner),
        ("?l luc:idx \"alpha\" .", between, scored),
        ("", between, scored),
        ("", "", scored),
    ] {
        for (value, given) in [(":b", 1), (":a", 1), (":c", 0)] {
            // The old fault: without a call inside, the value further out isn't compared.
            if value == ":c" && inner == partner {
                continue;
            }
            for (exists, right) in [("EXISTS", given), ("NOT EXISTS", 1 - given)] {
                let test = match between {
                    "" => format!("{exists} {{ {inner} }}"),
                    between => format!("EXISTS {{ {between} {exists} {{ {inner} }} }}"),
                };
                let text = format!(
                    "{PREFIXES}SELECT DISTINCT ?z {{ VALUES ?z {{ {value} }} {outside} FILTER {test} }}"
                );
                let result = store.execute_query(&SparqlQueryRequest::all(text.clone()));
                let rows = solutions(&result.unwrap().payload).1.len();
                assert_eq!(rows, right, "{text}");
            }
        }
    }
    let two = "?z :p _:m ; luc:idx \"alpha\" . ?w :p _:m ; luc:score ?r";
    let calls = "?z :p _:m ; luc:idx \"alpha\" . ?w :p _:m ; luc:idx \"beta\"";
    let mut wrong = Vec::new();
    for (values, right) in [
        ("(:a :b)", 1),
        ("(:b :a)", 1),
        ("(:b :b)", 1),
        ("(:a :c)", 0),
    ] {
        for inner in [two, calls] {
            for test in [
                format!("{{ {inner} }}"),
                format!("{{ {between} EXISTS {{ {inner} }} }}"),
            ] {
                wrong.push((
                    format!(
                        "SELECT ?z ?w {{ VALUES (?z ?w) {{ {values} }} FILTER EXISTS {test} }}"
                    ),
                    right,
                ));
            }
        }
    }
    // The value stays the solution's own, by its name, for whatever else reads it.
    for (value, name, right) in [
        (":b", ":b", 1),
        (":b", ":a", 0),
        (":a", ":a", 1),
        (":a", ":b", 0),
    ] {
        for read in [format!("?z = {name}"), format!("STR(?z) = STR({name})")] {
            wrong.push((format!("SELECT ?z {{ VALUES ?z {{ {value} }} FILTER EXISTS {{ {scored} FILTER({read}) }} }}"), right));
        }
    }
    for value in [":a", ":b"] {
        wrong.push((format!("SELECT ?z {{ VALUES ?z {{ {value} }} FILTER EXISTS {{ SELECT ?z {{ {scored} }} OFFSET 1 }} }}"), 0));
    }
    wrong.retain(|(text, right)| {
        let request = SparqlQueryRequest::all(format!("{PREFIXES}{text}"));
        solutions(&store.execute_query(&request).unwrap().payload)
            .1
            .len()
            != *right
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/design/ql-rewriting.md §3): two searches whose nodes the rewriting makes one are joined on it, not hit
/// by hit: 1,000 hits each are a million pairs, some 40 MB, and the query may hold 8.
#[test]
fn two_searches_made_one_are_joined_on_their_node() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.trig");
    let hits = (0..1_000).map(|i| {
        format!(":h{i} a :C ; :label \"alpha {i}\", \"beta {i}\" ; :to :h1 ; :id {i} .\n")
    });
    let trig = format!(
        "{TRIG_PREFIXES}{}{}",
        restrictions(AXIOMS),
        hits.collect::<String>()
    );
    std::fs::write(&file, trig).unwrap();
    let config = StoreConfig {
        ql_rewriting: nrese_store::QlRewritingMode::On,
        process_memory_bytes: nrese_store::ProcessMemory::Bytes(0),
        total_query_memory_bytes: 8 << 20,
        ..StoreConfig::in_memory()
    };
    let store = loaded(&file, config, Ruleset::Owl2Ql);
    let two = "?x luc:idx \"alpha\" ; luc:score ?r ; :p _:m . ?y luc:idx \"beta\" ; :p _:m .";
    for text in [
        format!("SELECT DISTINCT ?x ?y {{ {two} }}"),
        format!(
            "SELECT DISTINCT ?x ?y {{ VALUES (?x ?y) {{ (UNDEF UNDEF) }} LATERAL {{ {two} }} }}"
        ),
        format!("SELECT * {{ {two} ?x :to ?t . ?z :to ?t . :h1 :p _:m }}"),
        "SELECT DISTINCT ?id { _:x luc:idx \"alpha\" ; :id ?id ; :p _:m . _:y luc:idx \"beta\" ; :p _:m }"
            .to_owned(),
    ] {
        let result = store.execute_query(&SparqlQueryRequest::all(format!("{PREFIXES}{text}")));
        let result = result.unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!(solutions(&result.payload).1.len(), 1_000, "{text}");
    }
}

/// Spec (docs/ops/http-api.md, Full-text search): where the word from outside is no literal, or none comes, a call
/// and its list are statements. `:n` has them and no `:p`, so its item is no answer, whatever stands before.
#[test]
fn a_list_whose_call_gets_no_word_is_read_on_a_node_with_the_property() {
    let stored =
        ":n <http://www.ontotext.com/owlim/lucene#idx> :m ; rdf:first :q ; rdf:rest rdf:nil .";
    for word in [":m", "UNDEF"] {
        for before in ["", "?y luc:idx \"alpha\" ; luc:score ?r ; :p _:n ."] {
            let text = format!(
                "SELECT ?x {{ VALUES ?w {{ {word} }} LATERAL {{ {before}
                _:h rdf:first ?x ; rdf:rest rdf:nil ; luc:idx ?w ; :p _:m . :a :p _:m }} }}"
            );
            assert_eq!(told(&format!(":s a :C . {stored}"), &text).0, 0, "{text}");
            let stated = format!(":s a :C . {stored} :n :p :o . :a :p :o .");
            assert_eq!(told(&stated, &text).0, 1, "{text}");
        }
    }
}

/// Spec (the same, and docs/ops/config-reference.md, `reasoner.equality_answers`: canonical answers give equal
/// nodes one name): `?z` has no search and nothing a stored score, also where the names of two pairs that the
/// rewriting makes one are equal.
#[test]
fn a_score_stays_its_nodes_own_where_two_constants_get_one_name() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.trig");
    let data = ":b a :C ; owl:sameAs :c ; :label \"alpha\", \"beta\", \"gamma\" . :c a :C .";
    let trig = format!("{TRIG_PREFIXES}{}{data}", restrictions(AXIOMS));
    std::fs::write(&file, trig).unwrap();
    let mut found = Vec::new();
    for rules in [Ruleset::Owl2Ql, Ruleset::Owl2Rl] {
        let config = StoreConfig {
            ql_rewriting: nrese_store::QlRewritingMode::On,
            equality_compact: true,
            equality_canonical_answers: true,
            ..StoreConfig::in_memory()
        };
        let store = loaded(&file, config, rules);
        for score in ["", "; luc:score ?r"] {
            let text = format!(
                "{PREFIXES}SELECT * {{ :b luc:idx \"alpha\" ; :p _:m . ?z :p _:m {score} .
                :c luc:idx \"beta\" ; luc:score ?t ; :p _:n . ?y luc:idx \"gamma\" ; :p _:n }}"
            );
            let result = store.execute_query(&SparqlQueryRequest::all(text));
            found.push(solutions(&result.unwrap().payload).1.len());
        }
    }
    // Only the OWL 2 RL rules make `:b` and `:c` one: `:c` has no label of its own.
    assert_eq!(found, [0, 0, 1, 0]);
}

/// Spec (the same: a list is `rdf:first` and `rdf:rest` on blank nodes): a search's node with an `rdf:first` is
/// itself what the search finds, and what the statement names is another node, also where a value from outside
/// gives one of the two.
#[test]
fn a_node_with_an_item_is_no_list_beside_a_node_given_from_outside() {
    let stored = ":a <http://www.ontotext.com/owlim/lucene#score> 7 . :s rdf:first :a .";
    for node in ["?x", "_:h"] {
        let text = format!(
            "SELECT * {{ VALUES ?y {{ :a }} LATERAL {{ ?y :p _:m . ?z :p _:m ; luc:score ?t .
            {node} luc:idx \"alpha\" ; rdf:first ?q . ?q :p _:m }} }}"
        );
        assert_eq!(told(stored, &text).0, 1, "{text}");
    }
    // The score is the search's, and each of `:a` and `:s` has one anonymous `:p`.
    let text = "SELECT * { VALUES ?x { :s } LATERAL { ?x luc:idx \"alpha\" ; rdf:first ?q .
        :s luc:score ?r . ?a :p _:m . ?b :p _:m } }";
    assert_eq!(told(":s a :C ; rdf:first :q .", text).0, 2);
}

/// Spec (the same: a call without its word is no search): a call and a score that no word reaches are
/// statements, also where another part of the query writes the same call and gets a word there.
#[test]
fn a_call_that_no_word_reaches_is_a_statement_wherever_else_it_is_written() {
    let stored = ":s a :C ; <http://www.ontotext.com/owlim/lucene#idx> \"w\" ;
        <http://www.ontotext.com/owlim/lucene#score> 7 .";
    for node in ["?x", ":s"] {
        let text = format!(
            "SELECT * {{ {{ {node} luc:idx ?w ; :p _:m . ?z :p _:m ; luc:score ?r }}
            UNION {{ VALUES ?w {{ \"none\" }} LATERAL {{ {node} luc:idx ?w }} }} }}"
        );
        assert_eq!(told(stored, &text).0, 1, "{text}");
    }
}

/// Spec (the same): a value from outside for a node beside a search says nothing of the search's own node, but
/// that the two are one.
#[test]
fn a_node_given_from_outside_beside_two_searches_leaves_each_its_score() {
    let more = ":s a :C ; :label \"beta gamma delta\" ; :link :s . :c :label \"beta\" .";
    let score = read(more, "SELECT ?r { :s luc:idx \"beta\" ; luc:score ?r }").0;
    assert_eq!(score.len(), 1);
    for text in [
        "SELECT ?r { VALUES ?y { :s } LATERAL { ?y :p _:m . ?x luc:idx \"alpha\" ; :p _:m .
            :s luc:idx \"beta\" ; luc:score ?r } }",
        "SELECT ?r { VALUES (?w ?v) { (\"alpha\" \"beta\") } LATERAL { :s :p _:m .
            ?x luc:idx ?w ; :p _:m . ?y luc:idx ?v ; luc:score ?r ; :link ?x } }",
    ] {
        assert_eq!(read(more, text).0, score, "{text}");
    }
}

/// Statements with a search's predicates, which a search whose word is a literal doesn't read.
const STORED_CALLS: &str = ":n <http://www.ontotext.com/owlim/lucene#idx> :m ;
    <http://www.bigdata.com/rdf/search#search> :m .";

/// Spec (the same, and SPARQL 1.1 §18.6: an `EXISTS` holds for a solution or not): `:s` has a score by its
/// search and none stored, so no `?z` made one with it has one. Whether the word is written or a solution
/// outside gives it, for each row where the pattern draws, and whatever statements the store holds.
#[test]
fn a_score_of_another_node_stays_its_own_in_an_exists() {
    let mut wrong = Vec::new();
    for stored in ["", STORED_CALLS] {
        for (outside, word) in [("", "\"alpha\""), ("VALUES ?w { \"alpha\" }", "?w")] {
            for draw in ["", "BIND(RAND() AS ?drawn)", "FILTER(RAND() < 2)"] {
                for (exists, rows) in [("EXISTS", 0), ("NOT EXISTS", 1)] {
                    let text = format!(
                        "SELECT ?k {{ VALUES ?k {{ 1 }} {outside} FILTER {exists} {{
                        ?z :p _:m ; luc:score ?r . :s luc:idx {word} ; :p _:m . {draw} }} }}"
                    );
                    let (got, told) = told(&format!(":s a :C . {stored}"), &text);
                    if got != rows {
                        wrong.push(format!("{got} rows, right {rows}, {told}: {text} {stored}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (the same): two searches keep their own scores also where a `LATERAL` gives their words.
#[test]
fn two_searches_of_one_node_each_read_their_own_score_where_a_lateral_gives_the_word() {
    let stored = ":a :label \"alpha\" ; <http://www.ontotext.com/owlim/lucene#score> 7 .";
    for calls in ["", STORED_CALLS] {
        let text = "SELECT ?x ?y WHERE { VALUES ?w { \"alpha\" } LATERAL {
            ?x luc:idx ?w ; luc:score ?r ; :p _:m .
            ?y luc:idx ?w ; luc:score ?t ; :p _:m . FILTER(sameTerm(?r, ?t)) } }";
        assert_eq!(told(&format!("{stored} {calls}"), text).0, 1, "{calls}");
    }
}

/// Spec (docs/ops/http-api.md, Full-text search: a `LATERAL` puts values into a search; SEP-0006, the values
/// of the left side's solution stand for its variables on the right): where the value is the search's own node,
/// the pattern reads that node's score, and where it is another node, none.
#[test]
fn a_score_belongs_to_the_node_a_lateral_gives() {
    let mut wrong = Vec::new();
    for stored in ["", STORED_CALLS] {
        for (outside, node, rows) in [
            ("VALUES ?z { :s }", ":s", 1),
            ("VALUES ?z { :a }", ":s", 0),
            ("VALUES (?z ?x) { (:s :s) }", "?x", 1),
            ("VALUES (?z ?x) { (:a :s) }", "?x", 0),
            // The score's predicate comes from there too, or the search's word, beside its node or not.
            ("VALUES (?z ?score) { (:s luc:score) }", ":s", 1),
            ("VALUES (?z ?score) { (:a luc:score) }", ":s", 0),
            ("VALUES ?score { luc:score }", ":s", 0),
            ("VALUES (?z ?x ?w) { (:s :s \"alpha\") }", "?x", 1),
            ("VALUES (?z ?x ?w) { (:a :s \"alpha\") }", "?x", 0),
        ] {
            let score = if outside.contains("?score") {
                "?score"
            } else {
                "luc:score"
            };
            let word = if outside.contains("?w") {
                "?w"
            } else {
                "\"alpha\""
            };
            let text = format!(
                "SELECT * {{ {outside} LATERAL {{ ?z :p _:m ; {score} ?r .
                {node} luc:idx {word} ; :p _:m }} }}"
            );
            let (got, told) = told(&format!(":s a :C . {stored}"), &text);
            if got != rows {
                wrong.push(format!("{got} rows, right {rows}, {told}: {text} {stored}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (the same): the score of a third node, which a value makes one with neither search's node as the query
/// writes them, though the rewriting makes one of them that very node, or the two searches' nodes one. And the
/// nodes of three names, two of them made one by the rewriting and the third by the value.
#[test]
fn a_score_of_a_third_node_is_no_search_s() {
    let mut wrong = Vec::new();
    for stored in ["", STORED_CALLS] {
        for (outside, pattern, rows) in [
            (
                "VALUES ?u { :s }",
                "?u luc:score ?r . ?x luc:idx \"alpha\" ; :p _:m . :s :p _:m",
                0,
            ),
            (
                "VALUES (?u ?w) { (:s \"alpha\") }",
                "?u luc:score ?r . ?x luc:idx ?w ; :p _:m . :s :p _:m",
                0,
            ),
            (
                "VALUES (?u ?x) { (:s :s) }",
                "?u luc:score ?r . ?x luc:idx \"alpha\" ; :p _:m . :s :p _:m",
                1,
            ),
            (
                "VALUES ?z { :s }",
                "?z :p _:m . ?x luc:idx \"alpha\" ; luc:score ?r ; :p _:m",
                1,
            ),
            (
                "VALUES (?x ?u) { (:s :s) }",
                "?x luc:idx \"alpha\" ; :p _:m . ?y luc:idx \"alpha beta\" ; :p _:m . ?u luc:score ?r",
                1,
            ),
            (
                "VALUES ?w { \"alpha\" }",
                "?x luc:idx ?w ; :p _:m . ?y :p _:m . ?z :p _:m ; luc:score ?r",
                0,
            ),
            // The predicate alone from outside: the score of the node it is written on.
            (
                "VALUES ?op { luc:score }",
                "?x luc:idx \"alpha\" ; :p _:m . ?z :p _:m ; ?op ?r",
                0,
            ),
            (
                "VALUES ?op { luc:score }",
                "?x luc:idx \"alpha\" ; ?op ?r ; :p _:m . ?z :p _:m",
                1,
            ),
        ] {
            let text = format!("SELECT * {{ {outside} LATERAL {{ {pattern} }} }}");
            let (got, told) = told(&format!(":s a :C . {stored}"), &text);
            if got != rows {
                wrong.push(format!("{got} rows, right {rows}, {told}: {text} {stored}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (docs/ops/http-api.md, Full-text search): what `bds:search` finds is a literal, so it is no node, and
/// what the store says of a node with that predicate is not found by it.
#[test]
fn a_literal_that_is_found_is_not_the_node_it_is_made_one_with() {
    let stored = ":a <http://www.bigdata.com/rdf/search#search> \"alpha\" .";
    for (outside, word, node) in [
        ("", "\"alpha\"", ":a"),
        ("VALUES ?w { \"alpha\" } LATERAL", "?w", ":a"),
        ("VALUES ?y { :a } LATERAL", "\"alpha\"", "?y"),
    ] {
        for pattern in [
            format!("?l bds:search {word} ; :p _:m . {node} :p _:m"),
            format!("{node} :p _:m . ?l bds:search {word} ; :p _:m"),
        ] {
            let text = format!("SELECT ?l {{ {outside} {{ {pattern} }} }}");
            assert_eq!(told(stored, &text).0, 0, "{text}");
        }
    }
}

/// Spec (OWL 2 QL: every individual has a `:p`, so any two may share one): a name that a branch uses for the
/// search's node and for another's is bound in all that the branch says of it, that it is an individual too.
#[test]
fn a_name_for_a_searchs_node_and_another_is_one_everywhere() {
    let every = "owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
        owl:someValuesFrom owl:Thing ] .";
    let world = World::new(&format!("{every} :b :label \"alpha\" ; :q 1 ."), &[]);
    let mut wrong = Vec::new();
    for (outside, word) in [("", "\"alpha\""), ("VALUES ?w { \"alpha\" } LATERAL", "?w")] {
        for pattern in [
            format!("?y :q ?v ; :p _:m . ?x luc:idx {word} ; :p _:m"),
            format!("?x luc:idx {word} ; :p _:m . ?y :q ?v ; :p _:m"),
        ] {
            let text = format!("SELECT ?x ?y WHERE {{ {outside} {{ {pattern} }} }}");
            for (route, got) in world.routes(&text, true) {
                let got = got.map(|got| got.short());
                if !matches!(&got, Ok(got) if got.ends_with("1 rows: (:b :b)")) {
                    wrong.push(format!("{route}: {got:?}, right (:b :b): {text}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (the same): two searches whose nodes are made one join there, where only the first has a score.
#[test]
fn two_searches_made_one_keep_the_score_of_the_first() {
    let stored = ":s :label \"beta\" ; a :C .";
    let score = read(stored, "SELECT ?r { :s luc:idx \"alpha\" ; luc:score ?r }").0;
    assert_eq!(score.len(), 1);
    for (outside, one, two) in [
        ("", "\"alpha\"", "\"beta\""),
        (
            "VALUES (?w ?v) { (\"alpha\" \"beta\") } LATERAL",
            "?w",
            "?v",
        ),
    ] {
        let text = format!(
            "SELECT ?r {{ {outside} {{ ?x luc:idx {one} ; luc:score ?r ; :p _:m .
            ?y luc:idx {two} ; :p _:m }} }}"
        );
        assert_eq!(read(stored, &text).0, score, "{text}");
        // The same with lists: the score of the first by its slot, that of the second by its option.
        let text = format!(
            "SELECT ?x ?y ?r ?t {{ {outside} {{ (?x ?r) luc:idx {one} . ?x :p _:m .
            (?y ?u) luc:idx {two} . ?y luc:score ?t ; :p _:m }} }}"
        );
        assert_eq!(told(stored, &text).0, 1, "{text}");
    }
}

/// Spec (docs/ops/http-api.md, Full-text search): a call reads its whole list, also where the list is the end of
/// another call's, whichever stands first and whichever has the option.
#[test]
fn two_searches_made_one_read_a_list_they_share() {
    // `_:l` is the list `(?y)`, the end of `(?x ?s ?o ?y)`, whose fourth item, the graph, stays unbound.
    let long =
        "_:h rdf:first ?x ; rdf:rest _:i ; luc:idx \"alpha\" . _:i rdf:first ?s ; rdf:rest _:j .
        _:j rdf:first ?o ; rdf:rest _:l .";
    let short = "_:l rdf:first ?y ; rdf:rest rdf:nil ; luc:idx \"alpha\" .";
    let mut wrong = Vec::new();
    for calls in [format!("{long} {short}"), format!("{short} {long}")] {
        for option in ["", "?x luc:score ?r .", "?y luc:score ?r ."] {
            let text = format!("SELECT * {{ {calls} {option} ?x :p _:m . ?y :p _:m }}");
            let (got, told) = told(":s a :C .", &text);
            if got != 1 {
                wrong.push(format!("{got} rows, right 1, {told}: {text}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (docs/design/ql-rewriting.md §2: two nodes that share an unnamed partner may be one): a search joins
/// with what is written of the node it is made one with, whichever of the two the query names, and each
/// variable gets the node.
#[test]
fn a_search_joins_what_is_written_of_the_node_it_is_made_one_with() {
    let mut wrong = Vec::new();
    for (pattern, rows) in [
        (
            "?x luc:idx \"alpha\" ; :p _:m . ?z :p _:m ; :label ?l",
            "(\"alpha\" :s :s)",
        ),
        (
            "?z :p _:m ; :label ?l . ?x luc:idx \"alpha\" ; :p _:m",
            "(\"alpha\" :s :s)",
        ),
        (
            "?x luc:idx \"alpha\" ; :p _:m . :s :p _:m BIND(:s AS ?z) BIND(1 AS ?l)",
            "(1 :s :s)",
        ),
        (
            "?x text:query \"alpha\" ; :p _:m . ?z :p _:m ; :label ?l",
            "(\"alpha\" :s :s)",
        ),
    ] {
        let data = format!(
            "{}:a a :C ; :label \"beta\" . :s a :C ; :label \"alpha\" .",
            restrictions(AXIOMS)
        );
        let world = World::new(&data, AXIOMS);
        for (route, got) in world.routes(&format!("SELECT ?l ?x ?z WHERE {{ {pattern} }}"), true) {
            let got = got.map(|got| got.short());
            if !matches!(&got, Ok(got) if got.split_once("rows: ").is_some_and(|got| got.1 == rows))
            {
                wrong.push(format!("{route}: {got:?}, right {rows}: {pattern}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/design/ql-rewriting.md §2, docs/ops/http-api.md, Full-text search): each node that a search finds
/// and that has a `:p` is a row, once: whether a statement gives the `:p`, the node's class, or both. Asked
/// again too, and whether the store keeps answers or not.
#[test]
fn a_node_found_by_a_search_is_one_row_however_it_has_its_property() {
    let data = ":stated :label \"rare one\" ; :p :n . :derived a :C ; :label \"rare two\" .
        :both a :C ; :label \"rare three\" ; :p :n . :neither :label \"rare four\" .";
    let trig = format!("{}{data}", restrictions(AXIOMS));
    let world = World::new(&trig, AXIOMS);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.trig");
    std::fs::write(&file, format!("{TRIG_PREFIXES}{trig}")).unwrap();
    let config = StoreConfig {
        ql_rewriting: nrese_store::QlRewritingMode::On,
        query_cache_bytes: 0,
        ..StoreConfig::in_memory()
    };
    let keeps_none = loaded(&file, config, Ruleset::Owl2Ql);
    let mut wrong = Vec::new();
    for pattern in [
        "?x text:query (:label \"rare\") ; :p _:m",
        "(?x ?r ?l) text:query (:label \"rare\") . ?x :p _:m",
        "?x text:query \"rare\" ; :p _:m",
        "?x luc:idx \"rare\" ; :p _:m",
        "?x luc:idx \"rare\" ; luc:score ?r ; :p _:m",
        "?x :label ?l . ?l bds:search \"rare\" . ?x :p _:m",
    ] {
        let text = format!("SELECT ?x WHERE {{ {pattern} }}");
        let mut got = Vec::new();
        for _ in 0..2 {
            got.extend(world.routes(&text, true));
            let request = SparqlQueryRequest::all(format!("{PREFIXES}{text}"));
            let answer = (keeps_none.execute_query(&request))
                .map(|r| solutions(&r.payload))
                .map(|(v, rows)| Answer::new(&v, rows))
                .map_err(|e| e.to_string());
            got.push(("no answers kept", answer));
        }
        for (route, got) in got {
            let got = got.map(|got| got.short());
            if got.as_deref() != Ok("[x] 3 rows: (:both) (:derived) (:stated)") {
                wrong.push(format!("{route}: {got:?}: {pattern}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/design/ql-rewriting.md §2, §3): beside a search, a statement about nodes nobody names only asks whether
/// there is one: each node found is a row for each stated `:p`, or once where only an axiom gives one, and none where
/// nothing does. What gives it isn't joined to the nodes found.
#[test]
fn a_statement_about_no_named_node_beside_a_search_is_asked_for_once() {
    let hits = ":x :label \"rare one\" . :y :label \"rare two\" .";
    let mut members: String = (0..9).map(|i| format!(":m{i} a :C . ")).collect();
    members.push_str(":m5 :q :z .");
    // The rows with one such statement, and with two; and where the two share their node, or a hit has the statement.
    for (data, one, two) in [
        (hits.to_owned(), 0, 0),
        (format!("{hits} {members}"), 2, 2),
        (
            format!("{hits} {members} :m0 :p :n . :m1 :p :n , :o ."),
            6,
            18,
        ),
    ] {
        let world = World::new(&format!("{}{data}", restrictions(AXIOMS)), AXIOMS);
        // Of one member alone, which only the axiom gives a `:p`.
        let of_one = if one > 0 { 2 } else { 0 };
        for (pattern, right) in [
            ("(?x ?r ?l) text:query (:label \"rare\") ; :p _:m", one),
            ("?x luc:idx \"rare\" . _:n :p _:m", one),
            ("?x luc:idx \"rare\" . _:n :p _:m . _:o :p _:k", two),
            ("?x luc:idx \"rare\" . _:n :p _:m ; :q _:k", of_one),
            ("?x luc:idx \"rare\" . _:n :p _:m ; :q+ _:k", of_one),
            ("?x luc:idx \"rare\" . ?n :p _:m . FILTER(?n = :m2)", of_one),
            ("?x luc:idx \"rare\" ; :p _:m", 0),
        ] {
            let text = format!("SELECT ?x {{ {pattern} }}");
            for (route, got) in world.routes(&text, true) {
                assert_eq!(got.unwrap().rows.len(), right, "{route}: {text}: {data}");
            }
            let count = format!("SELECT (COUNT(*) AS ?n) {{ {pattern} }}");
            let counted = format!("[n] 1 rows: ({right})");
            for (route, got) in world.routes(&count, true) {
                assert_eq!(got.unwrap().short(), counted, "{route}: {count}: {data}");
            }
            let options = QueryOptions {
                ql: ql(true),
                ..QueryOptions::default()
            };
            let (query, snapshot) = (parse(&text).unwrap(), world.data.snapshot());
            let plan = nrese_sparql::explain_query(&snapshot, &query, &options).unwrap();
            let most = plan.steps.iter().map(|s| s.rows as usize).max();
            assert!(
                !pattern.contains("text:query") || most <= Some(right.max(3)),
                "{text}: {:?}",
                plan.steps
            );
        }
    }
}

/// Spec (docs/design/ql-rewriting.md §2): a label on both sides of a `BIND` is one existential, also
/// where the `BIND` draws a value, which neither side reads.
#[test]
fn a_label_across_a_bind_that_draws_is_one_existential() {
    let text = "SELECT ?x WHERE { ?x :p _:m . BIND(RAND() AS ?k) ?x :p _:m }";
    assert_eq!(told("", text).0, 1);
}

/// The rows of `:a` and `:s` that `negation` leaves. `:a` has an anonymous `:p`, `:s` has none.
fn left_by(negation: &str) -> usize {
    let text = format!("SELECT ?x WHERE {{ VALUES ?x {{ :a :s }} {negation} }}");
    told("", &text).0
}

/// Spec (docs/design/ql-rewriting.md §2, §7; SPARQL 1.1 §8): a label beside a path that may take no
/// step is any node, an anonymous individual too, so the negation takes `:a` away.
#[test]
fn a_negation_reads_a_label_beside_a_path_as_one_existential() {
    let loops = "FILTER NOT EXISTS { _:m (:q*|:t*) _:m . ?x :p _:m }";
    let away = "MINUS { _:m :q* _:o . ?x :p _:m }";
    assert_eq!([loops, away].map(left_by), [1, 1]);
}

/// Spec (the same): so is one on both sides of a `BIND` that draws a value nobody reads.
#[test]
fn a_negation_reads_a_label_across_a_bind_that_draws_as_one_existential() {
    let text = "FILTER NOT EXISTS { :a :p _:m . BIND(RAND() AS ?k) ?x :p _:m }";
    assert_eq!(left_by(text), 1);
}

/// Spec (the same): and one that neither side of the `BIND` can leave.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_negation_reads_a_label_neither_side_of_a_bind_can_leave_as_one_existential() {
    let text = "MINUS { ?y :p _:m . BIND(?y AS ?x) ?x :p _:m }";
    assert_eq!(left_by(text), 1);
}

/// Spec (OWL 2 QL, docs/ops/http-api.md, Full-text search): every individual has a `:q`, and the
/// second object of `bds:search` binds nothing, so any individual may stand for it.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn an_output_a_search_leaves_unbound_may_be_any_individual() {
    let every = "owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :q ;
        owl:someValuesFrom owl:Thing ] .";
    let text = "SELECT ?l WHERE { ?l bds:search \"alpha\", ?x . ?x :q [] }";
    assert_eq!(told(every, text).0, 1);
}

/// Spec (docs/design/ql-rewriting.md §1): the rewriting reads the default graph. What it doesn't
/// read, a named graph's pattern or an aggregate's `EXISTS`, stays as it is written beside a
/// group that is rewritten: no `VALUES` in the query that runs, nor in the printed one.
#[test]
fn a_pattern_the_rewriting_does_not_read_stays_as_written() {
    let data = ":a a :C . :g { :b :p :n . :c :p :n . :u :q :v }";
    let world = World::new(&format!("{}{data}", restrictions(AXIOMS)), AXIOMS);
    let shared = "?x :p _:m . :u :q+ :v . ?y :p _:m";
    let options = QueryOptions {
        ql: ql(true),
        ..QueryOptions::default()
    };
    for text in [
        format!("SELECT ?x ?y WHERE {{ GRAPH :g {{ {shared} }} {{ ?n :p [] }} }}"),
        format!("SELECT (SUM(IF(EXISTS {{ {shared} }}, 1, 0)) AS ?s) WHERE {{ ?n :p [] }}"),
    ] {
        let query = parse(&text).unwrap();
        let snapshot = world.data.snapshot();
        let (runs, report) = nrese_sparql::prepare_ql_query(&snapshot, &query, &options).unwrap();
        assert!(report.is_some_and(|r| r.patterns > 0), "rewritten: {text}");
        assert!(!runs.to_string().contains("VALUES"), "{runs}");
        let printed = world
            .on
            .print_query(&format!("{PREFIXES}{text}"), PrintForm::Paths);
        if let Ok(Printed::Query { text, .. }) = printed {
            assert!(!text.contains("VALUES"), "{text}");
        }
    }
}

/// Spec: SPARQL 1.1 §18.5 Join, within a query's memory: a label on both sides of a path is one
/// existential, and only the triples connected with it are read together. Here the path joins
/// 6,000 `:big` triples on each side, none connected with the label: 3,000 answers in 64 MiB,
/// where the two sides read together make 36,000,000 pairs.
#[test]
fn a_shared_label_takes_only_the_triples_connected_with_it() {
    // `:C ⊑ ∃:p.⊤` and a `:C` without a `:p`: else there is nothing to rewrite.
    let mut nquads = "<http://e/k> <http://e/p> <http://e/q> .\n\
        <http://e/a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e/C> .\n\
        <http://e/C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> _:r .\n\
        _:r <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
        <http://www.w3.org/2002/07/owl#Restriction> .\n\
        _:r <http://www.w3.org/2002/07/owl#onProperty> <http://e/p> .\n\
        _:r <http://www.w3.org/2002/07/owl#someValuesFrom> \
        <http://www.w3.org/2002/07/owl#Thing> .\n"
        .to_owned();
    for i in 0..3000 {
        nquads.push_str(&format!(
            "<http://e/b{i}> <http://e/big> <http://e/m{i}> .\n\
             <http://e/m{i}> <http://e/l> <http://e/w{i}> .\n\
             <http://e/w{i}> <http://e/big> <http://e/d{i}> .\n"
        ));
    }
    let engine = engine(&nquads);
    let query =
        parse("SELECT DISTINCT ?b ?d WHERE { _:k :p ?q . ?b :big ?m . ?m :l+ ?w . ?w :big ?d . _:k :p ?r }")
            .unwrap();
    for as_written in [false, true] {
        let options = QueryOptions {
            ql: ql(true),
            as_written,
            resources: nrese_sparql::Resources {
                memory: nrese_exec::Envelope::new(Some(64 << 20), None),
                ..Default::default()
            },
            ..QueryOptions::default()
        };
        let (_, report) =
            nrese_sparql::prepare_ql_query(&engine.snapshot(), &query, &options).unwrap();
        assert!(report.is_some_and(|r| r.patterns > 0), "rewritten");
        let answer = evaluate(&engine.snapshot(), &query, &options)
            .unwrap_or_else(|e| panic!("as_written={as_written}: {e}"));
        assert_eq!(answer.rows.len(), 3000, "as_written={as_written}");
    }
}

/// Spec: SPARQL 1.1 §18.5 Join, within a query's memory: a search's node that the rewriting makes one
/// with `:s7` leaves the triples on the search's score with its one hit. They give 100 rows; read
/// without it, the nodes that share a hub make 200,000 pairs. So too where the search has 1,999 hits,
/// none of them `:s7`: no row.
#[test]
fn a_node_made_one_with_a_constant_leaves_the_other_triples_with_the_search() {
    let e = |name: &str| format!("<http://e/{name}>");
    let owl = "http://www.w3.org/2002/07/owl#";
    let mut nquads = format!(
        "{c} <http://www.w3.org/2000/01/rdf-schema#subClassOf> _:r .\n\
         _:r {TYPE} <{owl}Restriction> .\n_:r <{owl}onProperty> {p} .\n\
         _:r <{owl}someValuesFrom> <{owl}Thing> .\n{z} {p} {z} .\n",
        c = e("C"),
        p = e("p"),
        z = e("z"),
    );
    for i in 0..2000 {
        let (node, hub) = (e(&format!("s{i}")), e(&format!("h{}", i % 20)));
        let word = if i == 7 { "rare" } else { "common" };
        // The one hit's score is 1.
        let value = if i == 7 { 1 } else { i + 2 };
        nquads.push_str(&format!(
            "{node} {TYPE} {} .\n{node} {} \"{word}\" .\n{node} {} {hub} .\n{node} {} \
             \"{value}\"^^<http://www.w3.org/2001/XMLSchema#double> .\n",
            e("C"),
            e("label"),
            e("link"),
            e("value"),
        ));
    }
    let engine = engine(&nquads);
    let rare = "SELECT ?g ?t WHERE { :s7 :p _:m . ?g luc:idx \"rare\" ; luc:score ?r ; :p _:m .
            ?s :value ?r . ?s :link ?k . ?t :link ?k }";
    let common = "SELECT ?g ?t WHERE { :s7 :p _:m . ?g luc:idx \"common\" ; :p _:m ; :link ?k .
            ?t :link ?k }";
    let ways = [(rare, 100), (common, 0)];
    for (text, rows, as_written) in ways
        .iter()
        .flat_map(|&(t, n)| [(t, n, false), (t, n, true)])
    {
        let query = parse(text).unwrap();
        let options = QueryOptions {
            ql: ql(true),
            as_written,
            resources: nrese_sparql::Resources {
                memory: nrese_exec::Envelope::new(Some(4 << 20), None),
                ..Default::default()
            },
            ..QueryOptions::default()
        };
        let answer = evaluate(&engine.snapshot(), &query, &options)
            .unwrap_or_else(|e| panic!("as_written={as_written}: {e}: {text}"));
        assert_eq!(answer.rows.len(), rows, "as_written={as_written}: {text}");
    }
}

/// Spec: SPARQL 1.1 §18.6 (an `EXISTS` has the solution's values), within a query's memory: two names from outside for
/// a search's node are compared from the nodes found, however many others the store holds; each of those paired with
/// itself takes more than the query has. Also where the search finds nothing.
#[test]
fn two_names_from_outside_are_compared_from_the_nodes_found() {
    let e = |name: &str| format!("<http://e/{name}>");
    let owl = "http://www.w3.org/2002/07/owl#";
    let mut nquads = format!(
        "{c} <http://www.w3.org/2000/01/rdf-schema#subClassOf> _:r .\n\
         _:r {TYPE} <{owl}Restriction> .\n_:r <{owl}onProperty> {p} .\n\
         _:r <{owl}someValuesFrom> <{owl}Thing> .\n{a} {TYPE} {c} .\n{a} {label} \"alpha\" .\n\
         {b} <{owl}sameAs> {d} .\n{d} {author} {a} .\n{d} {editor} {a} .\n",
        c = e("C"),
        p = e("p"),
        a = e("a"),
        b = e("b"),
        d = e("d"),
        label = e("label"),
        author = e("author"),
        editor = e("editor"),
    );
    for i in 0..60_000 {
        nquads.push_str(&format!(
            "{} {} {} .\n",
            e(&format!("n{i}")),
            e("next"),
            e(&format!("n{}", i + 1))
        ));
    }
    let engine = engine(&nquads);
    for (word, rows) in [("alpha", 1), ("nowhere", 0)] {
        let text = format!(
            "SELECT ?d {{ ?d :author ?z ; :editor ?y
            FILTER EXISTS {{ ?z :p _:m ; luc:idx \"{word}\" . ?y :p _:m ; luc:score ?r }} }}"
        );
        let options = QueryOptions {
            ql: ql(true),
            resources: nrese_sparql::Resources {
                memory: nrese_exec::Envelope::new(Some(2 << 20), None),
                ..Default::default()
            },
            ..QueryOptions::default()
        };
        let answer = evaluate(&engine.snapshot(), &parse(&text).unwrap(), &options)
            .unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(answer.rows.len(), rows, "{text}");
    }
}

/// Spec (docs/ops/http-api.md, Full-text search: what a search binds; OWL 2 QL): two names that share an anonymous
/// `:p` are one node, so one that the search gives no value has the other's, also where a `LATERAL` or an `EXISTS`
/// puts that in: an IRI, or a blank node.
#[test]
fn a_name_a_search_leaves_empty_has_the_value_put_in_for_its_node() {
    let every = "owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
        owl:someValuesFrom owl:Thing ] . :a :label \"alpha\" . :b :label \"beta\" .";
    let blank = "_:n a :C ; :label \"gamma\" .";
    let option = "_:l bds:search \"alpha\" ; bds:maxRank ?y . ?y :p _:m";
    let mut wrong = Vec::new();
    for (data, text) in [
        (
            every,
            "SELECT DISTINCT ?x ?y { VALUES ?x { :a } LATERAL {
            ?l bds:search \"beta\", ?y . ?y :p _:m . ?x text:query \"alpha\" ; :p _:m } }"
                .to_owned(),
        ),
        (
            every,
            format!(
                "SELECT DISTINCT ?z ?y {{ VALUES ?z {{ :a }} LATERAL {{
                {option} . ?z :p _:m ; luc:idx \"alpha\" }} }}"
            ),
        ),
        (
            every,
            format!(
                "SELECT ?z {{ VALUES ?z {{ :a }} FILTER EXISTS {{ SELECT ?z {{
                {option} . ?z :p _:m ; luc:idx \"alpha\" }} LIMIT 1 }} }}"
            ),
        ),
        (
            blank,
            "SELECT * { ?w :label \"gamma\" LATERAL { ?w :p _:m ; luc:idx \"gamma\" .
            _:l bds:search \"gamma\" ; bds:maxRank ?y . ?y :p _:m } }"
                .to_owned(),
        ),
    ] {
        let rows = told(data, &text).0;
        if rows != 1 {
            wrong.push(format!("{rows} rows: {text}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §18.5 Join, within a query's memory: a predicate from outside might make a search of its triple.
/// Where it makes none, two names for one node still join there: 3,000 statements whose nodes all have a `:p` take more
/// than the query has if each is paired with each.
#[test]
fn names_of_one_node_join_where_a_predicate_from_outside_makes_no_search() {
    let e = |name: &str| format!("<http://e/{name}>");
    let owl = "http://www.w3.org/2002/07/owl#";
    let mut nquads = format!(
        "{c} <http://www.w3.org/2000/01/rdf-schema#subClassOf> _:r .\n\
         _:r {TYPE} <{owl}Restriction> .\n_:r <{owl}onProperty> {p} .\n\
         _:r <{owl}someValuesFrom> <{owl}Thing> .\n{a} {TYPE} {c} .\n{u} {knows} {a} .\n{a} {knows} {u} .\n",
        c = e("C"),
        p = e("p"),
        a = e("a"),
        u = e("u"),
        knows = e("knows"),
    );
    for i in 0..3_000 {
        let (u, w, c) = (e(&format!("u{i}")), e(&format!("w{i}")), e("C"));
        nquads.push_str(&format!(
            "{u} {} {w} .\n{u} {TYPE} {c} .\n{w} {TYPE} {c} .\n",
            e("knows")
        ));
    }
    let engine = engine(&nquads);
    for (pattern, rows) in [
        ("?l ?op ?y . ?k ?op ?z . ?y :p _:m . ?z :p _:m", 3_001),
        ("?y ?op ?l . ?z ?op ?k . ?y :p _:m . ?z :p _:m", 3_001),
        ("?l ?op ?y . ?y :p _:m . :a :p _:m", 1),
    ] {
        let text = format!("SELECT * {{ VALUES ?op {{ :knows }} LATERAL {{ {pattern} }} }}");
        let options = QueryOptions {
            ql: ql(true),
            resources: nrese_sparql::Resources {
                memory: nrese_exec::Envelope::new(Some(8 << 20), None),
                ..Default::default()
            },
            ..QueryOptions::default()
        };
        let answer = evaluate(&engine.snapshot(), &parse(&text).unwrap(), &options)
            .unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(answer.rows.len(), rows, "{text}");
    }
}

/// Spec (docs/ops/http-api.md, Full-text search: what a search binds; a limited reader's answers come from the graphs they
/// may read): a value from outside is the node under its own name, also a property's that no statement has as subject or
/// object. A `sameAs` statement elsewhere changes no row, one in a graph the reader may not read included: nor where one
/// `EXISTS` stands in another, or two sides of a `MINUS` ask for the same node.
#[test]
fn a_same_as_statement_elsewhere_leaves_a_node_its_own_name() {
    let owl = "http://www.w3.org/2002/07/owl#";
    let data = format!(
        "<{owl}Thing> <http://www.w3.org/2000/01/rdf-schema#subClassOf> _:r .\n_:r {TYPE} <{owl}Restriction> .\n\
         _:r <{owl}onProperty> <http://e/p> .\n_:r <{owl}someValuesFrom> <{owl}Thing> .\n\
         <http://e/a> <http://e/label> \"alpha\" .\n<http://e/c> <http://e/label> \"beta\" .\n"
    );
    let same = format!("<http://e/k> <{owl}sameAs> <http://e/l>");
    let limited = nrese_sparql::GraphAccess {
        patterns: nrese_sparql::GraphPatterns {
            default_graph: true,
            ..Default::default()
        },
        inferred: true,
        ..Default::default()
    };
    let limited = Some(Arc::new(limited));
    let both = |b: &str| format!("?x text:query \"alpha\" ; :p {b} . :a :p {b} .");
    let (first, minus) = (both("_:m"), format!("MINUS {{ {} }}", both("_:n")));
    let inner = "EXISTS { ?x text:query \"beta\" ; :p _:n . :c :p _:n }";
    let deeper = |not: &str| format!("FILTER EXISTS {{ VALUES ?k {{ 1 }} FILTER {not} {inner} }}");
    let queries = [
        (
            ":label",
            "EXISTS",
            "(?s ?score ?lit ?x ?x2) text:query \"alpha\" . ?x :p _:m . ?x2 :p _:m".to_owned(),
            1,
        ),
        (":a", "EXISTS", format!("{first} FILTER {inner}"), 0),
        (":a", "EXISTS", format!("{first} FILTER NOT {inner}"), 1),
        (":a", "EXISTS", format!("{first} {}", deeper("")), 0),
        (":a", "EXISTS", format!("{first} {}", deeper("NOT")), 1),
        (":a", "EXISTS", format!("{first} {minus}"), 1),
        (":a", "NOT EXISTS", format!("{first} {minus}"), 0),
    ];
    let mut wrong = Vec::new();
    for (more, access) in [
        (String::new(), None),
        (String::new(), limited.clone()),
        (format!("{same} .\n"), None),
        (format!("{same} <http://e/closed> .\n"), None),
        (format!("{same} <http://e/closed> .\n"), limited),
    ] {
        let options = QueryOptions {
            ql: ql(true),
            access: access.clone(),
            ..QueryOptions::default()
        };
        let snapshot = engine(&format!("{data}{more}")).snapshot();
        for (x, exists, pattern, expected) in &queries {
            let query = format!(
                "SELECT ?x {{ VALUES (?x ?x2) {{ ({x} {x}) }} FILTER {exists} {{ {pattern} }} }}"
            );
            let rows = evaluate(&snapshot, &parse(&query).unwrap(), &options).map(|a| a.rows.len());
            if rows != Ok(*expected) {
                let limited = access.is_some();
                wrong.push(format!("{rows:?}, limited {limited}: {more}{query}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: a search's score is the one written on its own node. Two searches on two names keep theirs whatever the order
/// of their four statements, also where both names get one value: from outside, by a `BIND` or out of an `OPTIONAL`, in
/// a `LATERAL`, an `EXISTS` or joined, with the OWL 2 QL rewriting and without it, and where it makes the names one.
#[test]
fn two_searches_keep_their_scores_in_any_order_of_their_statements() {
    let owl = "http://www.w3.org/2002/07/owl#";
    let labels = [
        ("a", "alpha"),
        ("a", "beta gamma delta"),
        ("b", "alpha one two"),
        ("b", "beta"),
    ];
    let labels =
        labels.map(|(node, label)| format!("<http://e/{node}> <http://e/label> \"{label}\" .\n"));
    let snapshot = engine(&format!(
        "{}<{owl}Thing> <http://www.w3.org/2000/01/rdf-schema#subClassOf> _:r .\n_:r {TYPE} <{owl}Restriction> .\n\
         _:r <{owl}onProperty> <http://e/p> .\n_:r <{owl}someValuesFrom> <{owl}Thing> .\n",
        labels.concat()
    ))
    .snapshot();
    let ask = |text: &str, on: bool| {
        let options = QueryOptions {
            ql: ql(on),
            ..QueryOptions::default()
        };
        evaluate(&snapshot, &parse(text).unwrap(), &options).map(|a| a.rows)
    };
    let score = |node: &str, word: &str| {
        let rows = ask(
            &format!("SELECT ?r {{ {node} luc:idx \"{word}\" ; luc:score ?r }}"),
            false,
        );
        rows.unwrap().concat().concat()
    };
    let searches = [
        "?x luc:idx \"alpha\" .",
        "?x luc:score ?r .",
        "?y luc:idx \"beta\" .",
        "?y luc:score ?t .",
    ];
    let orders = (0..256).map(|n| [n % 4, n / 4 % 4, n / 16 % 4, n / 64]);
    let orders: Vec<[usize; 4]> = orders
        .filter(|order| (0..4).all(|i| order.contains(&i)))
        .collect();
    assert_eq!(orders.len(), 24);
    let (mut asked, mut wrong) = (0, Vec::new());
    for y in [":a", ":b"] {
        let (r, t) = (score(":a", "alpha"), score(y, "beta"));
        assert_eq!(r == t, y == ":b", "{r} and {t}");
        for (order, one) in orders
            .iter()
            .flat_map(|order| [(order, false), (order, true)])
        {
            // One nameless successor makes both names one node.
            let successor = if one { "?x :p _:m . ?y :p _:m" } else { "" };
            let pattern = format!("{} {successor}", order.map(|i| searches[i]).join(" "));
            let given = [
                format!("VALUES (?x ?y) {{ (:a {y}) }}"),
                format!("BIND(:a AS ?x) BIND({y} AS ?y)"),
                format!("OPTIONAL {{ BIND(:a AS ?x) BIND({y} AS ?y) }}"),
            ];
            for given in &given {
                let own = format!("FILTER(?r = {r} && ?t = {t})");
                for (query, exists) in [
                    (
                        format!("SELECT ?r ?t {{ {given} LATERAL {{ {pattern} }} }}"),
                        false,
                    ),
                    (format!("SELECT ?r ?t {{ {given} {{ {pattern} }} }}"), false),
                    (
                        format!("SELECT ?x {{ {given} FILTER EXISTS {{ {pattern} {own} }} }}"),
                        true,
                    ),
                ] {
                    for on in [false, true].into_iter().filter(|on| *on || !one) {
                        let mut right = vec![vec![r.clone(), t.clone()]];
                        if one && y == ":b" {
                            right.clear();
                        }
                        let found = ask(&query, on);
                        let same = match exists {
                            true => found.as_ref().is_ok_and(|rows| rows.len() == right.len()),
                            false => found.as_ref() == Ok(&right),
                        };
                        asked += 1;
                        if !same {
                            wrong
                                .push(format!("rewriting {on}: {found:?}, not {right:?}: {query}"));
                        }
                    }
                }
            }
        }
    }
    let first = &wrong[..wrong.len().min(6)];
    assert!(wrong.is_empty(), "{} of {asked}: {first:#?}", wrong.len());
}

const RECORDS: &str = include_str!("ql_pattern/records.txt");

/// Spec: the settings differential's QL records answer their oracle's rows, each on its
/// dataset under `C ⊑ ∃p1.⊤`.
#[test]
fn the_settings_differentials_ql_records_answer_their_rows() {
    let mut data: HashMap<&str, String> = HashMap::new();
    let mut records = Vec::new();
    let mut lines = RECORDS.lines().filter(|l| !l.starts_with('#'));
    while let Some(line) = lines.next() {
        if let Some(key) = line.strip_prefix("data ") {
            data.insert(
                key,
                lines
                    .by_ref()
                    .take_while(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        } else if let Some(head) = line.strip_prefix("record ") {
            records.push((head, lines.next().unwrap(), lines.next().unwrap()));
        }
    }
    let axioms = [("http://example.com/C", "http://example.com/p1")];
    let mut worlds: HashMap<&str, World> = HashMap::new();
    let mut reds = Reds::new();
    for (i, &(head, text, oracle)) in records.iter().enumerate() {
        let key = head
            .split(" | data ")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap();
        let world = worlds
            .entry(key)
            .or_insert_with(|| World::new(&data[key], &axioms));
        // The header: the oracle form's variables the query itself names.
        let header = world
            .expected(oracle, false, &names(&variables(text)))
            .header;
        let case = Case {
            id: format!("record-{i:03}"),
            text: text.to_owned(),
            oracle: oracle.to_owned(),
            header,
            carried: None,
        };
        judge(world, &case, &mut reds);
    }
    eprintln!("records: {}", records.len());
    compare(&["record-"], &reds);
}

/// A SERVICE endpoint that answers nothing and keeps the text it received.
struct Endpoint(Mutex<Vec<String>>);

impl ServiceClient for Endpoint {
    fn select(
        &self,
        _: &str,
        query: &str,
        _: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        self.0.lock().unwrap().push(query.to_owned());
        Ok(ServiceResults {
            variables: vec![],
            rows: vec![],
        })
    }
}

/// What a remote endpoint receives, natively and as written, the rewriting off and on: a
/// sequence path, and a blank node shared between a triple and a path, inside `SERVICE`.
const SENT: &[(&str, &str)] = &[
    (
        "SELECT ?x ?y WHERE { SERVICE <http://r/> { ?x :p/:q ?y } }",
        "SELECT * WHERE { ?x <http://e/p> _:__b0 . _:__b0 <http://e/q> ?y . }",
    ),
    (
        "SELECT ?x ?y WHERE { SERVICE <http://r/> { ?x :p _:m . _:m :q* ?y } }",
        "SELECT * WHERE { ?x <http://e/p> _:m . _:m (<http://e/q>)* ?y . }",
    ),
];

/// Spec (SPARQL 1.1 §18.6): `GRAPH ?g` evaluates its group graph by graph, so `?g` in it is the graph's name, and
/// a condition the user writes on it is asked of that name. `:g1 :q 1` stands in `:g2` only.
#[test]
fn a_condition_on_a_graphs_name_beside_a_search_is_asked_of_it() {
    let data = ":g1 { :s :label \"alpha\" } :g2 { :s :label \"alpha\" . :g1 :q 1 . :g2 :q 2 }";
    let world = World::new(&format!("{}{data}", restrictions(AXIOMS)), AXIOMS);
    for (names, right) in [
        ("?g, :g1", ""),
        ("?g, :g2", "(:g2 2)"),
        ("?x, :s", "(:g2 2)"),
    ] {
        let text = format!(
            "SELECT ?g ?v WHERE {{ GRAPH ?g {{ ?x luc:idx \"alpha\" . ?g :q ?v
            FILTER(sameTerm({names})) }} }}"
        );
        for on in [false, true] {
            for (route, got) in world.routes(&text, on) {
                let got = got
                    .unwrap_or_else(|e| panic!("{route}: {text}: {e}"))
                    .short();
                let rows = got.split_once("rows: ").expect("rows").1;
                assert_eq!(rows, right, "{route}, rewriting {on}: {text}");
            }
        }
    }
}

/// Spec (Federated Query §2.4, §4): `SERVICE ?ep` is asked at the endpoint the rest of the group gives. A condition
/// the user writes beside it changes neither that nor what is sent.
#[test]
fn a_condition_beside_a_search_and_a_service_changes_no_request() {
    let data = ":s :label \"alpha\" ; :at <http://r/> .";
    let world = World::new(&format!("{}{data}", restrictions(AXIOMS)), AXIOMS);
    for (on, as_written) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut asked = Vec::new();
        for condition in ["", "FILTER(sameTerm(?x, :s))"] {
            let endpoint = Arc::new(Endpoint(Mutex::new(Vec::new())));
            let options = QueryOptions {
                ql: ql(on),
                as_written,
                services: Some(Services(endpoint.clone() as Arc<dyn ServiceClient>)),
                ..QueryOptions::default()
            };
            let text = format!(
                "SELECT ?x ?v WHERE {{ ?x luc:idx \"alpha\" ; :at ?ep . SERVICE ?ep {{ ?x :q ?v }} {condition} }}"
            );
            let got = evaluate(&world.data.snapshot(), &parse(&text).unwrap(), &options);
            assert!(got.is_ok(), "{text} (rewriting {on}): {got:?}");
            asked.push(endpoint.0.lock().unwrap().join(" | "));
        }
        assert!(!asked[0].is_empty() && asked[0] == asked[1], "{asked:?}");
    }
}

/// Spec: a remote endpoint receives the `SERVICE` pattern's text as it does now.
#[test]
fn service_sends_its_pattern_as_it_does() {
    let world = World::new(&format!("{}{DATA}", restrictions(AXIOMS)), AXIOMS);
    let mut wrong = Vec::new();
    for &(text, sent) in SENT {
        for (on, as_written) in [(false, false), (false, true), (true, false), (true, true)] {
            let endpoint = Arc::new(Endpoint(Mutex::new(Vec::new())));
            let services = Some(Services(endpoint.clone() as Arc<dyn ServiceClient>));
            let options = QueryOptions {
                ql: ql(on),
                as_written,
                services,
                ..QueryOptions::default()
            };
            let _ = evaluate(&world.data.snapshot(), &parse(text).unwrap(), &options);
            let received = endpoint.0.lock().unwrap().join(" | ");
            if received != sent {
                wrong.push(format!(
                    "{text} (rewriting {on}, as written {as_written}): {received}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A SERVICE endpoint that is down.
struct Down;

impl ServiceClient for Down {
    fn select(
        &self,
        _: &str,
        _: &str,
        _: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        Err(QueryEvaluationError::Service("down".into()))
    }
}

/// Spec (SPARQL 1.1 §10.1, Federated Query §3): a `BIND` is evaluated for the solutions before it,
/// and a call in it that fails without `SILENT` fails the query, whatever stands after the `BIND`.
#[test]
fn a_call_in_a_bind_is_made_whatever_a_label_after_it_matches() {
    let world = World::new(&format!("{}{DATA}", restrictions(AXIOMS)), AXIOMS);
    let mut wrong = Vec::new();
    for (returned, asked, after) in [
        ("?x ?hit", ":b :check ?z", "_:m :nothing ?w ."),
        ("?x", ":b :check ?z", "_:m :nothing ?w ."),
        ("?x ?hit", "?x :check ?z", "_:m :nothing ?w ."),
        ("?x ?hit", ":b :check ?z", "_:m :q ?w ."),
    ] {
        let text = format!(
            "SELECT {returned} WHERE {{ ?x :q _:m .
            BIND(EXISTS {{ SERVICE <http://r/> {{ {asked} }} }} AS ?hit) {after}
            FILTER EXISTS {{ ?any :p [] }} }}"
        );
        for (on, as_written) in [(false, false), (false, true), (true, false), (true, true)] {
            let options = QueryOptions {
                ql: ql(on),
                as_written,
                services: Some(Services(Arc::new(Down))),
                ..QueryOptions::default()
            };
            let got = evaluate(&world.data.snapshot(), &parse(&text).unwrap(), &options);
            if !got.as_ref().is_err_and(|e| e.contains("SERVICE")) {
                wrong.push(format!(
                    "{text} (rewriting {on}, as written {as_written}): {got:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (docs/design/ql-rewriting.md §2): a `SERVICE` written as the vector search calls no
/// endpoint, so a label on both sides of a `BIND` beside it is one existential.
#[test]
fn a_vector_search_keeps_no_label_apart_at_a_bind() {
    let vector = "\"[1,0]\"^^<urn:nrese:vector:vector>";
    let data = format!("{}{DATA}:v :vec {vector} .", restrictions(AXIOMS));
    let world = World::new(&data, AXIOMS);
    let search =
        format!("SERVICE <urn:nrese:vector:search> {{ ?v <urn:nrese:vector:near> {vector} }}");
    for group in [
        format!("{search} ?x :p _:m . BIND(1 AS ?k) :a :p _:m ."),
        format!("?x :p _:m . BIND(EXISTS {{ {search} }} AS ?k) :a :p _:m ."),
    ] {
        let text = format!("SELECT ?x WHERE {{ {group} }}");
        for (route, got) in world.routes(&text, true) {
            let got = got.map(|got| got.short());
            assert!(
                got.as_ref().is_ok_and(|got| got.ends_with("rows: (:a)")),
                "{route}: {got:?}: {text}"
            );
        }
    }
}

/// Spec: a value that a `LATERAL` puts in is read as if it were written there (docs/ops/http-api.md, Full-text search), so
/// a search with two scores answers as the query with the values in it. And what is no search, a stored statement with a
/// predicate of the vocabulary, changes nothing between searches that have one score each. Each in any order.
#[test]
fn a_value_put_in_leaves_two_searches_the_scores_they_have_with_it_written() {
    let luc = "http://www.ontotext.com/owlim/lucene#";
    let labels = [("a", "alpha"), ("a", "beta gamma delta"), ("b", "beta")];
    let labels =
        labels.map(|(node, label)| format!("<http://e/{node}> <http://e/label> \"{label}\" .\n"));
    let snapshot = engine(&format!(
        "{}<http://e/a> <{luc}snippet> <http://e/c> .\n<http://e/a> <{luc}idx> <http://e/c> .\n",
        labels.concat()
    ))
    .snapshot();
    let ask = |text: &str| {
        let query = parse(text).unwrap();
        let mut rows = evaluate(&snapshot, &query, &QueryOptions::default())
            .map(|a| a.rows)
            .unwrap();
        rows.sort();
        rows
    };
    let (x, y) = ("?x luc:idx \"alpha\" .", "?y luc:idx \"beta\" .");
    let (mut asked, mut wrong) = (0, Vec::new());
    for (statements, written) in [
        (vec![x, y, "?x luc:score ?r .", "?x luc:score ?t ."], true),
        (
            vec![
                x,
                y,
                "?x luc:score ?r .",
                "?y luc:score ?t .",
                "?x luc:score ?q .",
            ],
            true,
        ),
        (
            vec![
                x,
                y,
                "?x luc:score ?r .",
                "?y luc:score ?t .",
                "?x luc:snippet :c .",
            ],
            false,
        ),
        (
            vec![
                x,
                y,
                "?x luc:score ?r .",
                "?y luc:score ?t .",
                "?x luc:idx :c .",
            ],
            false,
        ),
    ] {
        let n = statements.len();
        for order in 0..n.pow(n as u32) {
            let order: Vec<usize> = (0..n).map(|i| order / n.pow(i as u32) % n).collect();
            if !(0..n).all(|i| order.contains(&i)) {
                continue;
            }
            let pattern: Vec<&str> = order.iter().map(|i| statements[*i]).collect();
            let pattern = pattern.join(" ");
            for node in [":a", ":b"] {
                let put_in = format!(
                    "SELECT ?r ?t {{ VALUES (?x ?y) {{ (:a {node}) }} LATERAL {{ {pattern} }} }}"
                );
                let right = match written {
                    true => pattern.replace("?x", ":a").replace("?y", node),
                    // By the names each has its own score, in whatever order.
                    false => format!("{x} ?x luc:score ?r . {y} ?y luc:score ?t .")
                        .replace("?x", ":a")
                        .replace("?y", node),
                };
                let (found, right) = (ask(&put_in), ask(&format!("SELECT ?r ?t {{ {right} }}")));
                asked += 1;
                if found != right {
                    wrong.push(format!("{found:?}, not {right:?}: {put_in}"));
                }
            }
        }
    }
    assert_eq!(asked, 2 * (24 + 3 * 120));
    let first = &wrong[..wrong.len().min(6)];
    assert!(wrong.is_empty(), "{} of {asked}: {first:#?}", wrong.len());
}

/// Spec: docs/design/ql-rewriting.md §7: an answer that may miss rows says so. In an `EXISTS` the values from outside decide
/// what a search asks for and whose a score is, unless the text says so; and as an `EXISTS` may stand under a negation, such an
/// answer is `unsound`.
#[test]
fn an_exists_with_a_score_that_isnt_written_on_its_search_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.trig");
    let data = ":a a :C ; :label \"alpha\" . :b :label \"beta\" .";
    let trig = format!("{TRIG_PREFIXES}{}{data}", restrictions(AXIOMS));
    std::fs::write(&file, trig).unwrap();
    let config = StoreConfig {
        ql_rewriting: nrese_store::QlRewritingMode::On,
        ..StoreConfig::in_memory()
    };
    let store = loaded(&file, config, Ruleset::Owl2Rl);
    store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
    let read = "BIND(STR(?z) AS ?zz) FILTER(?zz != \"http://e/b\")";
    let example = format!("?y :p _:m . ?z :p _:m ; luc:idx \"alpha\" . ?x luc:score ?r {read}");
    // The pattern of an `EXISTS`, and whether the answer says so; it may have other reasons, a list's or a number's.
    let (told, kept) = (true, false);
    let cases = [
        (example.clone(), told),
        (format!("?w luc:idx \"beta\" . {example}"), told),
        // A score on an IRI, or on a name that something else reads or that stands beside a node of its own.
        ("?z luc:idx \"alpha\" . :a luc:score ?r".to_owned(), told),
        (example.replace("STR(?z)", "CONCAT(STR(?z), STR(?x))"), told),
        (
            format!(":a :p _:m . ?x :p _:m ; luc:score ?r . ?y :p _:n . ?z :p _:n ; luc:idx \"alpha\" {read}"),
            told,
        ),
        // Two searches, which may be of one node: the score is the last one's.
        (":a luc:idx \"alpha\" . ?z luc:idx \"beta\" . ?x luc:score ?r FILTER(?r = 1)".to_owned(), told),
        ("?z luc:idx \"alpha\" . ?y luc:idx \"beta\" . ?x luc:score ?r , ?t".to_owned(), told),
        ("?z luc:idx \"alpha\" ; luc:score ?r . ?x luc:idx \"alpha\" ; luc:score ?t".to_owned(), told),
        // One name from each of two levels.
        (
            "VALUES ?v { :b } FILTER EXISTS { :a luc:idx \"alpha\" . :b luc:idx \"beta\" . ?x luc:score ?r . ?v luc:score ?t }".to_owned(),
            told,
        ),
        // Under a grouping, and on the right of a `MINUS`.
        (
            "{ SELECT ?z ?x { ?z luc:idx \"alpha\" . ?x luc:score ?r } GROUP BY ?z ?x HAVING(COUNT(*) = 1) }".to_owned(),
            told,
        ),
        ("?z :label ?l MINUS { ?z luc:idx \"alpha\" . ?x luc:score ?r }".to_owned(), told),
        // The other vocabularies, and a predicate that a value may make a search's.
        ("(?z ?s) text:query \"alpha\" . ?x luc:score ?r".to_owned(), told),
        ("?l bds:search \"alpha\" . ?z :label ?l . ?x bds:relevance ?r".to_owned(), told),
        ("?l bds:search \"alpha\" ; bds:rank ?r . ?m bds:search \"beta\" . ?z :label ?l , ?m".to_owned(), told),
        ("?z ?q \"alpha\" . ?x luc:score ?r".to_owned(), told),
        // A search whose word, limit or property is a name.
        (
            "?y :p _:m . ?z :p _:m ; luc:idx ?w ; luc:score ?r . BIND(STR(?z) AS ?zz) FILTER(?zz = STR(:a) && BOUND(?r))".to_owned(),
            told,
        ),
        ("?z luc:idx ?w".to_owned(), told),
        ("?z text:query ?w".to_owned(), told),
        ("?z text:query (:label ?w 10)".to_owned(), told),
        ("?z text:query (?q \"alpha\")".to_owned(), told),
        ("?l bds:search ?w . ?z :label ?l".to_owned(), told),
        ("?l bds:search \"alpha\" ; bds:maxRank ?k . ?z :label ?l".to_owned(), told),
        ("?z text:query (:label \"alpha\" 10)".to_owned(), kept),
        ("(?z ?s ?l) text:query (:label \"alpha\" 10 \"lang:en\") . ?z :label ?l".to_owned(), kept),
        ("?l bds:search \"alpha\" ; bds:maxRank 5 ; bds:matchAllTerms \"true\" . ?z :label ?l".to_owned(), kept),
        // On one node, or without a search or a score.
        ("?l bds:search \"alpha\" ; bds:relevance ?r ; bds:rank ?t . ?z :label ?l".to_owned(), kept),
        ("(?z ?s) text:query \"alpha\" . ?z :label ?l".to_owned(), kept),
        ("?l bds:search \"alpha\" . ?z :label ?l ; luc:idx \"alpha\" ; luc:score ?r".to_owned(), kept),
        ("?z luc:idx \"alpha\" ; luc:score ?r".to_owned(), kept),
        ("?z luc:idx \"alpha\" ; luc:idx \"beta\" ; luc:score ?r , ?t".to_owned(), kept),
        ("_:b luc:idx \"alpha\" ; luc:score ?r . ?z :label ?l".to_owned(), kept),
        ("?z luc:idx \"alpha\" . ?x luc:idx \"alpha\"".to_owned(), kept),
        ("?x luc:score ?r".to_owned(), kept),
    ];
    let mut wrong = Vec::new();
    let mut ask = |text: String, right: bool| {
        let result = store.execute_query(&SparqlQueryRequest::all(format!("{PREFIXES}{text}")));
        let told = result.unwrap().completeness.expect("a status").header();
        let says = told.contains("an EXISTS leaves to the values from outside");
        if says != right || says && !told.starts_with("unsound") {
            wrong.push(format!("told {says}, not {right}: {text}: {told}"));
        }
    };
    for (pattern, right) in cases {
        for frame in ["EXISTS", "NOT EXISTS"] {
            ask(
                format!(
                    "SELECT * {{ VALUES (?x ?y ?z) {{ (:a :a :a) }} FILTER {frame} {{ {pattern} }} }}"
                ),
                right,
            );
        }
    }
    // Outside an `EXISTS` no value comes from further out.
    ask(
        "SELECT * { ?z luc:idx \"alpha\" . ?x luc:score ?r }".to_owned(),
        kept,
    );
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
}
