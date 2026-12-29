//! What a read is told, and what telling it costs, where the store holds ontology headers beside
//! an equality. A statement about an ontology's node is an annotation unless its property is
//! declared an object or data property (OWL 2 Mapping to RDF, Table 10), and OWL 2 gives an
//! annotation no meaning, so a rules' copy of one by the equality makes the answers unsound
//! (docs/spec/reasoning-semantics.md, "What `complete` refers to").

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    MutationPipeline, QlConsistency, QlRewritingMode, ReadScope, SparqlQueryRequest, StoreConfig,
    StoreService,
};

const PREFIXES: &str = "PREFIX : <http://e/> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
                        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";

/// The modes whose status speaks of the OWL 2 Direct Semantics.
const MODES: [ReasoningMode; 2] = [ReasoningMode::Owl2Ql, ReasoningMode::Owl2Dl];

fn store(mode: ReasoningMode, data: &str) -> MutationPipeline {
    let config = StoreConfig {
        ql_rewriting: QlRewritingMode::On,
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

/// The label of `query` read by `scope`, and whether it is told of the rules' copies.
fn told(pipeline: &MutationPipeline, query: &str, scope: &ReadScope) -> (String, bool) {
    let request = SparqlQueryRequest::new(format!("{PREFIXES}{query}"), scope.clone());
    let status = pipeline
        .store()
        .execute_query(&request)
        .unwrap()
        .completeness;
    let status = status.expect("a status");
    let copies = |text: &str| text.contains("the rules' copies of annotation statements");
    let named = status.reasons.iter().any(|r| copies(&r.text));
    (status.as_str().to_owned(), named)
}

/// The keys scans passed, the runs they searched, and the keys every search compared, while
/// `work` ran on this thread.
#[cfg(debug_assertions)]
fn index_work(work: impl FnOnce()) -> [u64; 3] {
    use nrese_engine::witness::{Site, get};
    let sites = [Site::ScanSteps, Site::RunProbes, Site::SearchWork];
    let before = sites.map(get);
    work();
    std::array::from_fn(|i| get(sites[i]) - before[i])
}

/// Whether each part of `work` is within `more` of `least`'s.
#[cfg(debug_assertions)]
fn within(work: &[u64; 3], least: &[u64; 3], more: [u64; 3]) -> bool {
    (0..3).all(|i| work[i] <= least[i] + more[i])
}

/// Spec (contract A §6.5, the owner's bar item 9: a status pays per read only for what depends
/// on that read): after a version's first read, a read of an ordinary property by a reader of
/// every graph takes as much of the index beside 10 or 1,000 ontology headers as beside none.
#[cfg(debug_assertions)]
#[test]
fn a_read_pays_nothing_for_the_stores_ontology_headers() {
    let mut wrong = Vec::new();
    for mode in MODES {
        let work = [0, 10, 1_000].map(|headers| {
            let mut data = ":a owl:sameAs :b . :x :p :y . ".to_owned();
            for i in 0..headers {
                data += &format!(":o{i} a owl:Ontology ; rdfs:label \"{i}\" ; :by :someone . ");
            }
            let pipeline = store(mode, &data);
            let query = "SELECT ?x ?y { ?x :p ?y }";
            told(&pipeline, query, &ReadScope::All);
            pipeline.store().clear_query_cache();
            index_work(|| {
                told(&pipeline, query, &ReadScope::All);
            })
        });
        // The lists are of the same runs: a few reads more where the vocabulary is known, and
        // each search of a longer list compares some keys more.
        if work.iter().any(|w| !within(w, &work[0], [10, 10, 300])) {
            wrong.push(format!("{mode:?}: {work:?} beside 0, 10 and 1,000 headers"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/spec/reasoning-semantics.md, a restricted reader's status says nothing about
/// graphs they can't read): a read of an ordinary property by a reader by support, beside an
/// equality they see, is bounded by their graphs, whatever headers another graph holds: at most
/// 20 of those typings, a listing of the one stored graph and a seek in their one.
#[cfg(debug_assertions)]
#[test]
fn a_restricted_read_is_bounded_beside_headers_it_cant_read() {
    let scope = ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            prefixes: vec!["http://e/mine/".to_owned()],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }));
    let mut wrong = Vec::new();
    for mode in MODES {
        let work = [0, 10, 1_000].map(|headers| {
            let mut data = ":a owl:sameAs :b . :x :p :y . GRAPH :theirs { :c :by :d . ".to_owned();
            for i in 0..headers {
                data += &format!(":o{i} a owl:Ontology ; rdfs:label \"{i}\" ; :by :someone . ");
            }
            let pipeline = store(mode, &(data + "}"));
            let query = "SELECT ?x ?y { ?x :p ?y }";
            assert!(
                !told(&pipeline, query, &scope).1,
                "{mode:?}: their headers' property"
            );
            pipeline.store().clear_query_cache();
            index_work(|| {
                told(&pipeline, query, &scope);
            })
        });
        if work.iter().any(|w| !within(w, &work[0], [100, 100, 1_000])) {
            wrong.push(format!("{mode:?}: {work:?} beside 0, 10 and 1,000 headers"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (contract A §6.5): beside an equality, a read of three ordinary properties by a reader
/// who may read many graphs, an ontology of 20 statements in each, takes a header's statement
/// once: its index work grows with the headers' statements, not with headers times graphs.
#[cfg(debug_assertions)]
#[test]
fn a_restricted_read_takes_each_header_statement_of_its_graphs_once() {
    let access = GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    };
    let query = "SELECT * { ?x :p ?y . ?x :q ?z . ?x :r ?w }";
    let mut wrong = Vec::new();
    for mode in MODES {
        let work = [50, 200].map(|graphs| {
            let mut data = ":a owl:sameAs :b . :x :p :y ; :q :y ; :r :y . ".to_owned();
            for g in 0..graphs {
                data += &format!("GRAPH <http://e/mine/{g}> {{ :o{g} a owl:Ontology ");
                (0..20).for_each(|i| data += &format!("; :by \"{i}\" "));
                data += ". } ";
            }
            let pipeline = store(mode, &data);
            let by_prefix = GraphAccess {
                patterns: GraphPatterns {
                    prefixes: vec!["http://e/mine/".to_owned()],
                    ..access.patterns.clone()
                },
                ..access.clone()
            };
            let by_list = GraphAccess {
                patterns: GraphPatterns {
                    graphs: (0..graphs).map(|g| format!("http://e/mine/{g}")).collect(),
                    ..access.patterns.clone()
                },
                ..access.clone()
            };
            [by_prefix, by_list].map(|access| {
                let scope = ReadScope::Graphs(Arc::new(access));
                assert!(
                    !told(&pipeline, query, &scope).1,
                    "{mode:?}: :by isn't read"
                );
                pipeline.store().clear_query_cache();
                index_work(|| {
                    told(&pipeline, query, &scope);
                })
            })
        });
        // By hand, for each graph: its header's typing and 21 statements, a seek for these, and its
        // name listed twice by the evaluation. A search compares some ten keys, twice.
        for (graphs, work) in [50, 200].into_iter().zip(&work) {
            for [keys, runs, compared] in work {
                if *keys > 30 * graphs + 200
                    || *runs > 6 * graphs + 200
                    || *compared > 100 * graphs + 1_000
                {
                    wrong.push(format!("{mode:?}, {graphs} graphs: {work:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (contract A §6.5): inside a transaction, whose statements no version keeps an answer
/// for, a read of a property an ontology header states asks the headers up to the first that
/// states it, not all of 1,000.
#[cfg(debug_assertions)]
#[test]
fn a_pending_read_of_a_header_property_stops_at_the_first_header() {
    use nrese_store::{CancellationToken, SparqlUpdateRequest, StatementOp, StatementsRequest};
    let [few, many] = [10, 1_000].map(|headers| {
        let mut data = ":a owl:sameAs :b . ".to_owned();
        for i in 0..headers {
            data += &format!(":o{i} a owl:Ontology ; :by :someone . ");
        }
        let pipeline = store(ReasoningMode::Owl2Ql, &data);
        let ask = format!("{PREFIXES}ASK {{ ?x :by ?y }}");
        let ask = SparqlQueryRequest::new(ask, ReadScope::All);
        let prepared = pipeline.store().prepare_query(&ask).unwrap();
        let read = || {
            let insert = format!("{PREFIXES}INSERT DATA {{ :new :p :y }}");
            let ops = vec![StatementOp::Update(SparqlUpdateRequest::new(insert))];
            let mut told = false;
            (pipeline.store())
                .run_query_pending_reporting(
                    &StatementsRequest::new(ops),
                    &prepared,
                    &CancellationToken::new(),
                    &mut Vec::new(),
                    |claim, _| {
                        let status = claim.expect("a status");
                        let copies = "the rules' copies of annotation statements";
                        told = status.reasons.iter().any(|r| r.text.contains(copies));
                        None
                    },
                )
                .unwrap();
            assert!(told, "{headers} headers");
        };
        read();
        index_work(read)
    });
    let told = format!("{many:?} beside 1,000 headers, {few:?} beside 10");
    assert!(within(&many, &few, [50, 50, 1_000]), "{told}");
}

/// Spec (the module's): a read of a property of a statement about an ontology's node, beside
/// an equality, is `unsound` and told of the copies; an ordinary property's is not. Each commit
/// is told as it leaves the store: a header it adds, the property it declares an object
/// property, the header it takes away. So for a reader of every graph and one by support, who
/// under `owl2-dl` is told `not-certified` of every read, and nothing more.
#[test]
fn a_header_property_beside_an_equality_is_told_of_its_copies_at_every_version() {
    let by_support = ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }));
    let mut wrong = Vec::new();
    for mode in MODES {
        let data = ":a owl:sameAs :b . :o a owl:Ontology ; :by :a . :x :p :y .";
        let pipeline = store(mode, data);
        for (step, change, by, p) in [
            ("the first version", None, true, false),
            (
                "a header stating :p",
                Some("INSERT DATA { :o2 a owl:Ontology ; :p :y }"),
                true,
                true,
            ),
            (
                ":by an object property",
                Some("INSERT DATA { :by a owl:ObjectProperty }"),
                false,
                true,
            ),
            (
                "the second header gone",
                Some("DELETE DATA { :o2 a owl:Ontology }"),
                false,
                false,
            ),
        ] {
            if let Some(change) = change {
                update(&pipeline, change);
            }
            for (reader, scope) in [
                ("every graph", &ReadScope::All),
                ("by support", &by_support),
            ] {
                for (query, copies) in [
                    ("SELECT ?x ?y { ?x :by ?y }", by),
                    ("SELECT ?x ?y { ?x :p ?y }", p),
                    ("SELECT ?x ?q ?y { ?x ?q ?y }", by || p),
                ] {
                    let found = told(&pipeline, query, scope);
                    let uncertified = mode == ReasoningMode::Owl2Dl && reader == "by support";
                    let right = match (uncertified, copies) {
                        (true, _) => found == ("not-certified".to_owned(), false),
                        (false, true) => found == ("unsound".to_owned(), true),
                        (false, false) => !found.1,
                    };
                    if !right {
                        wrong.push(format!("{mode:?}, {step}, {reader}, {query}: {found:?}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
