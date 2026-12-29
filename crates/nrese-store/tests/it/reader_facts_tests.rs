//! Each version keeps status facts separately for each reader's view: a second read asks nothing
//! again, a commit is seen at once, and no answer found for one reader reaches another.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    CancellationToken, MutationPipeline, QlConsistency, QlRewritingMode, ReadScope,
    SolutionsResultFormat, SparqlQueryRequest, SparqlUpdateRequest, StatementOp, StatementsRequest,
    StoreConfig, StoreError, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://e/> PREFIX mine: <http://e/mine/> \
                        PREFIX theirs: <http://e/theirs/> \
                        PREFIX owl: <http://www.w3.org/2002/07/owl#> ";
const LINKS: &str = "SELECT ?x ?y { GRAPH mine:g { ?x :p ?y } }";
const IMPORT: &str = "owl:imports";

fn pipeline(mode: ReasoningMode, data: &str) -> MutationPipeline {
    pipeline_with(QlRewritingMode::On, mode, data)
}

/// A store whose readers who see every inference are told a status: where the rewriting runs,
/// they are told `not-certified` and no reason.
fn unrewritten(data: &str) -> MutationPipeline {
    pipeline_with(QlRewritingMode::Off, ReasoningMode::Owl2Rl, data)
}

fn pipeline_with(
    ql_rewriting: QlRewritingMode,
    mode: ReasoningMode,
    data: &str,
) -> MutationPipeline {
    let config = StoreConfig {
        ql_rewriting,
        ..StoreConfig::in_memory().with_ql_consistency(QlConsistency::On)
    };
    let pipeline = MutationPipeline::new(
        Arc::new(StoreService::new(config).unwrap()),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode))),
    );
    update(&pipeline, &format!("INSERT DATA {{ {data} }}"));
    pipeline
}

fn update(pipeline: &MutationPipeline, text: &str) {
    let report = pipeline.execute_update_str(&format!("{PREFIXES}{text}"));
    assert!(report.unwrap().applied, "setup: {text}");
}

/// A reader of the default graph and the graphs under `mine:`, given by the prefix, who sees the
/// inferences those support, or every one (`visible`).
fn by_prefix(visible: bool) -> ReadScope {
    ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            prefixes: vec!["http://e/mine/".to_owned()],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: !visible,
        ..GraphAccess::default()
    }))
}

/// The same reader by support, their graphs given by name.
fn by_list(graphs: &[&str]) -> ReadScope {
    ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            graphs: (graphs.iter().map(|g| format!("http://e/mine/{g}"))).collect(),
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }))
}

fn request(query: &str, scope: &ReadScope) -> SparqlQueryRequest {
    let mut request = SparqlQueryRequest::new(format!("{PREFIXES}{query}"), scope.clone());
    request.solutions_format = SolutionsResultFormat::Tsv;
    request
}

/// `query`'s rows, each a line, and the status as the header tells it.
fn answer(pipeline: &MutationPipeline, query: &str, scope: &ReadScope) -> (Vec<String>, String) {
    let result = (pipeline.store().execute_query(&request(query, scope))).unwrap();
    let text = String::from_utf8(result.payload).unwrap();
    let mut rows: Vec<_> = text.lines().skip(1).map(str::to_owned).collect();
    rows.sort();
    let told = (result.completeness).map_or_else(|| "none".to_owned(), |c| c.header());
    (rows, told)
}

fn insert(pending: &str) -> StatementOp {
    StatementOp::Update(SparqlUpdateRequest::new(format!(
        "{PREFIXES}INSERT DATA {{ {pending} }}"
    )))
}

/// The status of [`LINKS`] inside a transaction that has inserted `pending`.
fn pending_status(
    pipeline: &MutationPipeline,
    pending: &str,
    scope: &ReadScope,
) -> Result<String, StoreError> {
    status_inside(
        pipeline,
        &StatementsRequest::new(vec![insert(pending)]),
        scope,
    )
}

/// The status of [`LINKS`] inside the transaction `pending`.
fn status_inside(
    pipeline: &MutationPipeline,
    pending: &StatementsRequest,
    scope: &ReadScope,
) -> Result<String, StoreError> {
    let prepared = (pipeline.store().prepare_query(&request(LINKS, scope))).unwrap();
    let mut told = String::new();
    (pipeline.store()).run_query_pending_reporting(
        pending,
        &prepared,
        &CancellationToken::new(),
        &mut Vec::new(),
        |claim, _| {
            told = claim.map_or_else(|| "none".to_owned(), |c| c.header());
            None
        },
    )?;
    Ok(told)
}

/// The keys scans pass, the runs they search and the keys every search compares, in `work`.
#[cfg(debug_assertions)]
fn index_work(work: impl FnOnce()) -> [u64; 3] {
    use nrese_engine::witness::{Site, get};
    let sites = [Site::ScanSteps, Site::RunProbes, Site::SearchWork];
    let before = sites.map(get);
    work();
    std::array::from_fn(|i| get(sites[i]) - before[i])
}

