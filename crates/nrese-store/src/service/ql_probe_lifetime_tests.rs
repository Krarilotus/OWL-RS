//! A reader holding a publication keeps what the QL rewriting asked of the data for it
//! (docs/design/ql-rewriting.md §3) across a later publication that starts the rewriting
//! anew: the held publication's rewriting stays its own.

use nrese_reasoner::rulesets::Ruleset;
use nrese_sparql::{QueryOptions, QueryResults, evaluate_query, ql_report};
use nrese_sparql_syntax::SparqlParser;

use super::{Certificate, StoreService};
use crate::{BulkLoadRequest, GraphTarget, InvalidStatements, QlRewritingMode, StoreConfig};

/// Nine generating classes `:Gi ⊑ ∃:Pi.:Ai`, `:a` in each, the trees of the first eight
/// stated; sixteen more `:Hj ⊑ ∃:Qj.:Cj` with no individual.
fn data() -> String {
    let mut text = "@prefix : <http://e/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n"
        .to_owned();
    for i in 0..9 {
        text.push_str(&format!(
            ":G{i} rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :P{i} ;
                 owl:someValuesFrom :A{i} ] . :a a :G{i} .\n"
        ));
    }
    for i in 0..8 {
        text.push_str(&format!(":a :P{i} :b{i} . :b{i} a :A{i} .\n"));
    }
    for j in 0..16 {
        text.push_str(&format!(
            ":H{j} rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :Q{j} ;
                 owl:someValuesFrom :C{j} ] .\n"
        ));
    }
    text
}

/// The nine witnesses' pattern (nine questions, `:a` through the ninth witness).
fn nine() -> String {
    (0..9)
        .map(|i| format!("?x <http://e/P{i}> ?y{i} . ?y{i} a <http://e/A{i}> ."))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sixteen one-witness arms that spend the allowance of questions, then the nine witnesses'
/// pattern: read cold, its witnesses' 512 sets pass the bound on branches.
fn long() -> String {
    let mut arms: Vec<String> = (0..16)
        .map(|j| format!("{{ ?x <http://e/Q{j}> ?z{j} . ?z{j} a <http://e/C{j}> }}"))
        .collect();
    arms.push(format!("{{ {} }}", nine()));
    format!("SELECT ?x WHERE {{ {} }}", arms.join(" UNION "))
}

/// A reader holds the publication its first read answered from (the nine witnesses'
/// pattern, then the long query); the rewriting is switched off and on, and a query runs on
/// the new publication. Expected: the held reader's long query answers as it did before,
/// from its own publication's kept answers (`:a`, no bound reached), asking the data nothing
/// (a rewriting shared with the new publication would have to ask its questions again).
#[test]
fn a_reader_holding_a_publication_keeps_its_answers_across_the_rewriting_started_anew() {
    let store = StoreService::new(StoreConfig {
        ql_rewriting: QlRewritingMode::On,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("case.ttl");
    std::fs::write(&file, data()).unwrap();
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(InvalidStatements::Strict),
        })
        .unwrap();
    store.rematerialise(Ruleset::Owl2Ql).unwrap();
    let held = store.engine.snapshot();
    let ql = held
        .certificate()
        .and_then(Certificate::rewriting_in)
        .expect("the publication's QL rewriting");
    let options = QueryOptions {
        ql: Some(ql),
        ..QueryOptions::default()
    };
    let read = |text: &str| {
        #[expect(clippy::disallowed_methods)] // the test's own text
        let query = SparqlParser::new().parse_query(text).unwrap();
        let report = ql_report(&held, &query, &options).unwrap().unwrap();
        let QueryResults::Solutions(rows) = evaluate_query(&held, &query, &options).unwrap() else {
            panic!("solutions expected");
        };
        let mut rows: Vec<String> = rows
            .map(|row| row.unwrap().get("x").unwrap().to_string())
            .collect();
        rows.sort();
        let answer = (rows, report.limits, format!("{:?}", report.completeness));
        (answer, report.checks)
    };
    read(&format!("SELECT ?x WHERE {{ {} }}", nine()));
    let (before, _) = read(&long());
    assert_eq!(
        (&before.0, &before.1),
        (&vec!["<http://e/a>".to_owned()], &Vec::<&str>::new()),
        "the held reader's long query, its nine answers kept: {before:?}"
    );
    // Both of its reads kept their answers: read again now, it asks nothing.
    assert_eq!(
        read(&long()),
        (before.clone(), 0),
        "the held reader's long query read again"
    );
    store.set_ql_rewriting(QlRewritingMode::Off);
    store.set_ql_rewriting(QlRewritingMode::On);
    store.execute_query_str(&long()).unwrap();
    assert_eq!(
        read(&long()),
        (before, 0),
        "the held reader's long query after the rewriting was started anew: its answer and \
         the questions it asked of the data"
    );
}
