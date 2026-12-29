//! What a reader of some graphs is told of an answer, and what telling it costs, where graphs
//! they can't read hold many statements (docs/spec/reasoning-semantics.md: a restricted
//! reader's status says nothing about graphs they can't read). The questions the status asks of
//! the data are asked of the graphs the reader may read: what the other graphs hold changes
//! neither the label nor a reason, and the index work stays within a bound it has no part in.

use std::sync::Arc;

use nrese_reasoner::rulesets::Ruleset;
use nrese_sparql::{Completeness, GraphAccess, GraphPatterns};
use nrese_store::{
    CancellationToken, QlRewritingMode, ReadScope, SolutionsResultFormat, SparqlQueryRequest,
    SparqlUpdateRequest, StatementOp, StatementsRequest, StoreConfig, StoreError, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://e/> PREFIX mine: <http://e/mine/> ";

/// A store reasoned under `ruleset` with the QL rewriting on. The default graph's schema puts
/// every term in doubt: an equality under `owl2-ql`, whose closure applies none; under
/// `owl2-rl` a key on a property not declared an object property. The `own` graphs `mine:` hold
/// ten names, labels and links, or one of each a graph. `hidden` statements of each kind the
/// status asks for stand in ten graphs `theirs:`, before the reader's own in every index: names,
/// links, links by `:q`, which the reader's graphs never use, cardinalities and imports. Those
/// graphs and terms are there with none hidden too, so that stores differ in the hidden
/// statements.
fn store(ruleset: Ruleset, own: usize, hidden: usize) -> StoreService {
    use std::fmt::Write;
    let store = StoreService::new(StoreConfig {
        ql_rewriting: QlRewritingMode::On,
        ..StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On)
    })
    .unwrap();
    let mut data = "@prefix : <http://e/> . @prefix mine: <http://e/mine/> .\n\
                    @prefix theirs: <http://e/theirs/> .\n\
                    @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n"
        .to_owned();
    for g in 0..10 {
        writeln!(
            data,
            "theirs:g{g} {{ :t :names :name , :p , :q , owl:maxCardinality , owl:imports . }}"
        )
        .unwrap();
    }
    for i in 0..hidden {
        writeln!(
            data,
            "theirs:g{} {{ :h{i} :name \"hidden {i}\" ; :p :i{i} ; :q :i{i} ; \
             owl:maxCardinality \"2\"^^xsd:nonNegativeInteger ; owl:imports :i{i} . }}",
            i % 10
        )
        .unwrap();
    }
    let graphs = own_graphs(own);
    for i in 0..own.max(10) {
        writeln!(
            data,
            "<{}> {{ :x{i} :name \"mine {i}\" ; :label \"label {i}\" ; :p :y{i} . }}",
            graphs[i % own]
        )
        .unwrap();
    }
    data.push_str(match ruleset {
        Ruleset::Owl2Ql => ":a owl:sameAs :b .",
        _ => ":C a owl:Class ; owl:hasKey ( :k ) .",
    });
    crate::support::load_past_the_pipeline(&store, &data);
    store.rematerialise(ruleset).unwrap();
    store.use_reasoning_rules(Some(ruleset.into()));
    store
}

/// `own` graphs under `mine:`, `mine:g` the first.
fn own_graphs(own: usize) -> Vec<String> {
    let name = |i| match i {
        0 => "http://e/mine/g".to_owned(),
        _ => format!("http://e/mine/g{i}"),
    };
    (0..own).map(name).collect()
}

/// Readers of the default graph and the `own` graphs under `mine:`, who see the inferences those
/// support: their graphs given by a prefix, and by a list.
fn readers(own: usize) -> [(&'static str, ReadScope); 2] {
    let access = GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    };
    [
        (
            "prefix",
            GraphAccess {
                patterns: GraphPatterns {
                    prefixes: vec!["http://e/mine/".to_owned()],
                    ..access.patterns.clone()
                },
                ..access.clone()
            },
        ),
        (
            "list",
            GraphAccess {
                patterns: GraphPatterns {
                    graphs: own_graphs(own),
                    ..access.patterns.clone()
                },
                ..access
            },
        ),
    ]
    .map(|(name, access)| (name, ReadScope::Graphs(Arc::new(access))))
}

