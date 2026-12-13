//! What the QL rewriting asked of the data (docs/design/ql-rewriting.md §3) is kept for a
//! publication and those that follow it with the same rewriting, never across a publication
//! that starts it anew: the rewriting switched off and on, its closure changed, the
//! `owl2-dl` mode switched on and off, or other rules registered and the original
//! registration restored. A query read after such a change answers as on a store opened on
//! the same data.

use crate::ql_rewriting_tests::store;
use nrese_reasoner::rulesets::Ruleset;
use nrese_store::{
    GraphResultFormat, QlRewritingMode, SolutionsResultFormat, SparqlQueryRequest, StoreService,
};

const HEAD: &str = "@prefix : <http://e/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";

/// Nine generating classes `:Gi ⊑ ∃:Pi.:Ai`, `:a` in each, with the trees of the first eight
/// stated (`:a :Pi :bi . :bi a :Ai`) and the ninth's anonymous; and sixteen more `:Hj ⊑
/// ∃:Qj.:Cj` with no individual.
fn data() -> String {
    let mut text = HEAD.to_owned();
    for i in 0..9 {
        text.push_str(&format!(
            ":G{i} rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :P{i} ;
                 owl:someValuesFrom :A{i} ] .
             :a a :G{i} .\n"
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

/// The nine witnesses' pattern: `?x :Pi ?yi . ?yi a :Ai` for each. Alone it asks nine
/// questions of the data (the default allows 16): eight trees are stated, so one witness
/// stays and `:a` is an answer through the ninth.
fn nine() -> String {
    (0..9)
        .map(|i| format!("?x <http://e/P{i}> ?y{i} . ?y{i} a <http://e/A{i}> ."))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sixteen arms, each a witness of its own (`?x :Qj ?zj . ?zj a :Cj`), that spend the
/// allowance of questions, then the nine witnesses' pattern.
fn long() -> String {
    let mut arms: Vec<String> = (0..16)
        .map(|j| format!("{{ ?x <http://e/Q{j}> ?z{j} . ?z{j} a <http://e/C{j}> }}"))
        .collect();
    arms.push(format!("{{ {} }}", nine()));
    format!("SELECT ?x WHERE {{ {} }}", arms.join(" UNION "))
}

/// A query's rows (sorted), the bounds its rewriting reached, and its completeness.
fn answer(store: &StoreService, query: &str) -> (Vec<String>, Vec<&'static str>, String) {
    let mut request = SparqlQueryRequest::all(query);
    request.solutions_format = SolutionsResultFormat::Tsv;
    let result = store
        .execute_query(&request)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let mut rows: Vec<String> = String::from_utf8(result.payload)
        .unwrap()
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect();
    rows.sort();
    let (limits, completeness) = result
        .ql
        .map(|r| (r.limits, format!("{:?}", r.completeness)))
        .unwrap_or_default();
    (rows, limits, completeness)
}

/// The long query on a store that read the nine witnesses' pattern, then went through
/// `change`, against the long query on a store opened on the same data. Read first, the
/// long query's sixteen arms spend the allowance, the nine witnesses' questions go unasked,
/// and 512 sets of witnesses pass the bound on branches (256): the pattern runs as written,
/// without `:a`, and says so.
fn after(change: &str, apply: impl FnOnce(&StoreService)) {
    let (kept_dir, opened_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let kept = store(&data(), kept_dir.path(), Ruleset::Owl2Ql, true);
    let alone = answer(&kept, &format!("SELECT ?x WHERE {{ {} }}", nine()));
    apply(&kept);
    let opened = store(&data(), opened_dir.path(), Ruleset::Owl2Ql, true);
    let got = answer(&kept, &long());
    let expected = answer(&opened, &long());
    assert_eq!(
        got, expected,
        "the long query after {change} (the nine witnesses' pattern answered {alone:?} \
         before), against a store opened on the same data"
    );
}

/// Across the QL rewriting switched off and on again with no write.
#[test]
fn a_query_after_the_rewriting_switched_off_and_on_answers_as_a_store_opened_on_its_data() {
    after("the rewriting switched off and on", |store| {
        store.set_ql_rewriting(QlRewritingMode::Off);
        store.set_ql_rewriting(QlRewritingMode::On);
    });
}

/// Across the closure changed to `owl2-rl` and back to `owl2-ql` on the same data. A guard,
/// not a red: `owl2-rl`'s axioms change the inferred stack, so the first publication's
/// snapshot identity can't come back and even a rewriting shared across the change passes.
#[test]
fn a_query_after_the_closure_changed_and_back_answers_as_a_store_opened_on_its_data() {
    after("the closure changed to owl2-rl and back", |store| {
        store.rematerialise(Ruleset::Owl2Rl).unwrap();
        store.rematerialise(Ruleset::Owl2Ql).unwrap();
    });
}

/// Across the `owl2-dl` mode switched on (no QL rewriting: its bounds answer) and off again
/// with no write.
#[test]
fn a_query_after_the_dl_mode_switched_on_and_off_answers_as_a_store_opened_on_its_data() {
    after("the owl2-dl mode switched on and off", |store| {
        store.use_dl(true, false);
        store.use_dl(false, false);
    });
}

/// Across other rules registered (the stack read as stored, no rewriting for its queries) and
/// the original registration restored, with no write: neither changes the snapshot identity.
#[test]
fn a_query_after_other_rules_registered_and_restored_answers_as_a_store_opened_on_its_data() {
    after("RDFS registered and OWL 2 QL restored", |store| {
        store.use_reasoning_rules(Some(Ruleset::Rdfs.into()));
        store.use_reasoning_rules(Some(Ruleset::Owl2Ql.into()));
    });
}

/// The data's `owl2-rl` closure as N-Triples: every statement a store under `owl2-rl` holds
/// or derives from it.
fn rl_closure() -> String {
    let dir = tempfile::tempdir().unwrap();
    let rl = store(&data(), dir.path(), Ruleset::Owl2Rl, true);
    let mut request = SparqlQueryRequest::all("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }");
    request.graph_format = GraphResultFormat::NTriples;
    String::from_utf8(rl.execute_query(&request).unwrap().payload).unwrap()
}

/// Spec (docs/design/ql-rewriting.md §3 and §4): a rewriting over the `owl2-ql` closure and
/// one over the `owl2-rl` closure never share what they asked of the data. The data is its
/// own `owl2-rl` closure, stated, so neither closure derives anything and the snapshot's
/// identity stays the same across the change: answers kept for it under `owl2-ql` would
/// still be read under `owl2-rl`. The long query after the change answers as on a store
/// opened under `owl2-rl` on the same data.
#[test]
fn a_query_after_the_closure_changed_at_the_same_snapshot_answers_as_a_store_opened_on_its_data() {
    let closed = rl_closure();
    let (kept_dir, opened_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let kept = store(&closed, kept_dir.path(), Ruleset::Owl2Ql, true);
    let alone = answer(&kept, &format!("SELECT ?x WHERE {{ {} }}", nine()));
    let before = kept.read_snapshot(None).unwrap().identity();
    kept.rematerialise(Ruleset::Owl2Rl).unwrap();
    let after = kept.read_snapshot(None).unwrap().identity();
    assert_eq!(
        before, after,
        "setup: the change of closure must keep the snapshot's identity"
    );
    let opened = store(&closed, opened_dir.path(), Ruleset::Owl2Rl, true);
    let got = answer(&kept, &long());
    let expected = answer(&opened, &long());
    assert_eq!(
        got, expected,
        "the long query after the closure changed to owl2-rl at the same snapshot (the nine \
         witnesses' pattern answered {alone:?} under owl2-ql before), against a store opened \
         under owl2-rl on the same data"
    );
}