/// Spec (contract A §6.5: a status pays per read only for what depends on that read): once a
/// reader of some graphs has read a version, a second read takes no more of the index beside
/// 1,000 ontologies of their own than beside 10.
#[cfg(debug_assertions)]
#[test]
fn a_readers_second_read_of_a_version_asks_nothing_again() {
    let work = [10, 1_000].map(|headers| {
        let mut data = ":a owl:sameAs :b . GRAPH mine:g { :x :p :y } ".to_owned();
        for i in 0..headers {
            data += &format!("GRAPH mine:g {{ :o{i} a owl:Ontology ; :by :someone }} ");
        }
        let pipeline = pipeline(ReasoningMode::Owl2Ql, &data);
        let scope = by_prefix(false);
        answer(&pipeline, LINKS, &scope);
        pipeline.store().clear_query_cache();
        index_work(|| {
            answer(&pipeline, LINKS, &scope);
        })
    });
    let within = (0..3).all(|i| work[1][i] <= work[0][i] + [20, 20, 400][i]);
    assert!(within, "beside 10 and 1,000 headers: {work:?}");
}

/// Spec (contract A §6.5), inside a session's transaction: until its next write, a second read asks
/// nothing again, for a reader of every graph and one of some: it takes no more of the index
/// beside 1,000 ontologies of theirs than beside 10.
#[cfg(debug_assertions)]
#[test]
fn a_second_read_in_a_transaction_asks_nothing_again() {
    for scope in [ReadScope::All, by_prefix(false)] {
        let work = [10, 1_000].map(|headers| {
            let headers: String = (0..headers)
                .map(|i| format!(":o{i} a owl:Ontology ; :by :someone . "))
                .collect();
            let data = format!(":a owl:sameAs :b . GRAPH mine:g {{ :x :p :y . {headers} }}");
            let pipeline = pipeline(ReasoningMode::Owl2Ql, &data);
            let sessions = pipeline.store().sessions();
            let id = sessions.begin(None).unwrap();
            let write = vec![insert("GRAPH mine:g { :n :p :n }")];
            assert!(sessions.add(&id, None, write).unwrap());
            let inside = StatementsRequest {
                ops: sessions.pending(&id, None).unwrap(),
                session: Some(id),
            };
            let first = status_inside(&pipeline, &inside, &scope).unwrap();
            index_work(|| {
                assert_eq!(status_inside(&pipeline, &inside, &scope).unwrap(), first);
            })
        });
        let within = (0..3).all(|i| work[1][i] <= work[0][i] + [20, 20, 400][i]);
        assert!(within, "{scope:?}: beside 10 and 1,000 headers: {work:?}");
    }
}

/// Spec (the module's): a commit is seen by the next read: a graph it makes readable, one it
/// empties, and the import it adds or answers.
#[test]
fn a_commit_is_seen_by_a_readers_next_read() {
    let pipeline = pipeline(
        ReasoningMode::Owl2Rl,
        "GRAPH mine:g { :x :p :y } GRAPH mine:gone { :x :p :z } GRAPH theirs:g { :t :p :t }",
    );
    let graphs = "SELECT ?g { GRAPH ?g { } }";
    let scope = by_prefix(false);
    let named = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .map(|n| format!("<http://e/mine/{n}>"))
            .collect()
    };
    assert_eq!(answer(&pipeline, graphs, &scope).0, named(&["g", "gone"]));
    update(&pipeline, "INSERT DATA { GRAPH mine:new { :n :p :n } }");
    assert_eq!(
        answer(&pipeline, graphs, &scope).0,
        named(&["g", "gone", "new"])
    );
    update(&pipeline, "DELETE DATA { GRAPH mine:gone { :x :p :z } }");
    assert_eq!(answer(&pipeline, graphs, &scope).0, named(&["g", "new"]));
    let told = || answer(&pipeline, LINKS, &scope).1;
    assert!(!told().contains(IMPORT), "no import: {}", told());
    update(
        &pipeline,
        "INSERT DATA { GRAPH mine:g { :o owl:imports :other } }",
    );
    assert!(told().contains(IMPORT), "an unread one: {}", told());
    update(
        &pipeline,
        "INSERT DATA { GRAPH mine:new { :other a owl:Ontology } }",
    );
    assert!(!told().contains(IMPORT), "read now: {}", told());
}

/// Spec (SPARQL 1.1 Query §13.3: `GRAPH ?g` ranges over the dataset's named graphs): a name a
/// reader lists that the store knows, but as no graph's, isn't bound.
#[test]
fn a_listed_name_that_is_no_graph_isnt_bound() {
    let data = "GRAPH mine:g { mine:subject :p :y }";
    let pipeline = pipeline(ReasoningMode::Owl2Rl, data);
    let scope = by_list(&["g", "subject", "unknown"]);
    for _ in 0..2 {
        let (rows, _) = answer(&pipeline, "SELECT ?g { GRAPH ?g { } }", &scope);
        assert_eq!(rows, ["<http://e/mine/g>"]);
        pipeline.store().clear_query_cache();
    }
}

