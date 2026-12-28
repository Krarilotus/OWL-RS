//! A literal of a datatype of the OWL 2 datatype map, or of another of XML Schema's such as
//! `xsd:date`, whose lexical form is outside that datatype's lexical space is ill-typed (RDF 1.1 Concepts §3.3). OWL 2 doesn't admit one
//! (Structural Specification §5.7), and under D-entailment it is unsatisfiable (RDF 1.1
//! Semantics §7.2): the store's rules see no clash in it without a range, so under
//! `owl2-dl` and `owl2-ql`, while the store holds one, no read that rests on reasoning is
//! told `complete`. DL withholds its verdict and names the literal. QL is undecided with
//! the invalid-literal cause.

use std::{path::Path, sync::Arc};

use crate::support::Writes;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    ConsistencyStatus, MutationCommand, MutationPipeline, MutationTicket, Requester,
    SolutionsResultFormat, SparqlQueryRequest, SparqlUpdateRequest, StatementOp, StatementsRequest,
    StoreConfig, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://example.org/> \
     PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
     PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// A read that touches no literal: the store's word on every read is withheld.
const READ: &str = "SELECT ?x WHERE { ?x a :U }";

/// The words every withheld status's reason holds.
const REASON: &str = "ill-typed";

/// The ill-typed literals, by the lexical form the reason names: an integer outside
/// `xsd:integer`'s lexical space (the case found), a boolean outside `xsd:boolean`'s, a
/// string with a character XML 1.0 doesn't allow (the map's `xsd:string`), and three of
/// datatypes outside the map: a day no year has, no duration, and `xsd:error`, whose lexical
/// space is empty.
const ILL_TYPED: [(&str, &str); 6] = [
    ("\"2001-02-29\"^^xsd:date", "\"2001-02-29\""),
    ("\"1 year\"^^xsd:duration", "\"1 year\""),
    ("\"x\"^^xsd:error", "\"x\""),
    ("\"abc\"^^xsd:integer", "\"abc\""),
    ("\"yes\"^^xsd:boolean", "\"yes\""),
    ("\"zz\\u0001\"", "\"zz"),
];

const RULESETS: [&str; 2] = ["owl2-dl", "owl2-ql"];

fn mode(ruleset: &str) -> ReasoningMode {
    match ruleset {
        "owl2-dl" => ReasoningMode::Owl2Dl,
        "owl2-ql" => ReasoningMode::Owl2Ql,
        "owl2-rl" => ReasoningMode::Owl2Rl,
        other => panic!("no ruleset {other}"),
    }
}

fn open(ruleset: &str, dir: Option<&Path>) -> MutationPipeline {
    let config = dir
        .map_or_else(StoreConfig::in_memory, StoreConfig::on_disk)
        .with_ql_consistency(nrese_store::QlConsistency::On);
    let store = Arc::new(StoreService::new(config).expect("store"));
    over(&store, ruleset)
}

/// A pipeline of `ruleset` over `store`, as a repository registers its mode.
fn over(store: &Arc<StoreService>, ruleset: &str) -> MutationPipeline {
    MutationPipeline::new(
        Arc::clone(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode(
            ruleset,
        )))),
    )
}

