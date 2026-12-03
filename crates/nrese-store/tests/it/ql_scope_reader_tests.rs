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
//!   graph on A, on the rows, the QL report's counts and bounds, and the reasons from the
//!   rewriting (source `ql`) in the result, the QL report and EXPLAIN's QL block. The rest
//!   differs by access alone, whatever the data, and isn't compared: under `owl2-ql` a reader
//!   shown the inferences its graphs support is told that it can't read every graph, so its
//!   answers may be incomplete (`rules`); a reader of every graph is told the store's
//!   consistency (`consistency`); both reach the status, the QL report's status line and
//!   EXPLAIN's status string, which are left out; a limited reader's rewriting never checks
//!   the data, so the QL report's `realised` and `checks` counts and the `ql` reason ending
//!   "literal evidence could not be checked over the data read" are left out; and EXPLAIN
//!   clears a limited reader's steps and rewrites.

use nrese_engine::{QuadPattern, ReadModel, Snapshot};
use nrese_rdf::NamedNodeRef;
use nrese_reasoner::rulesets::Ruleset;
use nrese_store::access::{
    AccessPolicy, AccessState, Change, DefaultGraphRight, Fallback, Inferred, Principal, RoleRule,
};
use nrese_store::{
    BulkLoadRequest, CancellationToken, GraphTarget, QlConsistency, QlRewritingMode, ReadScope,
    SerializedQueryResult, SolutionsResultFormat, SparqlQueryRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "@prefix : <http://e/> .\n\
                        @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                        @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
                        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";

const QUERY_PREFIXES: &str = "PREFIX : <http://e/> PREFIX owl: <http://www.w3.org/2002/07/owl#> ";

/// A store under `owl2-ql`, the QL settings at their defaults, loaded from the one TriG
/// document `data`, so a blank node is shared across its graphs.
fn store(data: &str) -> StoreService {
    loaded(data, Ruleset::Owl2Ql, StoreConfig::in_memory())
}

/// A store under `owl2-rl` with the QL rewriting on, loaded from the one TriG document `data`.
fn store_rl(data: &str) -> StoreService {
    let config = StoreConfig {
        ql_rewriting: QlRewritingMode::On,
        ..StoreConfig::in_memory()
    };
    loaded(data, Ruleset::Owl2Rl, config)
}

/// A store under `ruleset` and `config`, its rules registered, loaded from the one TriG
/// document `data`.
fn loaded(data: &str, ruleset: Ruleset, config: StoreConfig) -> StoreService {
    let store = StoreService::new(config).unwrap();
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
    store.rematerialise(ruleset).unwrap();
    store.use_reasoning_rules(Some(ruleset.into()));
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

/// The end of the reason a query's rewriting gives where it couldn't check the data, which a
/// limited reader's never does.
const UNCHECKED: &str = "literal evidence could not be checked over the data read";

/// Whether `reason` is the rewriting's own and doesn't follow from access alone.
fn by_the_rewriting(source: &str, text: &str) -> bool {
    source == "ql" && !text.ends_with(UNCHECKED)
}

/// The QL report of `result`: its counts, the bounds it reached, and its status and reasons;
/// with `rewriting_only`, its counts but the data checks, the bounds and its reasons from the
/// rewriting alone.
fn report(result: &SerializedQueryResult, rewriting_only: bool) -> String {
    let Some(report) = &result.ql else {
        return "ql report: none\n".to_owned();
    };
    let checks = if rewriting_only {
        String::new()
    } else {
        format!(", realised {}, checks {}", report.realised, report.checks)
    };
    let mut out = format!(
        "ql report: patterns {}{checks}, witnesses {}, branches {}, atoms {}, limits {:?}\n",
        report.patterns, report.witnesses, report.branches, report.atoms, report.limits
    );
    if !rewriting_only {
        out += &format!("ql status: {}\n", report.completeness.header());
    }
    for reason in &report.completeness.reasons {
        if !rewriting_only || by_the_rewriting(reason.source, &reason.text) {
            out += &format!("  ql reason [{}]: {}\n", reason.source, reason.text);
        }
    }
    out
}

/// EXPLAIN's QL block of `query` for the reader of `request`: its counts, the bounds and its
/// status; with `rewriting_only`, its counts, the bounds and its reasons from the rewriting
/// alone.
fn explained_ql(
    store: &StoreService,
    request: &SparqlQueryRequest,
    rewriting_only: bool,
) -> String {
    match store
        .prepare_query(request)
        .and_then(|prepared| store.explain_query(&prepared, &CancellationToken::new()))
    {
        Ok(explained) => match explained.ql.as_ref() {
            Some(r) => {
                let counts = (
                    r.patterns,
                    r.witnesses,
                    r.branches,
                    r.atoms,
                    r.limits.clone(),
                );
                if rewriting_only {
                    let reasons: Vec<&str> = (r.completeness.reasons.iter())
                        .filter(|reason| by_the_rewriting(reason.source, &reason.text))
                        .map(|reason| reason.text.as_str())
                        .collect();
                    format!("explain ql: {counts:?}, ql reasons {reasons:?}\n")
                } else {
                    format!("explain ql: {counts:?}, {}\n", r.completeness.header())
                }
            }
            None => "explain ql: none\n".to_owned(),
        },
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
            out + &report(&result, false)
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
    stable(&(out + &explained_ql(store, &request, false)))
}

/// What the rewriting tells the reader of `scope` of `query`, without what access alone
/// decides: the rows, the QL report's counts and bounds, and the reasons from the rewriting
/// (source `ql`) in the result, the QL report and EXPLAIN's QL block.
fn told_by_the_rewriting(store: &StoreService, query: &str, scope: ReadScope) -> String {
    let request = request(query, scope);
    let out = match store.execute_query(&request) {
        Ok(result) => {
            let mut out = rows(&result);
            for reason in result
                .completeness
                .iter()
                .flat_map(|status| &status.reasons)
                .filter(|reason| by_the_rewriting(reason.source, &reason.text))
            {
                out += &format!("  reason [ql]: {}\n", reason.text);
            }
            out + &report(&result, true)
        }
        Err(error) => format!("refused: {error:?}\n"),
    };
    stable(&(out + &explained_ql(store, &request, true)))
}

/// A case: the reader's graphs alone (A), the same with a graph it can't read (B), each one
/// TriG document, and the queries the reader asks.
struct Case {
    a: String,
    b: String,
    queries: &'static [&'static str],
    load: fn(&str) -> StoreService,
}

impl Case {
    fn new(readable: &str, b: String, queries: &'static [&'static str]) -> Self {
        Self {
            a: readable.to_owned(),
            b,
            queries,
            load: store,
        }
    }

    /// The queries where the limited reader is told differently on A and on B, everything
    /// compared; each told text printed.
    fn same_reader(&self) -> Vec<String> {
        let (a, b) = ((self.load)(&self.a), (self.load)(&self.b));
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
        let (a, b) = ((self.load)(&self.a), (self.load)(&self.b));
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

/// The reader's graph gives the cell of `:C owl:intersectionOf _:l` two `present` statements
/// and none of the other list property; the hidden graph holds a statement of `hidden`, the
/// other one, which only it gives a dictionary id (the `owl2-ql` rules intern neither).
fn hidden_other_list_property(present: &str, hidden: &str) -> Case {
    let readable = format!(":C owl:intersectionOf _:l .\n_:l {present} :A , :B .\n:x a :C .");
    let b = format!("{readable}\n:closed {{ :h {hidden} :z . }}");
    Case::new(&readable, b, ON_C)
}

/// Spec (graph scope): a statement of `rdf:rest` in a graph the reader can't read leaves the
/// reader's list of `rdf:first` statements read as its graphs alone have it.
#[test]
fn a_hidden_rest_beside_a_list_of_firsts_changes_nothing_the_reader_is_told() {
    let differ = hidden_other_list_property("rdf:first", "rdf:rest").same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_rest_beside_a_list_of_firsts_tells_what_its_graphs_alone_tell() {
    let differ = hidden_other_list_property("rdf:first", "rdf:rest").against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): likewise a hidden `rdf:first` beside a list of `rdf:rest` statements.
#[test]
fn a_hidden_first_beside_a_list_of_rests_changes_nothing_the_reader_is_told() {
    let differ = hidden_other_list_property("rdf:rest", "rdf:first").same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_first_beside_a_list_of_rests_tells_what_its_graphs_alone_tell() {
    let differ = hidden_other_list_property("rdf:rest", "rdf:first").against_every_graph();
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

const ON_A: &[&str] = &["SELECT ?x WHERE { ?x a :A }"];
const TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";

/// The dictionary id of the subjects of the asserted statements `?s predicate object` in
/// `store`, `object` given by its id.
fn subjects(store: &StoreService, predicate: &str, object: u64) -> Vec<u64> {
    let snapshot: Snapshot = store.read_snapshot(None).unwrap();
    let mut pattern = QuadPattern::all();
    pattern.predicate = snapshot.lookup(NamedNodeRef::new_unchecked(predicate).into());
    pattern.object = Some(nrese_engine::TermId::from_raw(object));
    snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &pattern)
        .map(|quad| quad.subject.raw())
        .collect()
}

/// The dictionary id of the IRI `iri` in `store`.
fn iri(store: &StoreService, iri: &str) -> u64 {
    let snapshot: Snapshot = store.read_snapshot(None).unwrap();
    snapshot
        .lookup(NamedNodeRef::new_unchecked(iri).into())
        .expect("an id")
        .raw()
}

/// The one subject of the asserted `?s predicate <object>` in `store`.
fn subject_of(store: &StoreService, predicate: &str, object: &str) -> u64 {
    let found = subjects(store, predicate, iri(store, object));
    assert_eq!(found.len(), 1, "setup: one subject of {predicate} {object}");
    found[0]
}

/// The class expression `_:e` (`∀:p.:X`, an `owl2-rl` superclass) with two members: `_:y`,
/// and `_:c1`, the first cell of the list of `:C owl:intersectionOf (:A :B)`. The member
/// statement given first names its blank node first.
fn cell_member(cell_first: bool) -> String {
    let members = if cell_first {
        "_:c1 a _:e .\n_:y a _:e ."
    } else {
        "_:y a _:e .\n_:c1 a _:e ."
    };
    format!(
        "{members}\n:C owl:intersectionOf _:c1 .\n_:c1 rdf:first :A ; rdf:rest _:c2 .\n\
         _:c2 rdf:first :B ; rdf:rest rdf:nil .\n\
         _:e a owl:Restriction ; owl:onProperty :p ; owl:allValuesFrom :X ."
    )
}

/// The dictionary ids of `_:y` and `_:c1` in a store loaded from [`cell_member`].
fn member_ids(store: &StoreService) -> (u64, u64) {
    let cell = subject_of(store, FIRST, "http://e/A");
    let expression = subject_of(
        store,
        "http://www.w3.org/2002/07/owl#onProperty",
        "http://e/p",
    );
    let members = subjects(store, TYPE, expression);
    let other: Vec<u64> = members.into_iter().filter(|m| *m != cell).collect();
    assert_eq!(other.len(), 1, "setup: one member besides the cell");
    (other[0], cell)
}

/// Spec (no order of dictionary ids changes what a reader is told): under `owl2-rl` with the
/// rewriting on, a reader of every graph is told the same of two loads of one class
/// expression's members, a plain node and a list cell, whichever has the lower id.
#[test]
fn the_order_of_a_plain_and_a_list_cell_member_changes_nothing_a_reader_of_every_graph_is_told() {
    let (plain_first, cell_first) = (store_rl(&cell_member(false)), store_rl(&cell_member(true)));
    let (a, b) = (member_ids(&plain_first), member_ids(&cell_first));
    assert!(
        a.0 < a.1 && b.1 < b.0,
        "setup: the two loads must swap the ids of _:y and _:c1: {a:?}, {b:?}"
    );
    let differ: Vec<&str> = ON_A
        .iter()
        .filter(|query| {
            let on_a = told(&plain_first, query, ReadScope::All);
            let on_b = told(&cell_first, query, ReadScope::All);
            eprintln!("=== {query}\n--- _:y first:\n{on_a}--- _:c1 first:\n{on_b}");
            on_a != on_b
        })
        .copied()
        .collect();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// The reader's graph as [`cell_member`] with `_:y` first; the hidden graph, loaded first,
/// mentions `_:c1`, which gives it the lower id.
fn hidden_cell_mention() -> Case {
    let readable = cell_member(false);
    let b = format!(":closed {{ _:c1 :seen :g . }}\n{readable}");
    let (plain, hidden) = (store_rl(&readable), store_rl(&b));
    let (a, h) = (member_ids(&plain), member_ids(&hidden));
    assert!(
        a.0 < a.1 && h.1 < h.0,
        "setup: the hidden graph must swap the ids of _:y and _:c1: {a:?}, {h:?}"
    );
    Case {
        load: store_rl,
        ..Case::new(&readable, b, ON_A)
    }
}

/// Spec (graph scope): a graph the reader can't read that mentions a list cell of its own
/// first, and so gives it the lower id of an expression's two members, tells it nothing.
#[test]
fn a_hidden_mention_of_a_list_cell_member_changes_nothing_the_reader_is_told() {
    let differ = hidden_cell_mention().same_reader();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (graph scope): as above, the rewriting's part compared with a reader of every graph
/// of the reader's graphs alone.
#[test]
fn a_hidden_mention_of_a_list_cell_member_tells_what_its_graphs_alone_tell() {
    let differ = hidden_cell_mention().against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// `:C owl:intersectionOf _:l1`, whose first cell has two `rdf:rest` values, `_:l2` (ending
/// the list) and `_:l3` (going on to `_:c`, a cell of `:E`'s list too). The cell given first
/// names its blank node first.
fn two_rests(third_first: bool) -> String {
    let (cells, rests) = if third_first {
        (
            "_:l3 rdf:first :D ; rdf:rest _:c .\n_:l2 rdf:first :B ; rdf:rest rdf:nil .",
            "_:l3 , _:l2",
        )
    } else {
        (
            "_:l2 rdf:first :B ; rdf:rest rdf:nil .\n_:l3 rdf:first :D ; rdf:rest _:c .",
            "_:l2 , _:l3",
        )
    };
    format!(
        "{cells}\n:C owl:intersectionOf _:l1 .\n_:l1 rdf:first :A ; rdf:rest {rests} .\n\
         :E owl:intersectionOf _:m .\n_:m rdf:first :F ; rdf:rest _:c .\n\
         _:c rdf:first :G ; rdf:rest rdf:nil ."
    )
}

/// Spec (no order of dictionary ids changes what a reader is told): two `rdf:rest` values on a
/// cell are read alike in every load order. Under `owl2-rl` with the rewriting on, a reader
/// of every graph is told the same of two loads that swap the two values' ids. A guard: it
/// passes on a schema read that takes the cell's first `rdf:rest`, and must still pass on one
/// that walks every `rdf:rest` it keeps.
#[test]
fn the_order_of_two_rests_of_a_list_cell_changes_nothing_a_reader_of_every_graph_is_told() {
    let (second_first, third_first) = (store_rl(&two_rests(false)), store_rl(&two_rests(true)));
    let ids = |store: &StoreService| {
        (
            subject_of(store, FIRST, "http://e/B"),
            subject_of(store, FIRST, "http://e/D"),
        )
    };
    let (a, b) = (ids(&second_first), ids(&third_first));
    assert!(
        a.0 < a.1 && b.1 < b.0,
        "setup: the two loads must swap the ids of _:l2 and _:l3: {a:?}, {b:?}"
    );
    let differ: Vec<&str> = ON_A
        .iter()
        .filter(|query| {
            let on_a = told(&second_first, query, ReadScope::All);
            let on_b = told(&third_first, query, ReadScope::All);
            eprintln!("=== {query}\n--- _:l2 first:\n{on_a}--- _:l3 first:\n{on_b}");
            on_a != on_b
        })
        .copied()
        .collect();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (OWL 2 Direct Semantics §2.3; the RL tables' cls-int2, cls-svf1 and scm-sco): with
/// `:C owl:intersectionOf (:A :B)`, `:D ⊑ ∃:q.:C` and `:d a :D`, `:d` has a `:q` to an
/// anonymous individual in `:C`, so in `:A`. Under `owl2-rl` with the rewriting on, a reader of
/// every graph gets `:d` for `?x :q ?y . ?y a :A` whichever of an expression's two members,
/// a plain node and the list's first cell, has the lower id.
#[test]
fn a_list_cell_as_a_member_keeps_the_rows_through_its_list_in_every_load_order() {
    let more = "\n:D rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :q ; \
                owl:someValuesFrom :C ] .\n:d a :D .";
    let mut wrong = Vec::new();
    for cell_first in [false, true] {
        let store = store_rl(&format!("{}{more}", cell_member(cell_first)));
        let request = request("SELECT ?x WHERE { ?x :q ?y . ?y a :A }", ReadScope::All);
        let result = store.execute_query(&request).unwrap();
        let rows = rows(&result);
        eprintln!("=== _:c1 first: {cell_first}\n{rows}");
        if !rows.contains("<http://e/d>") {
            wrong.push(format!("_:c1 first: {cell_first}: {rows}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What the reader of `scope` is told by any source about `iri`, with the status and rows:
/// each reason naming it, and the status.
fn told_about(store: &StoreService, query: &str, scope: ReadScope, iri: &str) -> (String, bool) {
    let result = store.execute_query(&request(query, scope)).unwrap();
    let mut out = rows(&result);
    let mut named = false;
    match &result.completeness {
        Some(status) => {
            out += &format!("status: {}\n", status.header());
            for reason in &status.reasons {
                out += &format!("  reason [{}]: {}\n", reason.source, reason.text);
                named |= reason.text.contains(iri);
            }
        }
        None => out += "status: none\n",
    }
    (out, named)
}

const NEVER: &str = "urn:ex:never";
const ON_NEVER: &[&str] = &["SELECT * WHERE { ?x <urn:ex:never> ?y }"];

/// An axiom the reader leaves out (`rdf:List` used as a class), whose hazard reaches every
/// term, and a statement of `:p`.
const LEFT_OUT: &str = ":A rdfs:subClassOf [ owl:intersectionOf ( rdf:List :C ) ] .\n:a :p :b .";

/// Spec (a hazard on every term reaches a query's predicate only where the predicate occurs:
/// no axiom and no rule can conclude a statement of a term no statement holds): under
/// `owl2-rl` with the rewriting on and an axiom the reader leaves out, a reader of every
/// graph on a store that never held `<urn:ex:never>` is given no reason naming it, and is
/// told `complete` where nothing else lowers the word.
#[test]
fn a_predicate_no_graph_holds_is_given_no_reason_by_a_hazard_on_every_term() {
    let store = store_rl(LEFT_OUT);
    let (told, named) = told_about(&store, ON_NEVER[0], ReadScope::All, NEVER);
    eprintln!("=== {}\n{told}", ON_NEVER[0]);
    assert!(!named && told.contains("status: complete"), "{told}");
}

/// Spec (as above: the exemption is a predicate's alone): the axioms speak of a class no
/// statement holds (`⊤ ⊑ A` makes every individual an `A`), so a hazard on every term reaches
/// it. Under `owl2-rl` with the rewriting on and an axiom the reader leaves out, a query using
/// `<urn:ex:never>` as a class and as a predicate is given a reason naming it, and is not
/// told `complete`, as the same query without the predicate pattern.
#[test]
fn a_term_used_as_a_class_and_a_predicate_keeps_the_hazard_on_its_class() {
    let store = store_rl(LEFT_OUT);
    let query = "SELECT * WHERE { ?x a <urn:ex:never> . ?y <urn:ex:never> ?z }";
    let (told, named) = told_about(&store, query, ReadScope::All, NEVER);
    eprintln!("=== {query}\n{told}");
    assert!(named && !told.contains("status: complete"), "{told}");
}

/// The reader's graph as [`LEFT_OUT`]; the hidden graph holds a statement of
/// `<urn:ex:never>`, which gives it a dictionary id.
fn hidden_never() -> Case {
    Case {
        load: store_rl,
        ..Case::new(
            LEFT_OUT,
            format!("{LEFT_OUT}\n:closed {{ :z <urn:ex:never> :w . }}"),
            ON_NEVER,
        )
    }
}

/// Spec (graph scope): a predicate only a graph the reader can't read holds is, for the
/// rewriting, as one no graph holds: the limited reader on B is told by the rewriting what a
/// reader of every graph is told on A.
#[test]
fn a_predicate_only_a_hidden_graph_holds_tells_what_its_graphs_alone_tell() {
    let differ = hidden_never().against_every_graph();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (as above, for equality: `eq-rep-p` and the other equality rules equate only terms
/// statements hold): under `owl2-rl` with the rewriting on, `:K ⊑ {:o}`, outside the profile,
/// can equate individuals, a hazard on every term that `:p`'s read is told of. A reader of
/// every graph on a store that never held `<urn:ex:never>` is given no reason naming it, and
/// is told `complete`.
#[test]
fn a_predicate_no_graph_holds_is_given_no_reason_by_equality() {
    let store = store_rl(":K rdfs:subClassOf [ owl:oneOf ( :o ) ] .\n:a :p :b .");
    let (on_p, _) = told_about(&store, "SELECT * WHERE { ?x :p ?y }", ReadScope::All, NEVER);
    eprintln!("=== ?x :p ?y\n{on_p}");
    assert!(on_p.contains("equates individuals"), "{on_p}");
    let (told, named) = told_about(&store, ON_NEVER[0], ReadScope::All, NEVER);
    eprintln!("=== {}\n{told}", ON_NEVER[0]);
    assert!(!named && told.contains("status: complete"), "{told}");
}

/// Spec (the RL tables' eq-rep-p): with `:p owl:sameAs <urn:ex:never>` and `:a :p :b`,
/// `:a <urn:ex:never> :b` follows. Under `owl2-rl` with the rewriting on and an axiom the
/// reader leaves out, `<urn:ex:never>` occurs (as an object), so the hazard on every term
/// reaches it: a reader of every graph gets the row and is not told `complete`.
#[test]
fn a_predicate_equal_to_one_a_graph_holds_is_reached_by_a_hazard_on_every_term() {
    let store = store_rl(&format!("{LEFT_OUT}\n:p owl:sameAs <urn:ex:never> ."));
    let (told, _) = told_about(&store, ON_NEVER[0], ReadScope::All, NEVER);
    eprintln!("=== {}\n{told}", ON_NEVER[0]);
    assert!(
        // The rows are printed escaped: `\t` between the values.
        told.contains(r"<http://e/a>\t<http://e/b>") && !told.contains("status: complete"),
        "{told}"
    );
}

/// Property paths that can match zero steps, over a property no statement holds: each pairs
/// every node of the graph read with itself, whatever the property holds.
const ZERO_STEPS: &[&str] = &[
    "SELECT ?x ?y WHERE { ?x <urn:ex:never>* ?y }",
    "SELECT ?x ?y WHERE { ?x <urn:ex:never>? ?y }",
];

/// The queries of `queries` that a reader of every graph on `store` is told `complete`, or
/// (with `reason`) is given no reason from the rewriting; each told text printed.
fn missed(store: &StoreService, queries: &[&str], reason: bool) -> Vec<String> {
    let mut out = Vec::new();
    for query in queries {
        let (told, _) = told_about(store, query, ReadScope::All, NEVER);
        eprintln!("=== {query}\n{told}");
        let by_the_rewriting = (told.lines()).any(|l| {
            l.strip_prefix("  reason [ql]: ")
                .is_some_and(|text| !text.ends_with(UNCHECKED))
        });
        if told.contains("status: complete") || (reason && !by_the_rewriting) {
            out.push((*query).to_owned());
        }
    }
    out
}

/// `:a owl:sameAs :b` in a named graph and `:a :r :c` in the default graph: under `owl2-ql`,
/// whose closure applies no equality, `:b` is a node of the default graph that the graph read
/// doesn't hold, so `(:b, :b)` is a certain answer of any zero-length path over it.
const EQUAL: &str = ":a :r :c .\n:ont { :a owl:sameAs :b . }";

/// A store under `owl2-ql` with the consistency assessment on, where a read may be told
/// `complete`, loaded from the one TriG document `data`.
fn assessed(data: &str) -> StoreService {
    let config = StoreConfig {
        ql_consistency: QlConsistency::On,
        ..StoreConfig::in_memory()
    };
    loaded(data, Ruleset::Owl2Ql, config)
}

/// Spec (what `complete` refers to: no certain answer missing): with [`EQUAL`] under
/// `owl2-ql`, a zero-length path over `<urn:ex:never>` misses `(:b, :b)`, and is given a reason
/// by the rewriting.
#[test]
fn a_zero_length_path_under_equality_is_given_a_reason_by_the_rewriting() {
    let missed = missed(&store(EQUAL), ZERO_STEPS, true);
    assert!(missed.is_empty(), "{missed:#?}");
}

/// Spec (as above): with the consistency assessment on, where nothing else lowers the word,
/// the same paths aren't told `complete`.
#[test]
fn a_zero_length_path_under_equality_is_not_told_complete() {
    let missed = missed(&assessed(EQUAL), ZERO_STEPS, false);
    assert!(missed.is_empty(), "{missed:#?}");
}

/// Spec (as above; under `NOT EXISTS` a missing answer makes the answer wrong): the certain
/// answer is `false`, since `:b <urn:ex:never>* :b` holds; the evaluator, which doesn't see
/// `:b` in the default graph, answers `true`, and that answer isn't told `complete`.
#[test]
fn a_negated_zero_length_path_under_equality_is_not_told_complete() {
    let ask = "ASK { FILTER NOT EXISTS { ?x <urn:ex:never>* ?y . FILTER(?x = :b) } }";
    let missed = missed(&assessed(EQUAL), &[ask], false);
    assert!(missed.is_empty(), "{missed:#?}");
}

/// Spec (as above): `⊤ ⊑ {:target}`, outside OWL 2 QL, in a named graph, and `:a :r :b` in the
/// default graph make `(:target, :target)` a certain answer of a zero-length path over the
/// default graph. Under `owl2-ql` with the assessment on, neither the paths nor the negated
/// form over `:target` is told `complete`.
#[test]
fn a_zero_length_path_under_a_nominal_is_not_told_complete() {
    let store = assessed(
        ":a :r :b .\n\
         :ont { owl:Thing rdfs:subClassOf [ a owl:Class ; owl:oneOf ( :target ) ] . }",
    );
    let ask = "ASK { FILTER NOT EXISTS { ?x <urn:ex:never>* ?y . FILTER(?x = :target) } }";
    let missed = missed(&store, &[ZERO_STEPS[0], ZERO_STEPS[1], ask], false);
    assert!(missed.is_empty(), "{missed:#?}");
}

/// `:a :t :b . :b :t :c` with `:t` transitive in a named graph, and `:d :u :v` in the default
/// graph: `:a :t :c` is entailed in the default graph, where the inferences go, so `:a` and
/// `:c` are nodes of it.
const TRANSITIVE: &str = ":d :u :v .\n:g { :t a owl:TransitiveProperty . :a :t :b . :b :t :c . }";

/// Spec (as above): under `owl2-rl` with the rewriting on, the closure writes the transitive
/// edges, so the zero-length paths over `<urn:ex:never>` and the negated form over `:a`
/// miss nothing, and are told `complete`.
#[test]
fn a_zero_length_path_under_a_transitive_property_alone_is_told_complete() {
    let store = store_rl(TRANSITIVE);
    let mut lowered = Vec::new();
    let ask = "ASK { FILTER NOT EXISTS { ?x <urn:ex:never>* ?y . FILTER(?x = :a) } }";
    for query in [ZERO_STEPS[0], ZERO_STEPS[1], ask] {
        let (told, _) = told_about(&store, query, ReadScope::All, NEVER);
        eprintln!("=== {query}\n{told}");
        if !told.contains("status: complete") {
            lowered.push(query.to_owned());
        }
    }
    assert!(lowered.is_empty(), "{lowered:#?}");
}

/// The reader's graph as [`LEFT_OUT`], an axiom whose hazard reaches every term and which
/// equates nothing; the hidden graph holds a statement of `<urn:ex:never>`. The queries are
/// the zero-length paths over it.
fn hidden_never_zero_steps() -> Case {
    Case {
        queries: ZERO_STEPS,
        ..hidden_never()
    }
}

/// Spec (graph scope): under a hazard on every term, a zero-length path over a predicate only a
/// graph the reader can't read holds tells the limited reader the same on A and on B, and the
/// rewriting tells it on B what it tells a reader of every graph on A.
#[test]
fn a_zero_length_path_over_a_hidden_predicate_tells_what_the_readers_graphs_alone_tell() {
    let case = hidden_never_zero_steps();
    let differ = [case.same_reader(), case.against_every_graph()].concat();
    assert!(differ.is_empty(), "{differ:#?}");
}