fn request(query: &str, scope: ReadScope) -> SparqlQueryRequest {
    let mut request = SparqlQueryRequest::new(format!("{PREFIXES}{query}"), scope);
    request.solutions_format = SolutionsResultFormat::Tsv;
    request
}

/// The label and each reason's text.
fn told(status: Option<&Completeness>) -> (String, Vec<String>) {
    status.map_or_else(
        || ("none".to_owned(), Vec::new()),
        |c| {
            let reasons = c.reasons.iter().map(|r| r.text.clone()).collect();
            (c.as_str().to_owned(), reasons)
        },
    )
}

/// `query`'s rows, label and reasons.
fn answer(store: &StoreService, query: &str, scope: &ReadScope) -> (usize, String, Vec<String>) {
    let result = (store.execute_query(&request(query, scope.clone()))).unwrap();
    let rows = result.payload.iter().filter(|b| **b == b'\n').count() - 1;
    let (label, reasons) = told(result.completeness.as_deref());
    (rows, label, reasons)
}

/// The keys scans passed, the runs they searched, and the keys every search compared, on this
/// thread so far.
#[cfg(debug_assertions)]
fn index_work() -> [u64; 3] {
    use nrese_engine::witness::{Site, get};
    [Site::ScanSteps, Site::RunProbes, Site::SearchWork].map(get)
}

/// Each question the status asks of the data, by a query that needs it answered.
const LITERALS: &str = "SELECT ?x ?y { GRAPH mine:g { ?x :name ?y } }";
const EQUATED: &str = "SELECT ?x ?y { GRAPH mine:g { ?x :label ?y } }";
const COMPARED: &str = "SELECT ?x ?z { GRAPH mine:g { ?x :name ?y . ?z :name ?y } }";
const OCCURS: &str = "SELECT ?x ?y { ?x :p ?y }";
const NOWHERE: &str = "SELECT ?x ?y { ?x :q ?y }";
/// A property with no literal, and a term no statement uses.
const LINKS: &str = "SELECT ?x ?y { GRAPH mine:g { ?x :p ?y } }";
const UNUSED: &str = "SELECT ?x ?y { ?x :unused ?y }";