fn commit(pipeline: &MutationPipeline, body: &str) -> Result<(), String> {
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{body}"))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

fn update(pipeline: &MutationPipeline, body: &str) {
    commit(pipeline, body).unwrap_or_else(|error| panic!("{body}: {error}"));
}

/// [`READ`]'s word and its reasons' texts.
fn read(store: &StoreService) -> (String, Vec<String>) {
    let mut request = SparqlQueryRequest::all(format!("{PREFIXES}{READ}"));
    request.solutions_format = SolutionsResultFormat::Json;
    let result = store.execute_query(&request).expect("read");
    let status = result.completeness.expect("a reasoned read has a status");
    let reasons = status.reasons.iter().map(|r| r.text.clone()).collect();
    (status.as_str().to_owned(), reasons)
}

/// What `store` says of itself, as `case: word reasons, consistency`, where it is not
/// withheld for an ill-typed literal naming `named` (`None`: naming any), with its
/// consistency `unknown`.
fn not_withheld(store: &StoreService, case: &str, named: Option<&str>) -> Option<String> {
    let (word, reasons) = read(store);
    let consistency = store.consistency();
    let reason = reasons
        .iter()
        .any(|r| r.contains(REASON) && named.is_none_or(|n| r.contains(n)));
    let withheld = word != "complete"
        && if case.starts_with("owl2-ql") {
            reasons.iter().any(|r| r.contains("invalid-literal"))
                && matches!(
                    consistency,
                    ConsistencyStatus::Undecided {
                        why: nrese_store::WhyUndecided::OutsideQl,
                        ..
                    }
                )
        } else {
            reason && consistency == ConsistencyStatus::Unknown
        };
    (!withheld).then(|| format!("{case}: {word} {reasons:?}, {consistency:?}"))
}

/// The well-typed control is complete and consistent under either profile.
fn not_as_well_typed(store: &StoreService, case: &str) -> Option<String> {
    let (word, reasons) = read(store);
    let consistency = store.consistency();
    let expected = word == "complete" && consistency == ConsistencyStatus::Consistent;
    (!expected).then(|| format!("{case}: {word} {reasons:?}, {consistency:?}"))
}

fn assert_none(unmet: &[String], what: &str) {
    assert!(unmet.is_empty(), "{what}:\n{}", unmet.join("\n"));
}

/// Spec: the ruling on the reference route (an ill-typed literal leaves the store
/// `Consistent` and its reads `complete`): with `:a :d "abc"^^xsd:integer` and no range on
/// `:d`, the commit is applied, the read is withheld naming the literal, and the consistency
/// is `unknown`. The same for each ill-typed literal of [`ILL_TYPED`].
#[test]
fn a_store_holding_an_ill_typed_literal_is_told_neither_complete_nor_consistent() {
    let mut unmet = Vec::new();
    for ruleset in RULESETS {
        for (literal, named) in ILL_TYPED {
            let pipeline = open(ruleset, None);
            update(&pipeline, &format!("INSERT DATA {{ :a :d {literal} }}"));
            let case = format!("{ruleset} {literal}");
            unmet.extend(not_withheld(pipeline.store(), &case, Some(named)));
        }
    }
    assert_none(
        &unmet,
        "a store holding an ill-typed literal is told otherwise",
    );
}

/// OWL 2 RL's rules read no literal of a datatype outside the map (OWL 2 Profiles §4.3, table 8),
/// so an invalid one changes nothing under `owl2-rl`: the consistency, the word and the rows are
/// those of a store with a valid one.
#[test]
fn an_invalid_date_changes_nothing_under_owl2_rl() {
    let told = |schema: &str, date: &str| {
        let pipeline = open("owl2-rl", None);
        let data =
            format!("INSERT DATA {{ :a :d {date} ; a :V . :V rdfs:subClassOf :U . {schema} }}");
        update(&pipeline, &data);
        let store = pipeline.store();
        let mut request = SparqlQueryRequest::all(format!("{PREFIXES}{READ}"));
        request.solutions_format = SolutionsResultFormat::Json;
        let rows = store.execute_query(&request).expect("read").payload;
        let rows = String::from_utf8(rows).expect("text");
        assert!(rows.contains("http://example.org/a"), "{rows}");
        (store.consistency(), read(store), rows)
    };
    for schema in ["", ":d rdfs:range xsd:date"] {
        let valid = told(schema, "\"2000-02-29\"^^xsd:date");
        assert_eq!(valid.0, ConsistencyStatus::Consistent, "{schema}");
        assert_eq!(told(schema, "\"2001-02-29\"^^xsd:date"), valid, "{schema}");
    }
}

/// A store whose undecided commits are refused (`gates.undecided = "refuse"`) with the OWL 2 QL
/// check on takes an ill-typed label of either kind alike: the check withholds its verdict for
/// `"x"^^xsd:integer`, and for an invalid date by the same rule.
#[test]
fn a_strict_ql_check_treats_an_invalid_date_as_an_ill_typed_integer() {
    let outcome = |label: &str| {
        let config = StoreConfig {
            gates_undecided: nrese_store::UndecidedPolicy::Refuse,
            ..StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On)
        };
        let pipeline = over(
            &Arc::new(StoreService::new(config).expect("store")),
            "owl2-ql",
        );
        update(&pipeline, "INSERT DATA { :a a :U }");
        let written = commit(
            &pipeline,
            &format!("INSERT DATA {{ :a rdfs:label {label} }}"),
        );
        println!("LABEL {label}: {written:?}");
        written.is_ok()
    };
    assert!(outcome("\"2000-02-29\"^^xsd:date"), "a valid label");
    assert_eq!(
        outcome("\"2001-02-29\"^^xsd:date"),
        outcome("\"x\"^^xsd:integer")
    );
}

