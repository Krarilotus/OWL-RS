//! What the OWL 2 QL rewriting tells a reader limited to some graphs depends only on the
//! graphs it may read (docs/spec/reasoning-semantics.md, graph scope: a restricted reader's
//! status says nothing about graphs it can't read). Each case holds store A, the reader's
//! graphs alone, and store B, the same plus a graph the reader can't read, each loaded from
//! one TriG document under `owl2-ql`. The reader is a policy role that reads the default graph
//! only, with the inferences its graphs support. Blank-node labels are written `_:b`, since
//! each load names them anew.
//!
//! Each case is compared in two forms:
//! - **The same reader:** the limited reader on A and on B, on everything it is told: the
//!   rows, the status with every reason, the QL report, and EXPLAIN's status and QL block.
//! - **Against a reader of every graph:** the limited reader on B against a reader of every
//!   graph on A, on the rows, the reasons from the rewriting (source `ql`), the QL report and
//!   EXPLAIN's QL block. The rest differs by access alone, whatever the data, and isn't
//!   compared: under `owl2-ql` a reader shown the inferences its graphs support is told that
//!   it can't read every graph, so its answers may be incomplete; a reader of every graph is
//!   told the store's consistency; and EXPLAIN clears a limited reader's steps and rewrites.

use nrese_engine::Snapshot;
use nrese_rdf::NamedNodeRef;
use nrese_reasoner::rulesets::Ruleset;
use nrese_store::access::{
    AccessPolicy, AccessState, Change, DefaultGraphRight, Fallback, Inferred, Principal, RoleRule,
};
use nrese_store::{
    BulkLoadRequest, CancellationToken, GraphTarget, ReadScope, SerializedQueryResult,
    SolutionsResultFormat, SparqlQueryRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "@prefix : <http://e/> .\n\
                        @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                        @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
                        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";

const QUERY_PREFIXES: &str = "PREFIX : <http://e/> PREFIX owl: <http://www.w3.org/2002/07/owl#> ";

/// A store under `owl2-ql`, the QL settings at their defaults, loaded from the one TriG
/// document `data`, so a blank node is shared across its graphs.
fn store(data: &str) -> StoreService {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.trig");
    std::fs::write(&file, format!("{PREFIXES}{data}")).unwrap();
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: None,
        })
        .unwrap();
    store.rematerialise(Ruleset::Owl2Ql).unwrap();
    store.use_reasoning_rules(Some(Ruleset::Owl2Ql.into()));
    store
}

/// A principal whose one role reads the default graph only, under an enforced policy that
/// shows the inferences its graphs support.
fn reader() -> ReadScope {
    let admin = Principal {
        admin: true,
        ..Principal::default()
    };
    let mut state = AccessState::new("urn:nrese:");
    state
        .apply(
            &admin,
            Change::Import(AccessPolicy {
                default: Fallback::Deny,
                inferred: Inferred::Supported,
                roles: vec![RoleRule {
                    name: "reader".to_owned(),
                    read: Vec::new(),
                    write: Vec::new(),
                    deny: Vec::new(),
                    default_graph: DefaultGraphRight::Read,
                    service: false,
                }],
            }),
        )
        .unwrap();
    let principal = Principal {
        user: None,
        roles: ["reader".to_owned()].into_iter().collect(),
        admin: false,
    };
    let scope = ReadScope::of(state.view(&principal, "default").read);
    assert!(
        matches!(scope, ReadScope::Graphs(_)),
        "setup: the policy must restrict the reader"
    );
    scope
}

/// `text` with every blank-node label written `_:b`.
fn stable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '_' && chars.peek() == Some(&':') {
            out.push(chars.next().unwrap());
            out.push('b');
            while chars.peek().is_some_and(|c| c.is_ascii_alphanumeric()) {
                chars.next();
            }
        }
    }
    out
}

/// The sorted rows of `result`.
fn rows(result: &SerializedQueryResult) -> String {
    let mut rows: Vec<String> = String::from_utf8(result.payload.clone())
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    rows.sort();
    format!("rows: {rows:?}\n")
}

