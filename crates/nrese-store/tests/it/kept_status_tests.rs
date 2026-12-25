//! What a status asks of the whole version (is an `owl:imports` unread, are two different terms
//! equal, is a triple term held, is there a key without a property) is worked out once a
//! version. Spec: the answer ends with the version. After a commit, a rebuild or a change of
//! rules the next query is told what holds then; a transaction is told of its own state, and a
//! reader of some graphs of theirs alone. Each status is read twice: the second read may take
//! what the first one worked out.

use std::sync::Arc;

use nrese_reasoner::{
    ReasonerConfig, ReasonerService, ReasoningMode,
    rulesets::Ruleset::{self, Owl2Ql, Owl2Rl},
};
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    CancellationToken, MutationPipeline, QlRewritingMode, ReadScope, SparqlQueryRequest,
    SparqlUpdateRequest, StatementOp, StatementsRequest, StoreConfig, StoreService,
};

use crate::{
    dl::{PREFIXES, insert, update},
    support::Writes,
};

/// The reasons looked for, by a part of their text.
const IMPORT: &str = "no ontology with that IRI is loaded";
const EQUAL: &str = "the rules' copies of annotation statements";
const TRIPLE: &str = "the data read holds a triple term";
/// The closure's status gives it. With the rewriting on, the rewriting's report does instead.
const KEY: &str = "the data holds a key without a property";

/// An annotation property's statement, which an equality of two terms may copy.
const DATA: &str = ":note a owl:AnnotationProperty . :a :note \"Rex\" . \
     :f a owl:ObjectProperty , owl:FunctionalProperty . :s :f :c .";
const READ: &str = "SELECT ?n { :a :note ?n }";

/// An ontology whose import isn't loaded, and the header that answers it.
const UNREAD: &str = ":o a owl:Ontology ; owl:imports :missing .";
const HEADER: &str = ":missing a owl:Ontology .";
/// A second value of the functional property: the rules derive `:c owl:sameAs :d`.
const SECOND: &str = ":s :f :d .";
const EMPTY_KEY: &str = ":C owl:hasKey () .";

fn store() -> Arc<StoreService> {
    let config = StoreConfig {
        ql_rewriting: QlRewritingMode::On,
        ..StoreConfig::in_memory()
    };
    Arc::new(StoreService::new(config).expect("store"))
}

/// A store whose commits maintain the `owl2-rl` closure, holding [`DATA`].
fn pipeline() -> MutationPipeline {
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Rl));
    let pipeline = MutationPipeline::new(store(), Arc::new(reasoner));
    insert(&pipeline, DATA).expect("data");
    pipeline
}

fn request(scope: ReadScope) -> SparqlQueryRequest {
    SparqlQueryRequest::new(format!("{PREFIXES}{READ}"), scope)
}

/// The word and those of the four reasons that a claim gives.
fn told(claim: Option<nrese_store::Claim>) -> (String, Vec<&'static str>) {
    let claim = claim.expect("a reasoned read has a status");
    let gives = |part: &&str| claim.reasons.iter().any(|r| r.text.contains(part));
    let reasons = [IMPORT, EQUAL, TRIPLE, KEY].into_iter().filter(gives);
    (claim.as_str().to_owned(), reasons.collect())
}

/// Adds to `wrong` each of two reads of `scope` that isn't told `reasons`; with the rewriting
/// on, a reader of every graph is told `complete` exactly where there are none.
fn check(
    store: &StoreService,
    scope: &ReadScope,
    case: &str,
    reasons: &[&str],
    wrong: &mut Vec<String>,
) {
    for read in ["first", "second"] {
        let result = store.execute_query(&request(scope.clone())).expect("read");
        let (word, gave) = told(result.completeness);
        let rewritten =
            matches!(scope, ReadScope::All) && store.ql_rewriting() == QlRewritingMode::On;
        if gave != reasons || rewritten && (word == "complete") != reasons.is_empty() {
            wrong.push(format!("{case}, {read} read: {word} {gave:?}"));
        }
    }
}