/// An invalid literal of a datatype outside the map refuses no write: an update and a load are
/// taken in each mode, under the datatype's own range too.
#[test]
fn an_invalid_literal_of_a_datatype_outside_the_map_refuses_no_write() {
    let mut unmet = Vec::new();
    for ruleset in ["owl2-rl", "owl2-ql", "owl2-dl"] {
        for (literal, range) in [
            ("\"2001-02-29\"^^xsd:date", "xsd:date"),
            ("\"1 year\"^^xsd:duration", "xsd:duration"),
            ("\"x\"^^xsd:error", "xsd:error"),
        ] {
            let data = [
                format!(":a :d {literal} ."),
                format!(":d a owl:DatatypeProperty ; rdfs:range {range} . :a :d {literal} ."),
            ];
            for data in data {
                let pipeline = open(ruleset, None);
                if let Err(why) = commit(&pipeline, &format!("INSERT DATA {{ {data} }}")) {
                    unmet.push(format!("{ruleset}, an update, {data}: {why}"));
                }
                let dir = tempfile::tempdir().expect("dir");
                let file = dir.path().join("data.ttl");
                let prefixes = PREFIXES
                    .replace("PREFIX ", "@prefix ")
                    .replace("> ", "> . ");
                std::fs::write(&file, format!("{prefixes}{data}")).expect("the file");
                let pipeline = open(ruleset, None);
                let loaded = pipeline.store().bulk_load(&nrese_store::BulkLoadRequest {
                    files: vec![file],
                    replace: false,
                    graph: nrese_store::GraphTarget::DefaultGraph,
                    invalid: Some(nrese_store::InvalidStatements::Strict),
                });
                if let Err(why) = loaded {
                    unmet.push(format!("{ruleset}, a load, {data}: {why}"));
                }
            }
        }
    }
    assert_none(&unmet, "a write is refused");
}

/// A well-typed literal keeps the profile's normal verdict. Under an integer range, both
/// profiles refuse the ill-typed literal: DL, and QL by the ranged datatype check, which runs
/// beside the assessment as on v1.5.0 (docs/spec/reasoning-semantics.md, consistency).
#[test]
fn a_well_typed_literal_keeps_the_word_and_a_range_still_refuses_an_ill_typed_one() {
    let mut unmet = Vec::new();
    for ruleset in RULESETS {
        let pipeline = open(ruleset, None);
        update(&pipeline, "INSERT DATA { :a :d \"5\"^^xsd:integer }");
        unmet.extend(not_as_well_typed(
            pipeline.store(),
            &format!("{ruleset} well-typed"),
        ));
        let ranged = open(ruleset, None);
        update(&ranged, "INSERT DATA { :d rdfs:range xsd:integer }");
        let applied = commit(&ranged, "INSERT DATA { :a :d \"abc\"^^xsd:integer }");
        if applied.is_ok() {
            unmet.push(format!("{ruleset}: under a range the commit is applied"));
        }
    }
    assert_none(&unmet, "a control is told otherwise");
}