/// The QL report of `result`: its counts, the bounds it reached, its status and reasons.
fn report(result: &SerializedQueryResult) -> String {
    let Some(report) = &result.ql else {
        return "ql report: none\n".to_owned();
    };
    let mut out = format!(
        "ql report: patterns {}, checks {}, witnesses {}, branches {}, atoms {}, limits {:?}\n",
        report.patterns,
        report.checks,
        report.witnesses,
        report.branches,
        report.atoms,
        report.limits
    );
    out += &format!("ql status: {}\n", report.completeness.header());
    for reason in &report.completeness.reasons {
        out += &format!("  ql reason [{}]: {}\n", reason.source, reason.text);
    }
    out
}

/// EXPLAIN's QL block of `query` for the reader of `request`.
fn explained_ql(store: &StoreService, request: &SparqlQueryRequest) -> String {
    match store
        .prepare_query(request)
        .and_then(|prepared| store.explain_query(&prepared, &CancellationToken::new()))
    {
        Ok(explained) => format!(
            "explain ql: {:?}\n",
            explained.ql.as_ref().map(|r| (
                r.patterns,
                r.witnesses,
                r.branches,
                r.atoms,
                r.limits.clone(),
                r.completeness.header()
            ))
        ),
        Err(error) => format!("explain refused: {error:?}\n"),
    }
}

fn request(query: &str, scope: ReadScope) -> SparqlQueryRequest {
    let text = format!("{QUERY_PREFIXES}{query}");
    let mut request = SparqlQueryRequest::new(&text, scope);
    request.solutions_format = SolutionsResultFormat::Tsv;
    request
}

/// Everything the reader of `scope` is told of `query`: the rows, the status with every
/// reason, the QL report, and EXPLAIN's status and QL block.
fn told(store: &StoreService, query: &str, scope: ReadScope) -> String {
    let request = request(query, scope);
    let mut out = match store.execute_query(&request) {
        Ok(result) => {
            let mut out = rows(&result);
            match &result.completeness {
                Some(status) => {
                    out += &format!("status: {}\n", status.header());
                    for reason in &status.reasons {
                        out += &format!("  reason [{}]: {}\n", reason.source, reason.text);
                    }
                }
                None => out += "status: none\n",
            }
            out + &report(&result)
        }
        Err(error) => format!("refused: {error:?}\n"),
    };
    if let Ok(explained) = store
        .prepare_query(&request)
        .and_then(|prepared| store.explain_query(&prepared, &CancellationToken::new()))
    {
        out += &format!(
            "explain status: {:?}\n",
            explained.completeness.as_ref().map(|c| c.header())
        );
    }
    stable(&(out + &explained_ql(store, &request)))
}

/// What the rewriting tells the reader of `scope` of `query`, without what access alone
/// decides: the rows, the reasons from the rewriting (source `ql`), the QL report and
/// EXPLAIN's QL block.
fn told_by_the_rewriting(store: &StoreService, query: &str, scope: ReadScope) -> String {
    let request = request(query, scope);
    let out = match store.execute_query(&request) {
        Ok(result) => {
            let mut out = rows(&result);
            for reason in result
                .completeness
                .iter()
                .flat_map(|status| &status.reasons)
                .filter(|reason| reason.source == "ql")
            {
                out += &format!("  reason [ql]: {}\n", reason.text);
            }
            out + &report(&result)
        }
        Err(error) => format!("refused: {error:?}\n"),
    };
    stable(&(out + &explained_ql(store, &request)))
}

/// A case: the reader's graphs alone (A), the same with a graph it can't read (B), each one
/// TriG document, and the queries the reader asks.
struct Case {
    a: String,
    b: String,
    queries: &'static [&'static str],
}