/// Spec (the module's): the index work of a status is bounded by the graphs its reader may read
/// and the graphs stored, whatever the others hold. The bound, by hand, for `own` graphs beside
/// ten others: at most four of a query's questions meet statements of the other graphs only (its
/// literals, the cardinalities or the term, and the imports in the rewriting's report and in the
/// answer's status), each a scan of at most `4 * own + 20` statements and a seek in each of the
/// reader's `own + 1` graphs; the graphs' names are listed at most five times: twice by the
/// evaluation, once each by the rewriting, its report and the status. That is nine runs a graph
/// at most. A property with no literal, and a term no statement uses, ask of the imports alone.
/// A search compares at most 40 keys here, two halvings of some 500,000. The first answer
/// of a store builds the reader's view, so the second is counted. The largest `hidden` is past
/// the bound, so that a scan of what the others hold would be too.
#[cfg(debug_assertions)]
fn reads_within_its_readers_graphs(ruleset: Ruleset, own: usize, hidden: &[usize]) {
    let keys = |questions: usize| questions * (4 * own + 20) + 100;
    let runs = |a_graph: usize| a_graph * (own + 17) + 100;
    let (asked, unasked) = ((keys(4), runs(9)), (keys(2), runs(7)));
    assert!(hidden.iter().any(|&h| h > asked.0), "setup");
    let mut wrong = Vec::new();
    for &hidden in hidden {
        let store = store(ruleset, own, hidden);
        for (reader, scope) in readers(own) {
            for (query, most) in [
                (LITERALS, asked),
                (EQUATED, asked),
                (COMPARED, asked),
                (OCCURS, asked),
                (NOWHERE, asked),
                (LINKS, unasked),
                (UNUSED, unasked),
            ] {
                answer(&store, query, &scope);
                store.clear_query_cache();
                let before = index_work();
                answer(&store, query, &scope);
                let after = index_work();
                let work: [u64; 3] = std::array::from_fn(|i| after[i] - before[i]);
                let (keys, runs) = (most.0 as u64, most.1 as u64);
                if work[0] > keys || work[1] > runs || work[2] > 40 * runs {
                    wrong.push(format!(
                        "{own} graphs by {reader}, {hidden} hidden, {query}: \
                         [keys, runs, comparisons] {work:?}, at most {most:?} and 40 a run"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[cfg(debug_assertions)]
#[test]
fn a_status_reads_within_its_readers_one_graph_under_owl2_ql() {
    reads_within_its_readers_graphs(Ruleset::Owl2Ql, 1, &[0, 1_000, 100_000]);
}

#[cfg(debug_assertions)]
#[test]
fn a_status_reads_within_its_readers_one_graph_under_owl2_rl() {
    reads_within_its_readers_graphs(Ruleset::Owl2Rl, 1, &[0, 1_000, 100_000]);
}

#[cfg(debug_assertions)]
#[test]
fn a_status_reads_within_its_readers_many_graphs_under_owl2_ql() {
    reads_within_its_readers_graphs(Ruleset::Owl2Ql, 1_000, &[0, 40_000]);
}

#[cfg(debug_assertions)]
#[test]
fn a_status_reads_within_its_readers_many_graphs_under_owl2_rl() {
    reads_within_its_readers_graphs(Ruleset::Owl2Rl, 1_000, &[0, 40_000]);
}

/// Spec (docs/spec/reasoning-semantics.md, the status names an import no loaded ontology
/// answers): a reader of some graphs is told the import a reader of every graph would be, were
/// theirs the only graphs, whichever of their graphs states it, by prefix and by list: with
/// more imports than are read before their graphs are sought in, and beside more in graphs they
/// can't read. The first of theirs is loaded, so it isn't the one.
#[test]
fn a_reader_is_told_the_first_unread_import_of_their_graphs() {
    for (own, hidden) in [(3, 0), (3, 100), (40, 0), (40, 300)] {
        let data = |hidden: usize| {
            use std::fmt::Write;
            let mut data =
                "@prefix : <http://e/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .\n"
                    .to_owned();
            for i in 0..hidden {
                writeln!(
                    data,
                    "<http://e/theirs/g{i}> {{ :h{i} owl:imports :a{i} . }}"
                )
                .unwrap();
            }
            for i in (0..own).rev() {
                writeln!(data, "<http://e/mine/g{i}> {{ :x{i} owl:imports :o{i} . }}").unwrap();
            }
            data + "<http://e/mine/g1> { :o0 a owl:Ontology . } :C a owl:Class ."
        };
        let told_import = |data: &str, scope: &ReadScope| -> Vec<String> {
            let store = StoreService::new(StoreConfig {
                ql_rewriting: QlRewritingMode::On,
                ..StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On)
            })
            .unwrap();
            crate::support::load_past_the_pipeline(&store, data);
            store.rematerialise(Ruleset::Owl2Rl).unwrap();
            store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
            let (_, _, reasons) = answer(&store, UNUSED, scope);
            (reasons.into_iter().filter(|r| r.contains("owl:imports"))).collect()
        };
        let expected = told_import(&data(0), &ReadScope::All);
        assert_eq!(expected.len(), 1, "setup: {expected:?}");
        let by_list = GraphAccess {
            patterns: GraphPatterns {
                graphs: (0..own).map(|i| format!("http://e/mine/g{i}")).collect(),
                default_graph: true,
                ..GraphPatterns::default()
            },
            inferred: true,
            inferred_by_support: true,
            ..GraphAccess::default()
        };
        let [(_, by_prefix), _] = readers(1);
        for scope in [by_prefix, ReadScope::Graphs(Arc::new(by_list))] {
            let found = told_import(&data(hidden), &scope);
            // The ids that order the imports follow the load, which the hidden ones change.
            let named = |r: &String| r.contains("<http://e/o") && !r.contains("<http://e/o0>");
            assert!(
                found.len() == 1 && named(&found[0]),
                "{own}, {hidden}: {found:?}"
            );
            if hidden == 0 {
                assert_eq!(found, expected, "{own} graphs");
            }
        }
    }
}

/// Spec (docs/spec/reasoning-semantics.md, a restricted reader is told `not-certified` under
/// `owl2-dl`): the index work of a status there beside an ill-typed literal, which no read is
/// told `complete` of, is the same whether graphs they can't read state it once or 1,000 times,
/// but that a search of more keys compares more.
#[cfg(debug_assertions)]
#[test]
fn a_status_under_owl2_dl_is_bounded_beside_a_hidden_ill_typed_literal() {
    use nrese_reasoner::{ReasonerConfig, ReasoningMode};
    let work = [1, 1_000].map(|hidden| {
        let mut data =
            "@prefix : <http://e/> . @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
                        <http://e/mine/g> { :x :p :y . } :C a :D .\n<http://e/theirs/g> {"
                .to_owned();
        for i in 0..hidden {
            data += &format!(" :h{i} :age \"x\"^^xsd:integer .");
        }
        let store = StoreService::new(StoreConfig::in_memory()).unwrap();
        crate::support::load_past_the_pipeline(&store, &(data + " }"));
        let program = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl).materialised_program();
        store.rematerialise(program.clone().unwrap()).unwrap();
        store.use_reasoning_rules(program);
        store.use_dl(true, false);
        readers(1).map(|(reader, scope)| {
            let first = answer(&store, LINKS, &scope);
            assert_eq!(
                first,
                (1, "not-certified".to_owned(), Vec::new()),
                "{reader}"
            );
            store.clear_query_cache();
            let before = index_work();
            answer(&store, LINKS, &scope);
            let after = index_work();
            std::array::from_fn::<_, 3, _>(|i| after[i] - before[i])
        })
    });
    let bounded = |reader: usize| {
        let ([keys, runs, compared], few) = (work[1][reader], work[0][reader]);
        keys <= few[0] && runs <= few[1] && compared <= few[2] + 300
    };
    assert!(bounded(0) && bounded(1), "by prefix and by list: {work:?}");
}

/// Spec (docs/spec/reasoning-semantics.md, a reader of some graphs is told of `owl:hasKey rdf:nil`
/// stated in a graph they read): over the plain `owl2-rl` closure, a status is told of a key of
/// theirs and of none they can't read, and takes no more of the index beside 1,000 of those than
/// beside 20.
#[cfg(debug_assertions)]
#[test]
fn a_key_without_a_property_is_sought_in_its_readers_graphs() {
    const KEY: &str = "the data holds a key without a property: ";
    let work = [20, 1_000].map(|hidden| {
        let mut data = "@prefix : <http://e/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                        <http://e/mine/g> { :x :p :y . } <http://e/theirs/g> {"
            .to_owned();
        for i in 0..hidden {
            data += &format!(" :C{i} owl:hasKey () .");
        }
        let own = "} <http://e/mine/keys> { :Mine owl:hasKey () . }";
        ["}", own].map(|more| {
            let store = StoreService::new(StoreConfig {
                ql_rewriting: QlRewritingMode::Off,
                ..StoreConfig::in_memory()
            })
            .unwrap();
            crate::support::load_past_the_pipeline(&store, &format!("{data}{more}"));
            store.rematerialise(Ruleset::Owl2Rl).unwrap();
            store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
            // By prefix: the list doesn't name the graph of the reader's own key.
            let [(_, scope), _] = readers(1);
            answer(&store, LINKS, &scope);
            store.clear_query_cache();
            let before = index_work();
            let (rows, label, reasons) = answer(&store, LINKS, &scope);
            let after = index_work();
            assert_eq!((rows, label.as_str()), (1, "sound-only"), "{reasons:?}");
            let told: Vec<_> = reasons.iter().filter(|r| r.starts_with(KEY)).collect();
            let mine = told.iter().all(|r| r.contains("<http://e/Mine>"));
            assert!(mine && told.len() == usize::from(more == own), "{told:?}");
            std::array::from_fn::<_, 3, _>(|i| after[i] - before[i])
        })
    });
    let [few, many] = &work;
    let bounded = |i: usize| (0..3).all(|w| many[i][w] <= few[i][w] + [20, 20, 400][w]);
    assert!(bounded(0) && bounded(1), "beside 20 and 1,000: {work:?}");
}

const UNTOLD: &str = "the rules may equate two literals as one value";
const UNCHECKED: &str = "literal evidence could not be checked over the data read";
const GRANT: &str = "the reader can't read every graph";

/// Spec (the module's; the words are v1.5.1's): the label and each reason, in order, by what
/// the reader's own graphs hold, with and without statements in graphs they can't read. The key
/// in the default graph may equate two literals, so a read of a property that holds one says so
/// under `owl2-rl`; the equality of two IRIs may not. A term in none of the reader's graphs is
/// reached by no doubt: under `owl2-rl` its read is `complete`.
#[test]
fn a_status_tells_what_the_readers_own_graphs_hold() {
    let ql = "answers on <http://e/p> may be missing";
    let cases: [(Ruleset, &str, usize, &str, &[&str]); 10] = [
        (Ruleset::Owl2Ql, LITERALS, 10, "sound-only", &[GRANT]),
        (Ruleset::Owl2Ql, EQUATED, 10, "sound-only", &[GRANT]),
        (
            Ruleset::Owl2Ql,
            COMPARED,
            10,
            "sound-only",
            &[UNCHECKED, GRANT],
        ),
        (Ruleset::Owl2Ql, OCCURS, 0, "sound-only", &[ql, GRANT]),
        (Ruleset::Owl2Ql, NOWHERE, 0, "sound-only", &[GRANT]),
        (Ruleset::Owl2Rl, LITERALS, 10, "sound-only", &[UNTOLD]),
        (Ruleset::Owl2Rl, EQUATED, 10, "sound-only", &[UNTOLD]),
        (
            Ruleset::Owl2Rl,
            COMPARED,
            10,
            "sound-only",
            &[UNCHECKED, UNTOLD],
        ),
        (Ruleset::Owl2Rl, OCCURS, 0, "sound-only", &[ql]),
        (Ruleset::Owl2Rl, NOWHERE, 0, "complete", &[]),
    ];
    let mut wrong = Vec::new();
    for ruleset in [Ruleset::Owl2Ql, Ruleset::Owl2Rl] {
        for hidden in [0, 20] {
            let store = store(ruleset, 1, hidden);
            for (reader, scope) in readers(1) {
                for (_, query, rows, label, reasons) in cases.iter().filter(|c| c.0 == ruleset) {
                    let found = answer(&store, query, &scope);
                    let as_told = found.2.len() == reasons.len()
                        && found.2.iter().zip(*reasons).all(|(r, w)| r.contains(w));
                    if (found.0, found.1.as_str()) != (*rows, *label) || !as_told {
                        wrong.push(format!(
                            "{ruleset:?}, {hidden} hidden, {reader}, {query}: {found:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/spec/reasoning-semantics.md, the status speaks of the rules in place): a query
/// prepared once and run again after rules of the user's own join the ruleset, which add no
/// statement, is told as one prepared anew: such rules may equate two literals from anything.
#[test]
fn a_query_run_again_is_told_of_the_rules_now_in_place() {
    use nrese_reasoner::{ReasonerConfig, ReasoningMode, UserRules};
    let store = StoreService::new(StoreConfig {
        ql_rewriting: QlRewritingMode::On,
        ..StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On)
    })
    .unwrap();
    crate::support::load_past_the_pipeline(
        &store,
        "@prefix : <http://e/> . <http://e/mine/g> { :x :name \"mine\" . } :C a :D .",
    );
    let rule = "@prefix : <http://e/> . { ?x :none ?y } => { ?y :none ?x } .";
    let rules = Arc::new(UserRules::n3("none.n3", rule).unwrap());
    let built_in = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl);
    let joined = built_in.clone().with_rules(Some(rules)).unwrap();
    for (reader, scope) in readers(1) {
        let prepare = || (store.prepare_query(&request(LITERALS, scope.clone()))).unwrap();
        let run = |prepared: &nrese_store::PreparedQuery| {
            let mut status = None;
            let report = |claim: Option<nrese_store::Claim>, _| {
                status = Some(told(claim.as_deref()));
                None
            };
            (store.run_query_reporting(prepared, &CancellationToken::new(), Vec::new(), report))
                .unwrap();
            status.expect("a status")
        };
        let once = prepare();
        for config in [&built_in, &joined, &built_in] {
            let program = config.materialised_program().unwrap();
            store.rematerialise(program.clone()).unwrap();
            store.use_reasoning_rules(Some(program));
            store.clear_query_cache();
            let again = run(&once);
            store.clear_query_cache();
            assert_eq!(
                again,
                run(&prepare()),
                "{reader}, {:?}",
                config.rules.is_some()
            );
        }
    }
}

/// Spec (docs/spec/reasoning-semantics.md, a read inside a transaction reads its pending
/// statements): a graph the transaction itself writes, which the reader may read by its prefix
/// or its name, counts as one of theirs: a read of a property that holds literals only there is
/// told that the rules may equate two. A write into a graph they can't read is refused.
#[test]
fn a_pending_graph_of_the_readers_own_counts() {
    let store = store(Ruleset::Owl2Rl, 1, 20);
    let [(_, by_prefix), (_, by_list)] = readers(1);
    let ReadScope::Graphs(listed) = by_list else {
        unreachable!("a reader of some graphs")
    };
    let mut listed = GraphAccess::clone(&listed);
    listed.patterns.graphs.push("http://e/mine/new".to_owned());
    for scope in [by_prefix, ReadScope::Graphs(Arc::new(listed))] {
        a_pending_graph_counts(&store, scope);
    }
}

fn a_pending_graph_counts(store: &StoreService, scope: ReadScope) {
    let reader = format!("{scope:?}");
    let prepared = store
        .prepare_query(&request("SELECT ?x ?y { ?x :fresh ?y }", scope))
        .unwrap();
    let reasons = |graph: &str| -> Result<Vec<String>, StoreError> {
        let insert = format!("INSERT DATA {{ GRAPH <http://e/{graph}> {{ :s :fresh \"new\" }} }}");
        let ops = vec![StatementOp::Update(SparqlUpdateRequest::new(format!(
            "{PREFIXES}{insert}"
        )))];
        let mut status = None;
        store.run_query_pending_reporting(
            &StatementsRequest::new(ops),
            &prepared,
            &CancellationToken::new(),
            &mut Vec::new(),
            |claim, _| {
                status = Some(told(claim.as_deref()));
                None
            },
        )?;
        Ok(status.expect("a status").1)
    };
    let own = reasons("mine/new").unwrap();
    assert!(own.iter().any(|r| r.contains(UNTOLD)), "{reader}: {own:#?}");
    let theirs = reasons("theirs/new");
    assert!(
        matches!(theirs, Err(StoreError::Forbidden(_))),
        "{reader}: in a graph they can't: {theirs:?}"
    );
}