/// The state holds across a restart: the store, written on disk, reopened without a rebuild,
/// still withholds its first read and its consistency; a well-typed store, reopened so,
/// reports the profile's normal verdict at its first read.
#[test]
fn a_store_reopened_without_a_rebuild_still_withholds() {
    let mut unmet = Vec::new();
    for ruleset in RULESETS {
        for (literal, ill_typed) in [
            ("\"abc\"^^xsd:integer", true),
            ("\"5\"^^xsd:integer", false),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            {
                let before = open(ruleset, Some(dir.path()));
                update(&before, &format!("INSERT DATA {{ :a :d {literal} }}"));
            }
            let after = open(ruleset, Some(dir.path()));
            assert!(
                after.store().last_materialisation().is_none(),
                "{ruleset}: the reopened store was rematerialised"
            );
            let case = format!("{ruleset} {literal}");
            // Under `owl2-dl` the consistency is the first need, under `owl2-ql` the read.
            let first = (ruleset == "owl2-dl").then(|| after.store().consistency());
            let want = match ill_typed {
                true => ConsistencyStatus::Unknown,
                false => ConsistencyStatus::Consistent,
            };
            if first.as_ref().is_some_and(|first| *first != want) {
                unmet.push(format!("{case}: asked first, {first:?}"));
            }
            unmet.extend(match ill_typed {
                true => not_withheld(after.store(), &case, Some("\"abc\"")),
                false => not_as_well_typed(after.store(), &case),
            });
        }
    }
    assert_none(&unmet, "a reopened store is told otherwise");
}

/// Spec (docs/spec/reasoning-semantics.md, a read inside a transaction reads its pending
/// statements): a read inside a transaction that deleted the ill-typed literal's last statement
/// isn't told that the store holds that literal, and one inside another transaction still is.
#[test]
fn a_literal_a_transaction_deleted_is_not_named_inside_it() {
    let pipeline = open("owl2-dl", None);
    update(&pipeline, "INSERT DATA { :a :d \"abc\"^^xsd:integer }");
    let store = pipeline.store();
    let (_, reasons) = read(store);
    let named = |reasons: &[String]| reasons.iter().any(|r| r.contains("\"abc\""));
    assert!(named(&reasons), "setup: {reasons:?}");
    let request = SparqlQueryRequest::all(format!("{PREFIXES}{READ}"));
    let prepared = store.prepare_query(&request).expect("the read parses");
    for (body, still) in [
        ("DELETE DATA { :a :d \"abc\"^^xsd:integer }", false),
        ("INSERT DATA { :b :d \"well\" }", true),
    ] {
        let update = SparqlUpdateRequest::new(format!("{PREFIXES}{body}"));
        let pending = StatementsRequest::new(vec![StatementOp::Update(update)]);
        let mut told = Vec::new();
        store
            .run_query_pending_reporting(
                &pending,
                &prepared,
                &nrese_store::CancellationToken::new(),
                &mut Vec::new(),
                |claim, _| {
                    let status = claim.expect("a status");
                    told = status.reasons.iter().map(|r| r.text.clone()).collect();
                    None
                },
            )
            .expect("the pending read runs");
        let ill_typed = told.iter().any(|r| r.contains(REASON));
        assert!(ill_typed, "{body}: the base's check stands: {told:?}");
        assert_eq!(named(&told), still, "{body}: {told:?}");
    }
}