impl Case {
    fn new(readable: &str, b: String, queries: &'static [&'static str]) -> Self {
        Self {
            a: readable.to_owned(),
            b,
            queries,
        }
    }

    /// The queries where the limited reader is told differently on A and on B, everything
    /// compared; each told text printed.
    fn same_reader(&self) -> Vec<String> {
        let (a, b) = (store(&self.a), store(&self.b));
        let mut differ = Vec::new();
        for query in self.queries {
            let (on_a, on_b) = (told(&a, query, reader()), told(&b, query, reader()));
            eprintln!(
                "=== the same reader; query: {query}\n--- A:\n{}\n--- B:\n{}\n\
                 --- the limited reader on A:\n{on_a}--- the limited reader on B:\n{on_b}",
                self.a, self.b
            );
            if on_a != on_b {
                differ.push((*query).to_owned());
            }
        }
        differ
    }

    /// The queries where the limited reader on B is told by the rewriting otherwise than a
    /// reader of every graph on A; each told text printed.
    fn against_every_graph(&self) -> Vec<String> {
        let (a, b) = (store(&self.a), store(&self.b));
        let mut differ = Vec::new();
        for query in self.queries {
            let on_a = told_by_the_rewriting(&a, query, ReadScope::All);
            let on_b = told_by_the_rewriting(&b, query, reader());
            eprintln!(
                "=== against a reader of every graph; query: {query}\n--- A:\n{}\n--- B:\n{}\n\
                 --- a reader of every graph on A:\n{on_a}--- the limited reader on B:\n{on_b}",
                self.a, self.b
            );
            if on_a != on_b {
                differ.push((*query).to_owned());
            }
        }
        differ
    }
}

const ON_C: &[&str] = &["SELECT ?x WHERE { ?x a :C }"];
const ON_C_AND_A: &[&str] = &["SELECT ?x WHERE { ?x a :C }", "SELECT ?x WHERE { ?x a :A }"];

/// The reader's graph types `:m` by a blank node `_:e`; the hidden graph gives `_:e`
/// `hidden`, which would make it a class expression.
fn hidden_on_a_blank_node(hidden: &str) -> Case {
    let readable = ":m a _:e .\n:public a :C .";
    Case::new(
        readable,
        format!("{readable}\n:closed {{ {hidden} }}"),
        ON_C,
    )
}

fn hidden_operator() -> Case {
    hidden_on_a_blank_node("_:e owl:onProperty :p .")
}

fn hidden_operator_and_filler() -> Case {
    hidden_on_a_blank_node("_:e owl:onProperty :p ; owl:someValuesFrom :D .")
}