/// Spec (the module's): a reader isn't told of an unread import that stands in a graph they
/// can't read, whoever read the version before them, by support or seeing every inference.
#[test]
fn a_hidden_import_reaches_no_other_reader() {
    let data = "GRAPH mine:g { :x :p :y } GRAPH theirs:g { :o owl:imports :unread }";
    for visible in [false, true] {
        let pipeline = unrewritten(data);
        let (_, every) = answer(&pipeline, LINKS, &ReadScope::All);
        assert!(every.contains(IMPORT), "setup: {every}");
        for _ in 0..2 {
            let (rows, told) = answer(&pipeline, LINKS, &by_prefix(visible));
            assert_eq!(rows.len(), 1);
            assert!(!told.contains(IMPORT), "visible {visible}: {told}");
            assert!(told.contains("reasons="), "told a status: {told}");
            pipeline.store().clear_query_cache();
        }
    }
}

/// Spec (the module's), of a status asked without a read (`StoreService::status_without_dl`), which
/// is the committed version's: a reader who sees every inference isn't told of an unread import in a
/// graph they can't read, though a reader of every graph was just told of it, and is told of one of
/// their own.
#[test]
fn a_status_without_a_read_tells_a_reader_of_their_own_graphs() {
    let hidden = "GRAPH mine:g { :x :p :y } GRAPH theirs:g { :o owl:imports :unread }";
    let own = "GRAPH mine:g { :x :p :y . :o owl:imports :unread }";
    for (data, told) in [(hidden, false), (own, true)] {
        let pipeline = unrewritten(data);
        let store = pipeline.store();
        let status = |scope: &ReadScope| {
            let prepared = store.prepare_query(&request(LINKS, scope)).unwrap();
            let claim = store.status_without_dl(&prepared);
            claim.map_or_else(|| "none".to_owned(), |c| c.header())
        };
        for _ in 0..2 {
            let every = status(&ReadScope::All);
            assert!(every.contains(IMPORT), "setup: {every}");
            let theirs = status(&by_prefix(true));
            assert!(theirs.contains("reasons="), "told a status: {theirs}");
            assert_eq!(theirs.contains(IMPORT), told, "{theirs}");
        }
    }
}

/// Spec (docs/design/ql-rewriting.md §8: a printed query answers as this store does under
/// `owl2-rl`): what is told of a list those rules can't build doesn't depend on the rules the
/// store's own commits run, which may read no list at all.
#[test]
fn a_list_left_out_is_told_after_a_commit_whose_rules_read_no_lists() {
    let printed = |mode| {
        let data = ":d owl:distinctMembers :broken . :x :p :y .";
        let pipeline = pipeline(mode, data);
        let ask = format!("{PREFIXES}ASK {{ :x :p :y }}");
        let form = nrese_sparql::ql::PrintForm::Paths;
        match pipeline.store().print_query(&ask, form).unwrap() {
            nrese_sparql::ql::Printed::Query { completeness, .. } => completeness.header(),
            other => panic!("setup: printed, {other:?}"),
        }
    };
    for mode in [ReasoningMode::Owl2Rl, ReasoningMode::Rdfs] {
        let told = printed(mode);
        assert!(told.contains("left out of the closure"), "{mode:?}: {told}");
    }
}

/// Spec (the module's), inside a transaction: a reader isn't told of a hidden unread import of
/// the store's, and is told of one of theirs that only an ontology in a graph they can't read
/// answers. A write into such a graph is refused.
#[test]
fn a_pending_state_tells_a_reader_of_their_own_imports() {
    let data = "GRAPH mine:g { :x :p :y } GRAPH theirs:g { :o owl:imports :unread . \
                :answered a owl:Ontology }";
    let pipeline = unrewritten(data);
    answer(&pipeline, LINKS, &ReadScope::All);
    for visible in [false, true] {
        let scope = by_prefix(visible);
        answer(&pipeline, LINKS, &scope);
        let refused = "GRAPH theirs:new { :o2 owl:imports :unread2 }";
        let refused = pending_status(&pipeline, refused, &scope);
        assert!(
            matches!(refused, Err(StoreError::Forbidden(_))),
            "{refused:?}"
        );
        for (pending, told) in [
            ("GRAPH mine:g { :n :p :n }", false),
            ("GRAPH mine:g { :o3 owl:imports :answered }", true),
        ] {
            let status = pending_status(&pipeline, pending, &scope).unwrap();
            assert_eq!(
                status.contains(IMPORT),
                told,
                "{visible}, {pending}: {status}"
            );
        }
    }
}