/// Spec (contract A §6.5: a status pays per read only for what depends on that read): whether the
/// store still holds the literal is read off its first statement. A version's second read counts
/// no more deletions beside 3,200 statements with it than beside 64, where their commit deleted
/// another. (The 16,000 before it keep that commit a run of its own in the index: a run at most
/// four times as long as the next is merged with it, and the deletion goes.)
#[cfg(debug_assertions)]
#[test]
fn a_second_read_seeks_the_ill_typed_literal_to_its_first_statement() {
    use nrese_engine::witness::{Site, get};
    let before: String = (0..16_000).map(|i| format!(":o{i} :p :o . ")).collect();
    let counted = [64, 3_200].map(|n| {
        let pipeline = open("owl2-dl", None);
        update(
            &pipeline,
            &format!("INSERT DATA {{ :a :d \"well\" . {before} }}"),
        );
        let held: String = (0..n)
            .map(|i| format!(":s{i} :d \"abc\"^^xsd:integer . "))
            .collect();
        let body = format!("DELETE DATA {{ :a :d \"well\" }} ; INSERT DATA {{ {held} }}");
        update(&pipeline, &body);
        let store = pipeline.store();
        read(store);
        store.clear_query_cache();
        let before = get(Site::TombstoneWords);
        let (_, reasons) = read(store);
        assert!(reasons.iter().any(|r| r.contains("\"abc\"")), "{reasons:?}");
        get(Site::TombstoneWords) - before
    });
    assert!(counted[1] <= counted[0] + 5, "tombstone words: {counted:?}");
}

/// Deleting the literal restores the profile's normal verdict; on disk, after a reopen without
/// a rebuild, too, with no rebuild (a store in memory rebuilds at its first commit anyway).
#[test]
fn deleting_the_ill_typed_literal_gives_the_word_back() {
    let mut unmet = Vec::new();
    for ruleset in RULESETS {
        let dir = tempfile::tempdir().expect("dir");
        for (case, disk) in [("in memory", None), ("reopened", Some(dir.path()))] {
            if let Some(dir) = disk {
                let before = open(ruleset, Some(dir));
                update(&before, "INSERT DATA { :a :d \"abc\"^^xsd:integer }");
            }
            let pipeline = open(ruleset, disk);
            if disk.is_none() {
                update(&pipeline, "INSERT DATA { :a :d \"abc\"^^xsd:integer }");
            }
            update(&pipeline, "DELETE DATA { :a :d \"abc\"^^xsd:integer }");
            let case = format!("{ruleset} {case}");
            unmet.extend(not_as_well_typed(pipeline.store(), &case));
            if disk.is_some() && pipeline.store().last_materialisation().is_some() {
                unmet.push(format!("{case}: rematerialised"));
            }
        }
    }
    assert_none(
        &unmet,
        "a store whose ill-typed literal is deleted is told otherwise",
    );
}

/// Two ill-typed literals, read once (withheld), then either one deleted: the other one is
/// still held, so the read stays withheld, naming it; both deleted, the word comes back. The
/// read before the delete is what the delete's commit then judges from, whichever it found.
#[test]
fn deleting_one_of_two_ill_typed_literals_keeps_the_other_withheld() {
    let both = ":a :d \"abc\"^^xsd:integer . :b :d \"yes\"^^xsd:boolean .";
    let mut unmet = Vec::new();
    for ruleset in RULESETS {
        for (gone, kept, named) in [
            (
                ":a :d \"abc\"^^xsd:integer",
                ":b :d \"yes\"^^xsd:boolean",
                "\"yes\"",
            ),
            (
                ":b :d \"yes\"^^xsd:boolean",
                ":a :d \"abc\"^^xsd:integer",
                "\"abc\"",
            ),
        ] {
            let pipeline = open(ruleset, None);
            update(&pipeline, &format!("INSERT DATA {{ {both} }}"));
            let case = format!("{ruleset} {gone} deleted");
            unmet.extend(not_withheld(
                pipeline.store(),
                &format!("{case}: before"),
                None,
            ));
            update(&pipeline, &format!("DELETE DATA {{ {gone} }}"));
            unmet.extend(not_withheld(pipeline.store(), &case, Some(named)));
            update(&pipeline, &format!("DELETE DATA {{ {kept} }}"));
            unmet.extend(not_as_well_typed(
                pipeline.store(),
                &format!("{case}, then {kept}"),
            ));
        }
    }
    assert_none(
        &unmet,
        "a store with one of two ill-typed literals left is told otherwise",
    );
}