#[test]
fn a_commit_changes_what_the_next_query_is_told() {
    let pipeline = pipeline();
    let mut wrong = Vec::new();
    let term = ":u :says <<( :s :age 7 )>> .";
    for (change, data, reasons) in [
        ("INSERT", "", &[][..]),
        ("INSERT", UNREAD, &[IMPORT]),
        ("INSERT", HEADER, &[]),
        ("DELETE", HEADER, &[IMPORT]),
        ("DELETE", UNREAD, &[]),
        ("INSERT", ":b owl:sameAs :e .", &[EQUAL]),
        ("DELETE", ":b owl:sameAs :e .", &[]),
        ("INSERT", SECOND, &[EQUAL]),
        ("DELETE", SECOND, &[]),
        ("INSERT", term, &[TRIPLE]),
        ("DELETE", term, &[]),
    ] {
        update(&pipeline, &format!("{change} DATA {{ {data} }}")).expect(data);
        let case = format!("{change} {data}");
        check(
            pipeline.store(),
            &ReadScope::All,
            &case,
            reasons,
            &mut wrong,
        );
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The asserted statements stay as they are: only `owl2-rl` derives the equality.
#[test]
fn a_rebuild_under_other_rules_changes_what_the_next_query_is_told() {
    let store = store();
    let data = format!("{PREFIXES}INSERT DATA {{ {DATA} {SECOND} }}");
    let data = SparqlUpdateRequest::new(data);
    store.execute_update(&data).expect("data");
    let mut wrong = Vec::new();
    let mut rebuild = |ruleset: Ruleset, equal: bool| {
        store.use_reasoning_rules(Some(ruleset.into()));
        store.rematerialise(ruleset).expect("rebuilt");
        for read in ["first", "second"] {
            let result = store.execute_query(&request(ReadScope::All)).expect("read");
            let (word, reasons) = told(result.completeness);
            if reasons.contains(&EQUAL) != equal {
                wrong.push(format!("{ruleset:?}, {read} read: {word} {reasons:?}"));
            }
        }
    };
    for (ruleset, equal) in [
        (Owl2Rl, true),
        (Owl2Rl, true),
        (Owl2Ql, false),
        (Owl2Rl, true),
    ] {
        rebuild(ruleset, equal);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Its pending statements decide what a transaction is told, and nothing it was told reaches
/// the committed version's readers, whichever reads first.
#[test]
fn a_transaction_is_told_of_its_own_state() {
    use QlRewritingMode::{Off, On};
    let mut wrong = Vec::new();
    for committed_first in [true, false] {
        for (rewriting, held, pending, inside, outside) in [
            (On, "", UNREAD, &[IMPORT][..], &[][..]),
            (On, UNREAD, HEADER, &[], &[IMPORT]),
            (On, "", ":a owl:sameAs :b .", &[EQUAL], &[]),
            (Off, "", EMPTY_KEY, &[KEY], &[]),
        ] {
            let pipeline = pipeline();
            pipeline.store().set_ql_rewriting(rewriting);
            insert(&pipeline, held).expect("held");
            let store = pipeline.store();
            let case = format!("{held:?} held, {pending:?} pending, {committed_first}");
            if committed_first {
                check(store, &ReadScope::All, &case, outside, &mut wrong);
            }
            let add = format!("{PREFIXES}INSERT DATA {{ {pending} }}");
            let add = StatementOp::Update(SparqlUpdateRequest::new(add));
            let prepared = store.prepare_query(&request(ReadScope::All)).expect("read");
            let mut claim = None;
            store
                .run_query_pending_reporting(
                    &StatementsRequest::new(vec![add]),
                    &prepared,
                    &CancellationToken::new(),
                    Vec::new(),
                    |status, _| {
                        claim = status;
                        None
                    },
                )
                .expect("read in a transaction");
            let (word, reasons) = told(claim);
            if reasons != inside {
                wrong.push(format!("{case}, inside: {word} {reasons:?}"));
            }
            check(store, &ReadScope::All, &case, outside, &mut wrong);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A graph the reader can't read holds what a reader of every graph is told of: neither takes
/// the other's answer, whichever reads first. A reader who sees every inference may read the
/// version's own snapshot; with the rewriting on they are told no reasons, so it is off.
#[test]
fn a_reader_of_some_graphs_is_told_of_theirs_alone() {
    let term = ":u :says <<( :s :age 7 )>> .";
    let mut wrong = Vec::new();
    for (inferred_by_support, rewriting, hidden, reason) in [
        (true, QlRewritingMode::On, UNREAD, IMPORT),
        (true, QlRewritingMode::On, SECOND, EQUAL),
        (true, QlRewritingMode::On, term, TRIPLE),
        (false, QlRewritingMode::Off, UNREAD, IMPORT),
        (false, QlRewritingMode::Off, term, TRIPLE),
        (true, QlRewritingMode::Off, EMPTY_KEY, KEY),
        (false, QlRewritingMode::Off, EMPTY_KEY, KEY),
    ] {
        let some = ReadScope::Graphs(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                default_graph: true,
                ..GraphPatterns::default()
            },
            inferred: true,
            inferred_by_support,
            ..GraphAccess::default()
        }));
        for some_first in [true, false] {
            let pipeline = pipeline();
            pipeline.store().set_ql_rewriting(rewriting);
            insert(&pipeline, &format!("GRAPH :secret {{ {hidden} }}")).expect("hidden");
            let mut readers = [
                ("some graphs", &some, &[][..]),
                ("every graph", &ReadScope::All, &[reason][..]),
            ];
            if !some_first {
                readers.reverse();
            }
            for (reader, scope, reasons) in readers {
                let case = format!(
                    "{hidden}, by support: {inferred_by_support}, some graphs first: {some_first}, \
                     {reader}"
                );
                check(pipeline.store(), scope, &case, reasons, &mut wrong);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