/// Spec (graph scope): a statement in a graph the reader can't read, giving a blank node of
/// its own graph an operator, tells the reader nothing: the node is no class expression for
/// it.
#[test]
fn a_hidden_operator_on_a_readable_blank_node_changes_nothing_the_reader_is_told() {
    let differ = hidden_operator().same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_operator_on_a_readable_blank_node_tells_what_its_graphs_alone_tell() {
    let differ = hidden_operator().against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): an operator and its filler in a graph the reader can't read, on a
/// blank node of its own graph, tell the reader nothing.
#[test]
fn a_hidden_operator_and_filler_on_a_readable_blank_node_changes_nothing_the_reader_is_told() {
    let differ = hidden_operator_and_filler().same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_operator_and_filler_on_a_readable_blank_node_tells_what_its_graphs_alone_tell() {
    let differ = hidden_operator_and_filler().against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// The control: the operator is in the reader's graph, so `_:e` is a class expression in both
/// stores; only its filler is hidden.
fn hidden_filler() -> Case {
    let readable = ":m a _:e .\n_:e owl:onProperty :p .\n:public a :C .";
    Case::new(
        readable,
        format!("{readable}\n:closed {{ _:e owl:someValuesFrom :D . }}"),
        ON_C,
    )
}

/// Spec (graph scope): a filler in a graph the reader can't read, on a class expression of
/// its own graph, tells the reader nothing; the expression stays one.
#[test]
fn a_hidden_filler_of_a_readable_expression_changes_nothing_the_reader_is_told() {
    let differ = hidden_filler().same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_filler_of_a_readable_expression_tells_what_its_graphs_alone_tell() {
    let differ = hidden_filler().against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// The reader's graph holds `:C owl:intersectionOf (:A :B)`; the hidden graph gives the
/// list's first cell a second `rdf:rest`, `rdf:nil`, loaded after or before the reader's.
fn hidden_rest(hidden_first: bool) -> Case {
    let readable = ":C owl:intersectionOf _:l .\n_:l rdf:first :A ; rdf:rest _:l2 .\n\
                    _:l2 rdf:first :B ; rdf:rest rdf:nil .\n:x a :A , :B .";
    let hidden = ":closed { _:l rdf:rest rdf:nil . }";
    let b = if hidden_first {
        format!("{hidden}\n{readable}")
    } else {
        format!("{readable}\n{hidden}")
    };
    Case::new(readable, b, ON_C_AND_A)
}

/// Spec (graph scope): a second `rdf:rest` on a readable list cell, in a graph the reader
/// can't read and loaded after its own, cuts no list the reader reads.
#[test]
fn a_hidden_rest_loaded_last_changes_nothing_the_reader_is_told() {
    let differ = hidden_rest(false).same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_rest_loaded_last_tells_what_its_graphs_alone_tell() {
    let differ = hidden_rest(false).against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): a second `rdf:rest` on a readable list cell, in a graph the reader
/// can't read and loaded before its own, cuts no list the reader reads.
#[test]
fn a_hidden_rest_loaded_first_changes_nothing_the_reader_is_told() {
    let differ = hidden_rest(true).same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_rest_loaded_first_tells_what_its_graphs_alone_tell() {
    let differ = hidden_rest(true).against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// The reader's graph has a hazard of its own (a universal restriction) and no `:q`; the
/// hidden graph uses `:q`, which gives it a dictionary id.
fn hidden_query_predicate(query: &'static [&'static str]) -> Case {
    let readable = ":a a [ a owl:Restriction ; owl:onProperty :p ; owl:allValuesFrom :X ] .\n\
                    :b :r :c .";
    Case::new(
        readable,
        format!("{readable}\n:closed {{ :z :q :w . }}"),
        query,
    )
}

const ON_Q: &[&str] = &["SELECT ?x ?y WHERE { ?x :q ?y }"];
const ON_Q_PATH: &[&str] = &["SELECT ?x WHERE { ?x :q+ ?y }"];
const ON_R_THEN_Q: &[&str] = &["SELECT ?x WHERE { ?x :r ?y . ?y :q ?z }"];

/// Spec (graph scope): whether a query's predicate is used in a graph the reader can't read
/// tells the reader nothing, in a pattern on it.
#[test]
fn a_hidden_use_of_a_pattern_predicate_changes_nothing_the_reader_is_told() {
    let differ = hidden_query_predicate(ON_Q).same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_use_of_a_pattern_predicate_tells_what_its_graphs_alone_tell() {
    let differ = hidden_query_predicate(ON_Q).against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): whether a query's predicate is used in a graph the reader can't read
/// tells the reader nothing, in a property path on it.
#[test]
fn a_hidden_use_of_a_path_predicate_changes_nothing_the_reader_is_told() {
    let differ = hidden_query_predicate(ON_Q_PATH).same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_use_of_a_path_predicate_tells_what_its_graphs_alone_tell() {
    let differ = hidden_query_predicate(ON_Q_PATH).against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): whether a query's predicate is used in a graph the reader can't read
/// tells the reader nothing, in a join after a predicate it reads.
#[test]
fn a_hidden_use_of_a_joined_predicate_changes_nothing_the_reader_is_told() {
    let differ = hidden_query_predicate(ON_R_THEN_Q).same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_use_of_a_joined_predicate_tells_what_its_graphs_alone_tell() {
    let differ = hidden_query_predicate(ON_R_THEN_Q).against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// A fixed seed: the hidden graph mentions `owl:Thing`, which the reader's graph never does.
fn hidden_owl_thing() -> Case {
    let readable = ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
                    owl:someValuesFrom :B ] .\n:a a :A .";
    Case::new(
        readable,
        format!("{readable}\n:closed {{ :z :mentions owl:Thing . }}"),
        &[
            "SELECT ?x WHERE { ?x :p ?y . ?y a owl:Thing }",
            "SELECT ?x WHERE { ?x a owl:Thing }",
        ],
    )
}

/// Spec (graph scope): whether `owl:Thing` is mentioned in a graph the reader can't read
/// tells the reader nothing.
#[test]
fn a_hidden_mention_of_owl_thing_changes_nothing_the_reader_is_told() {
    let differ = hidden_owl_thing().same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_mention_of_owl_thing_tells_what_its_graphs_alone_tell() {
    let differ = hidden_owl_thing().against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// A fixed seed: the hidden graph holds the head of a list whose cells are in the reader's
/// graph.
fn hidden_list_head() -> Case {
    let readable = "_:l rdf:first :A ; rdf:rest _:l2 .\n_:l2 rdf:first :B ; rdf:rest rdf:nil .\n\
                    :x a :A , :B .\n:y a :C .";
    Case::new(
        readable,
        format!("{readable}\n:closed {{ :C owl:intersectionOf _:l . }}"),
        ON_C_AND_A,
    )
}

/// Spec (graph scope): a list head in a graph the reader can't read, over cells in its own,
/// tells the reader nothing.
#[test]
fn a_hidden_list_head_over_readable_cells_changes_nothing_the_reader_is_told() {
    let differ = hidden_list_head().same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_list_head_over_readable_cells_tells_what_its_graphs_alone_tell() {
    let differ = hidden_list_head().against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

const LIST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#List";
const PROPERTY: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property";
const ON_D: &[&str] = &["SELECT ?x WHERE { ?x a :D }"];

/// Two reserved names as the only members of the class expression `_:e`, in the order given,
/// over `_:e`'s definition and a member of its filler.
fn reserved_members(first: &str, second: &str) -> String {
    format!(
        "{first} a _:e .\n{second} a _:e .\n\
         _:e owl:onProperty :p ; owl:someValuesFrom :D .\n:x a :D ."
    )
}

/// The dictionary ids of `rdf:List` and `rdf:Property` in `store`.
fn ids(store: &StoreService) -> (u64, u64) {
    let snapshot: Snapshot = store.read_snapshot(None).unwrap();
    let id = |iri: &str| {
        snapshot
            .lookup(NamedNodeRef::new_unchecked(iri).into())
            .expect("an id")
            .raw()
    };
    (id(LIST), id(PROPERTY))
}

/// Spec (no order of dictionary ids changes what a reason says): for a reader of every
/// graph, two loads of the same statements, `rdf:List` first or `rdf:Property` first, which
/// swap the two names' ids, are told the same.
#[test]
fn the_order_of_reserved_members_changes_nothing_a_reader_of_every_graph_is_told() {
    let list_first = store(&reserved_members("rdf:List", "rdf:Property"));
    let property_first = store(&reserved_members("rdf:Property", "rdf:List"));
    let (a, b) = (ids(&list_first), ids(&property_first));
    assert!(
        a.0 < a.1 && b.1 < b.0,
        "setup: the two loads must swap the ids: {a:?}, {b:?}"
    );
    let differ: Vec<&str> = ON_D
        .iter()
        .filter(|query| {
            let on_a = told(&list_first, query, ReadScope::All);
            let on_b = told(&property_first, query, ReadScope::All);
            eprintln!("=== {query}\n--- rdf:List first:\n{on_a}--- rdf:Property first:\n{on_b}");
            on_a != on_b
        })
        .copied()
        .collect();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// The reader's graph holds `rdf:List` first; the hidden graph, loaded first, mentions
/// `rdf:Property`, which swaps the two names' ids.
fn hidden_reserved_mention() -> Case {
    let readable = reserved_members("rdf:List", "rdf:Property");
    let b = format!(":closed {{ rdf:Property :seen :g . }}\n{readable}");
    let (plain, hidden) = (store(&readable), store(&b));
    let (a, h) = (ids(&plain), ids(&hidden));
    assert!(
        a.0 < a.1 && h.1 < h.0,
        "setup: the hidden graph must swap the ids: {a:?}, {h:?}"
    );
    Case::new(&readable, b, ON_D)
}

/// Spec (graph scope, and no order of dictionary ids changes what a reason says): a graph the
/// reader can't read that mentions `rdf:Property` first, and so gives it the lower id, tells
/// the reader nothing.
#[test]
fn a_hidden_mention_of_a_reserved_member_changes_nothing_the_reader_is_told() {
    let differ = hidden_reserved_mention().same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_mention_of_a_reserved_member_tells_what_its_graphs_alone_tell() {
    let differ = hidden_reserved_mention().against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}