/// A store written under `owl2-dl`, reopened without its mode (its reads not under `owl2-dl`,
/// out of scope: not told of the literal), then given `owl2-dl` again, as a repository
/// registers its mode after the open: withheld at once.
#[test]
fn a_mode_registered_after_the_open_withholds_at_once() {
    let dir = tempfile::tempdir().expect("dir");
    {
        let before = open("owl2-dl", Some(dir.path()));
        update(&before, "INSERT DATA { :a :d \"abc\"^^xsd:integer }");
    }
    let store = StoreService::new(StoreConfig::on_disk(dir.path())).expect("reopen");
    let (_, reasons) = read(&store);
    assert!(
        !reasons.iter().any(|r| r.contains(REASON)),
        "reopened without its mode, told of the ill-typed literal: {reasons:?}"
    );
    store.use_dl(true, false);
    let unmet = not_withheld(&store, "owl2-dl registered after", Some("\"abc\""));
    assert_none(
        &unmet.into_iter().collect::<Vec<_>>(),
        "the mode registered later",
    );
}

/// Under `owl2-dl`, the DL route's own verdict (what the server's readiness reports as the DL
/// consistency) is `unknown` while the store holds the literal, for that literal, not for any
/// other reason; with it deleted, it is `consistent` again.
#[test]
fn the_dl_verdict_is_not_consistent_while_an_ill_typed_literal_is_held() {
    let pipeline = open("owl2-dl", None);
    let verdict = || {
        let status = pipeline
            .store()
            .dl()
            .status()
            .expect("a status after a commit");
        let verdict = &status.consistency.verdict;
        let why = verdict.reason().unwrap_or("none");
        format!("{} {why}", verdict.as_str())
    };
    update(&pipeline, "INSERT DATA { :a :d \"abc\"^^xsd:integer }");
    let held = verdict();
    assert!(
        held.starts_with("unknown ") && held.contains("hold an ill-typed literal"),
        "held: {held}"
    );
    update(&pipeline, "DELETE DATA { :a :d \"abc\"^^xsd:integer }");
    assert_eq!(verdict(), "consistent none", "deleted");
}

/// A store in quarantine that holds an ill-typed literal still revalidates on every commit,
/// as without one: imported inconsistent (two disjoint classes) with reasoning off and
/// rebuilt under `owl2-ql`, an unrelated write is accepted, a new violation refused, and a
/// repair ends the quarantine; then the store says `unknown`, as the literal is still held.
#[test]
fn a_quarantined_store_holding_an_ill_typed_literal_revalidates_on_every_commit() {
    let config = StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On);
    let store = Arc::new(StoreService::new(config).expect("store"));
    store
        .execute_update(&SparqlUpdateRequest::new(format!(
            "{PREFIXES}INSERT DATA {{ :A owl:disjointWith :B . :x a :A , :B . \
             :a :d \"abc\"^^xsd:integer }}"
        )))
        .expect("import");
    let report = store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
        .expect("rebuild");
    // The closure's `cax-dw` finds the clash beside the assessment.
    assert_eq!(report.violations, 1);
    assert_eq!(report.consistency.verdict, "inconsistent");
    let quarantined = ConsistencyStatus::Inconsistent { violations: 1 };
    assert_eq!(store.consistency(), quarantined);
    let pipeline = over(&store, "owl2-ql");
    update(&pipeline, "INSERT DATA { :y a :A }");
    assert!(
        store.is_quarantined(),
        "an unrelated write ended the quarantine"
    );
    assert!(
        commit(&pipeline, "INSERT DATA { :y a :B }").is_err(),
        "a new violation in quarantine is applied"
    );
    update(&pipeline, "DELETE DATA { :x a :B }");
    assert!(
        !store.is_quarantined(),
        "the repair left the store in quarantine"
    );
    assert_eq!(store.consistency().as_str(), "undecided");
}

