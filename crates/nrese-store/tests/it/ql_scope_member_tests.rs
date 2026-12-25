//! Scope invariance of an OWL 2 QL read where a blank class expression has several members:
//! which member the schema keeps for it must not depend on a graph the reader can't read.
//! Each test holds stores equal in the reader's graphs and compares everything the reader is
//! told: rows, status with reasons, the QL report, and EXPLAIN's status and QL block. The
//! verdict compares with blank labels written `_:b`; whether the raw text is equal is
//! printed too.

use std::sync::Arc;

use nrese_reasoner::rulesets::Ruleset;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::access::{
    AccessPolicy, AccessState, Change, DefaultGraphRight, Fallback, Inferred, Principal, RoleRule,
};
use nrese_store::{
    BulkLoadRequest, CancellationToken, GraphTarget, MutationPipeline, ReadScope,
    SolutionsResultFormat, SparqlQueryRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "@prefix : <http://e/> .\n\
                        @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                        @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n";

const QUERY_PREFIXES: &str = "PREFIX : <http://e/> PREFIX owl: <http://www.w3.org/2002/07/owl#> ";

/// The reader's graph: one blank class expression, outside the profile, with two members;
/// each membership is an outside-profile class assertion a reason may name.
const READABLE: &str = ":m1 a _:e .\n:m2 a _:e .\n\
                        _:e a owl:Restriction ; owl:onProperty :p ; owl:allValuesFrom :X .\n\
                        :b a :X .";

const QUERIES: &[&str] = &[
    "SELECT ?x WHERE { ?x a :X }",
    "SELECT ?x ?y WHERE { ?x :p ?y }",
];

/// A store under `owl2-ql`, the QL settings at their defaults, loaded from the one TriG
/// document `data`.
pub(crate) fn store(data: &str) -> Arc<StoreService> {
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
    Arc::new(store)
}

/// [`store`] of `data`, then `update` committed through the pipeline under `owl2-ql`; where
/// `read_first`, the reader runs [`QUERIES`] before the commit.
fn updated(data: &str, update: &str, read_first: bool) -> Arc<StoreService> {
    let store = store(data);
    if read_first {
        for query in QUERIES {
            told(&store, query, reader());
        }
    }
    let pipeline = MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Ql,
        ))),
    );
    let report = pipeline
        .execute_update_str(&format!("{QUERY_PREFIXES}{update}"))
        .unwrap();
    eprintln!("commit of {update}: applied = {}", report.applied);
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
pub(crate) fn stable(text: &str) -> String {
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

/// Everything the reader of `scope` is told of `query`, raw.
pub(crate) fn told(store: &StoreService, query: &str, scope: ReadScope) -> String {
    let text = format!("{QUERY_PREFIXES}{query}");
    let mut request = SparqlQueryRequest::new(&text, scope);
    request.solutions_format = SolutionsResultFormat::Tsv;
    let mut out = String::new();
    match store.execute_query(&request) {
        Ok(result) => {
            let mut rows: Vec<String> = String::from_utf8(result.payload)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            rows.sort();
            out += &format!("rows: {rows:?}\n");
            match &result.completeness {
                Some(status) => {
                    out += &format!("status: {}\n", status.header());
                    for reason in &status.reasons {
                        out += &format!("  reason [{}]: {}\n", reason.source, reason.text);
                    }
                }
                None => out += "status: none\n",
            }
            match &result.ql {
                Some(report) => {
                    out += &format!(
                        "ql report: patterns {}, checks {}, witnesses {}, branches {}, \
                         atoms {}, limits {:?}\n",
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
                }
                None => out += "ql report: none\n",
            }
        }
        Err(error) => out += &format!("refused: {error:?}\n"),
    }
    match store
        .prepare_query(&request)
        .and_then(|prepared| store.explain_query(&prepared, &CancellationToken::new()))
    {
        Ok(explained) => {
            out += &format!(
                "explain status: {:?}\n",
                explained.completeness.as_ref().map(|c| c.header())
            );
            out += &format!(
                "explain ql: {:?}\n",
                explained.ql.as_ref().map(|r| (
                    r.patterns,
                    r.witnesses,
                    r.branches,
                    r.atoms,
                    r.limits.clone(),
                    r.completeness.header()
                ))
            );
        }
        Err(error) => out += &format!("explain refused: {error:?}\n"),
    }
    out
}

/// [`compare_on`] with [`QUERIES`].
fn compare(form: &str, stores: &[(&str, Arc<StoreService>)]) -> Vec<String> {
    compare_on(form, stores, QUERIES)
}

/// Runs `queries` as the reader on each of `stores` (a name and its store), all equal in
/// the reader's graphs; prints everything; returns the `query: first against other` pairs
/// that differ with labels written `_:b`.
pub(crate) fn compare_on(
    form: &str,
    stores: &[(&str, Arc<StoreService>)],
    queries: &[&str],
) -> Vec<String> {
    let mut differ = Vec::new();
    for query in queries {
        let seen: Vec<(&str, String)> = stores
            .iter()
            .map(|(name, store)| (*name, told(store, query, reader())))
            .collect();
        eprintln!("=== {form}\n--- query: {query}");
        for (name, t) in &seen {
            eprintln!("--- {name}, reader of the default graph:\n{t}");
        }
        for (name, t) in &seen[1..] {
            eprintln!(
                "{} against {name}: equal raw = {}, equal with labels as _:b = {}",
                seen[0].0,
                *t == seen[0].1,
                stable(t) == stable(&seen[0].1)
            );
            if stable(t) != stable(&seen[0].1) {
                differ.push(format!("{query}: {} against {name}", seen[0].0));
            }
        }
    }
    differ
}

/// Spec (scope invariance): which of an expression's two members has the lower id, which a
/// graph the reader can't read decides when it is loaded first, tells the reader nothing.
#[test]
fn the_load_order_of_a_hidden_graph_changes_no_member_the_reader_is_told() {
    let hidden = ":closed { :m2 :seen :g . }";
    let differ = compare(
        "load order",
        &[
            ("A", store(READABLE)),
            (
                "B, hidden graph last",
                store(&format!("{READABLE}\n{hidden}")),
            ),
            (
                "B, hidden graph first",
                store(&format!("{hidden}\n{READABLE}")),
            ),
        ],
    );
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (scope invariance): a member of a readable expression in a graph the reader can't
/// read, with a lower id than the readable members, tells the reader nothing.
#[test]
fn a_hidden_earlier_member_changes_nothing_the_reader_is_told() {
    let hidden = ":closed { :m0 a _:e . }";
    let differ = compare(
        "earlier member",
        &[
            ("A", store(READABLE)),
            ("B, hidden member", store(&format!("{hidden}\n{READABLE}"))),
        ],
    );
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (scope invariance): a hidden earlier member deleted in a later commit, with the
/// reader's queries run before the commit or not, tells the reader nothing. Store A gets the
/// same delete, which finds nothing, so both went through the pipeline; A as loaded is
/// compared too.
#[test]
fn a_deleted_hidden_earlier_member_changes_nothing_the_reader_is_told() {
    let data = format!(":closed {{ :m0 a _:e . }}\n{READABLE}");
    let delete = "DELETE WHERE { GRAPH :closed { :m0 a ?e } }";
    let differ = compare(
        "earlier member deleted",
        &[
            (
                "A, the same delete committed",
                updated(READABLE, delete, false),
            ),
            ("A as loaded", store(READABLE)),
            ("B, member deleted", updated(&data, delete, false)),
            (
                "B, member deleted after the reader's queries",
                updated(&data, delete, true),
            ),
        ],
    );
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec (scope invariance): two expressions, each with one readable member; which member has
/// the lower id, which a graph the reader can't read decides when it mentions only the
/// second member's individual (or, as a second case, only the second expression's property)
/// and is loaded first, tells the reader nothing. Here a reason names an expression's
/// property, so the order of the members' axioms can show in the text.
#[test]
fn a_hidden_mention_of_a_member_changes_no_axiom_the_reader_is_told() {
    let readable = ":m1 a _:e1 .\n\
                    _:e1 a owl:Restriction ; owl:onProperty :p1 ; owl:allValuesFrom :X .\n\
                    :m2 a _:e2 .\n\
                    _:e2 a owl:Restriction ; owl:onProperty :p2 ; owl:allValuesFrom :Y .\n\
                    :b a :X .";
    let member = ":closed { :m2 :seen :g . }";
    let property = ":closed { :p2 :seen :g . }";
    let differ = compare_on(
        "two expressions",
        &[
            ("A", store(readable)),
            (
                "B, the member's individual, hidden graph last",
                store(&format!("{readable}\n{member}")),
            ),
            (
                "B, the member's individual, hidden graph first",
                store(&format!("{member}\n{readable}")),
            ),
            (
                "B, the property, hidden graph first",
                store(&format!("{property}\n{readable}")),
            ),
        ],
        &["SELECT ?x WHERE { ?x a :X }", "SELECT ?x WHERE { ?x a :Y }"],
    );
    assert!(differ.is_empty(), "{differ:#?}");
}
