//! What a QL read does after a publication (docs/design/ql-rewriting.md §7). The store keeps
//! one rewriting per closure across its publications: a read after a commit that maintained
//! the closure brings the compiled schema forward by the commit's membership changes, and
//! compiles only what the schema's change needs; a read after a publication with no record
//! of its changes reads the schema again, and answers as a store opened on the same data.

use std::sync::Arc;

use crate::ql_rewriting_tests::store;
use crate::support::Writes;
use nrese_reasoner::rulesets::Ruleset;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    BulkLoadRequest, GraphTarget, MutationPipeline, QlRewritingMode, SparqlQueryRequest,
    SparqlUpdateRequest, StoreService,
};

const E: &str = "http://e/";
const HEAD: &str = "@prefix : <http://e/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";

/// A query's rows (`x=…`, sorted), the store's claim and its reasons.
type Answer = (Vec<String>, String, Vec<String>);

/// What the schema reads did: expressions walked and TBoxes compiled.
type Work = (usize, usize);

/// A route a publication takes without a record of its changes: its name, what it does to
/// a store (and its directory), and the data a store opened afterwards holds.
type Route<'a> = (&'a str, &'a dyn Fn(&StoreService, &std::path::Path), String);

/// A query's answer, and what the schema reads did meanwhile.
fn read(store: &StoreService, query: &str) -> (Answer, Work) {
    let _ = nrese_sparql::ql::take_schema_work();
    let result = store
        .execute_query(&SparqlQueryRequest::all(query))
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let work = nrese_sparql::ql::take_schema_work();
    let json: serde_json::Value = serde_json::from_slice(&result.payload).unwrap();
    let mut rows: Vec<String> = json["results"]["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .map(|row| format!("x={}", row["x"]["value"].as_str().unwrap_or("?")))
        .collect();
    rows.sort();
    let (claim, reasons) = match &result.completeness {
        Some(c) => (
            c.as_str().to_owned(),
            c.reasons.iter().map(|r| r.text.clone()).collect(),
        ),
        None => ("none".to_owned(), Vec::new()),
    };
    ((rows, claim, reasons), work)
}

/// Writes the update `text` through `pipeline`, which registers its reasoner's rules with
/// the store (none: the write doesn't maintain the closure).
fn update(pipeline: &MutationPipeline, text: &str) {
    let request = format!(
        "PREFIX : <{E}> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> {text}"
    );
    pipeline
        .execute_update(&SparqlUpdateRequest::new(&request))
        .unwrap_or_else(|e| panic!("{text}: {e}"));
}

/// One compile per schema, not per write: with 20 generating restrictions `:Bi ⊑ ∃:Si.:A`
/// of three members each, written through a pipeline with the owl2-ql reasoner (its commits
/// maintain the closure), the first read walks every expression and compiles once. After a commit
/// adding a member to one restriction that has members already (a new individual, after
/// them in the store's order, so the membership the schema holds is unchanged), the next
/// read walks that one change and compiles nothing; after a commit of an ordinary edge, it
/// walks and compiles nothing. The answers stay `:b0` (`:B0 ⊑ ∃:S0.:A`): an individual
/// asserted into the blank restriction is no answer the rewriting gives, only a warning.
#[test]
fn a_maintained_commit_leaves_the_next_read_its_changes_alone_to_walk() {
    let mut text = HEAD.to_owned();
    for i in 0..20 {
        text.push_str(&format!(
            "_:e{i} a owl:Restriction ; owl:onProperty :S{i} ; owl:someValuesFrom :A .
             :B{i} rdfs:subClassOf _:e{i} .
             :m{i}_0 a _:e{i} . :m{i}_1 a _:e{i} . :m{i}_2 a _:e{i} .\n"
        ));
    }
    text.push_str(":b0 a :B0 .\n");
    let dir = tempfile::tempdir().unwrap();
    let store = store(&text, dir.path(), Ruleset::Owl2Ql, true);
    let pipeline = MutationPipeline::new(
        Arc::new(store.clone()),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Ql,
        ))),
    );
    let query = format!("SELECT ?x WHERE {{ ?x <{E}S0> ?y }}");
    let rows =
        |names: &[&str]| -> Vec<String> { names.iter().map(|n| format!("x={E}{n}")).collect() };
    let ((first, _, _), work) = read(&store, &query);
    assert_eq!(first, rows(&["b0"]), "the first read");
    assert_eq!(work, (20, 1), "the first read: (walked, compiled)");
    let mut wrong = Vec::new();
    for (commit, change, answers, expected) in [
        (
            "a member added to the first restriction",
            "INSERT { :new a ?e } WHERE { ?e owl:onProperty :S0 }",
            &["b0"][..],
            (1, 0),
        ),
        (
            "an ordinary edge",
            "INSERT DATA { :b0 :knows :m0_0 }",
            &["b0"][..],
            (0, 0),
        ),
    ] {
        update(&pipeline, change);
        let ((got, _, _), work) = read(&store, &query);
        if got != rows(answers) {
            wrong.push(format!("{commit}: answers {got:?}"));
        } else if work != expected {
            wrong.push(format!(
                "{commit}: {work:?} (walked, compiled), expected {expected:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Each publication with no record of its changes is read afresh: after it, the next read's
/// answers, claim and QL warning are those of a store opened on the same data. Over
/// `:B0 ⊑ ∃:S0.:A` with `:b0 a :B0`, and `rdf:List` the only member of the intersection of
/// `:C` and `:D` (a reserved name the reader leaves out: the warning), each read warm first,
/// under owl2-ql:
/// - a bulk load appending `:B1 ⊑ :B0`, `:b1 a :B1`, then the closure rebuilt;
/// - a write the rules don't maintain (none registered) deleting `rdf:List`'s membership,
///   then the closure rebuilt;
/// - the inferences cleared and rebuilt (the asserted statements unchanged);
/// - the QL rewriting switched off and on again.
///
/// The rebuild keeps the asserted state the schema was read at, and its next read reuses
/// the schema with nothing walked or compiled (`(0, 0)`), the memberships being read from
/// asserted statements alone.
#[test]
fn a_publication_without_a_record_of_its_changes_reads_as_a_store_opened_on_its_data() {
    let base = format!(
        "{HEAD}:B0 rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :S0 ;
             owl:someValuesFrom :A ] .
         :b0 a :B0 . :c a :C . rdf:List a _:x . _:x owl:intersectionOf ( :C :D ) .\n"
    );
    let queries = [
        format!("SELECT ?x WHERE {{ ?x <{E}S0> ?y }}"),
        format!("SELECT ?x WHERE {{ ?x a <{E}C> }}"),
    ];
    let appended = ":B1 rdfs:subClassOf :B0 . :b1 a :B1 .\n";
    let routes: [Route<'_>; 4] = [
        (
            "a bulk load",
            &|store, dir| {
                let file = dir.join("appended.ttl");
                std::fs::write(&file, format!("{HEAD}{appended}")).unwrap();
                store
                    .bulk_load(&BulkLoadRequest {
                        files: vec![file],
                        replace: false,
                        graph: GraphTarget::DefaultGraph,
                        invalid: Some(nrese_store::InvalidStatements::Strict),
                    })
                    .unwrap();
                store.rematerialise(Ruleset::Owl2Ql).unwrap();
            },
            format!("{base}{appended}"),
        ),
        (
            "a write the rules don't maintain",
            &|store, _| {
                update(&store.writer(), "DELETE WHERE { rdf:List a ?e }");
                store.rematerialise(Ruleset::Owl2Ql).unwrap();
            },
            base.replace("rdf:List a _:x . ", ""),
        ),
        (
            "the inferences cleared and rebuilt",
            &|store, _| {
                store.clear_inferred().unwrap();
                store.rematerialise(Ruleset::Owl2Ql).unwrap();
            },
            base.clone(),
        ),
        (
            "the QL rewriting switched off and on",
            &|store, _| {
                store.set_ql_rewriting(QlRewritingMode::Off);
                store.set_ql_rewriting(QlRewritingMode::On);
            },
            base.clone(),
        ),
    ];
    let mut wrong = Vec::new();
    let mut rebuild_work = None;
    for (route, apply, after) in &routes {
        let dir = tempfile::tempdir().unwrap();
        let routed = store(&base, dir.path(), Ruleset::Owl2Ql, true);
        for query in &queries {
            read(&routed, query);
        }
        apply(&routed, dir.path());
        let opened_dir = tempfile::tempdir().unwrap();
        let opened = store(after, opened_dir.path(), Ruleset::Owl2Ql, true);
        for (q, query) in queries.iter().enumerate() {
            let (told, work) = read(&routed, query);
            let (expected, _) = read(&opened, query);
            if told != expected {
                wrong.push(format!(
                    "{route}, query {q}: {told:?}, a store opened on its data: {expected:?}"
                ));
            }
            if q == 0 && route.starts_with("the inferences") {
                rebuild_work = Some(work);
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(
        rebuild_work,
        Some((0, 0)),
        "the read after the rebuild: (walked, compiled)"
    );
}