/// Under `owl2-ql` with user rules beside it (the program `owl2-ql+custom:beside.n3`), which
/// derive nothing from the literal: a store holding `"abc"^^xsd:integer` is told neither
/// `complete` nor `consistent`, as under `owl2-ql` alone.
#[test]
fn owl2_ql_with_user_rules_beside_it_is_told_neither_complete_nor_consistent() {
    let n3 = "{ ?x <http://example.org/p> ?y } => { ?x <http://example.org/q> ?y } .";
    let rules = nrese_reasoner::UserRules::n3("beside.n3", n3).expect("the rules parse");
    let config = ReasonerConfig::for_mode(ReasoningMode::Owl2Ql).with_rules(Some(Arc::new(rules)));
    let store = Arc::new(
        StoreService::new(
            StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On),
        )
        .expect("store"),
    );
    let reasoner = Arc::new(ReasonerService::new(config.expect("rules beside owl2-ql")));
    let pipeline = MutationPipeline::new(Arc::clone(&store), reasoner);
    update(&pipeline, "INSERT DATA { :a :d \"abc\"^^xsd:integer }");
    let ((word, reasons), consistency) = (read(&store), store.consistency());
    assert!(
        word != "complete"
            && consistency.as_str() == "undecided"
            && reasons
                .iter()
                .any(|reason| reason.contains("invalid-literal")),
        "{word} {reasons:?}, {consistency:?}"
    );
}

/// A store holding `"abc"^^xsd:integer`, materialised under the plain `owl2-rl` program (which
/// keeps no witness: `consistent`), then taken over by an `owl2-dl` pipeline, whose program
/// didn't make the closure: no certificate vouches for the version, its literal is unread,
/// and its consistency is `unknown`, never the earlier program's `consistent`.
#[test]
fn an_owl2_dl_pipeline_over_an_owl2_rl_closure_is_not_told_consistent() {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let off = ReasonerConfig::for_mode(ReasoningMode::Disabled);
    let off = MutationPipeline::new(Arc::clone(&store), Arc::new(ReasonerService::new(off)));
    update(&off, "INSERT DATA { :a :d \"abc\"^^xsd:integer }");
    (store.rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Rl)).expect("reasoned");
    assert_eq!(store.consistency(), ConsistencyStatus::Consistent);
    let _dl = over(&store, "owl2-dl");
    assert_eq!(store.consistency(), ConsistencyStatus::Unknown);
}

/// A store with a clash under the rules (`:x a owl:Nothing`) holding `"abc"^^xsd:integer`,
/// materialised under `owl2-rl` (`inconsistent`), then given an `owl2-ql` pipeline without a
/// rebuild: no certificate vouches for the version, so it is `unknown`, not the earlier
/// program's `inconsistent`; the quarantine still reads what is recorded.
#[test]
fn an_owl2_ql_pipeline_over_an_owl2_rl_closure_with_a_clash_is_unknown() {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let off = ReasonerConfig::for_mode(ReasoningMode::Disabled);
    let off = MutationPipeline::new(Arc::clone(&store), Arc::new(ReasonerService::new(off)));
    update(
        &off,
        "INSERT DATA { :x a owl:Nothing . :a :d \"abc\"^^xsd:integer }",
    );
    (store.rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Rl)).expect("reasoned");
    let inconsistent = ConsistencyStatus::Inconsistent { violations: 1 };
    assert_eq!(store.consistency(), inconsistent);
    let _ql = over(&store, "owl2-ql");
    assert_eq!(store.consistency(), ConsistencyStatus::Unknown);
    assert!(
        store.is_quarantined(),
        "the quarantine no longer reads the record"
    );
}
