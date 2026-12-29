#![allow(clippy::disallowed_methods)] // the tests' own texts

use super::*;
use nrese_dl::limits::Deadline;
use nrese_reasoner::rulesets::Ruleset;

/// [`by_ontology_within`], never stopped.
fn by_ontology(snapshot: &Snapshot, ontology: &Ontology) -> Option<String> {
    by_ontology_within(snapshot, ontology, equal_terms(snapshot, None), &|| false)
        .expect("never stops")
}

/// The check tier (`NRESE_CHECK_TIER`): `landing` (the default) or `nightly`.
pub(crate) fn nightly() -> bool {
    match std::env::var("NRESE_CHECK_TIER").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("landing") => false,
        Ok("nightly") => true,
        Ok(other) => panic!("NRESE_CHECK_TIER={other:?}: expected `landing` or `nightly`"),
        Err(error) => panic!("NRESE_CHECK_TIER: {error}"),
    }
}

fn lower_true_store() -> Arc<StoreService> {
    lower_true_store_with(crate::StoreConfig::in_memory(), "")
}

/// [`lower_true_store`] under `config`, `data` committed with it.
fn lower_true_store_with(config: crate::StoreConfig, data: &str) -> Arc<StoreService> {
    use crate::{
        MutationCommand, MutationPipeline, MutationTicket, Requester, SparqlUpdateRequest,
    };
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(StoreService::new(config).unwrap());
    let pipeline = MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!(
                "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
         INSERT DATA {{ :a a [ owl:unionOf ( :B :C ) ] . :b a :B . {data} }}"
            ))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .unwrap();
    store
}

#[test]
fn lower_true_ask_evaluates_once_and_delivers_that_result() {
    let store = lower_true_store();
    let prepared = store
        .prepare_query(&crate::SparqlQueryRequest::all("ASK { ?x a <urn:test:B> }"))
        .unwrap();
    crate::query_executor::BOUND_EVALUATIONS.with(|n| n.set(0));
    let outcome = answer(
        &store,
        Revision::Committed(&store.engine().snapshot()),
        &prepared,
        &CancellationToken::new(),
        &nrese_exec::Envelope::unlimited(),
        DlAnswers::Exact,
        None,
    )
    .unwrap();
    let Outcome::Answers(answers @ Answers::Boolean(true), status, detail) = outcome else {
        panic!("retained lower truth")
    };
    assert!(status.complete);
    assert!(detail.paths.contains(&"lower-true-ask"));
    let mut out = Vec::new();
    crate::query_executor::write_answers(&prepared, answers, &CancellationToken::new(), &mut out)
        .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("true"));
    crate::query_executor::BOUND_EVALUATIONS
        .with(|n| assert_eq!(n.get(), 1, "upper was never evaluated"));
}

/// Beside a data value U1 invents (`C9 ⊑ ∃d.xsd:integer`, its only gap): a read of `B`, which
/// U1's union puts `:a` in, evaluates L and U1 once each and puts `:a` to the exact engines,
/// which refute it; a read of `C9`, which U1 adds nothing to, is streamed over L with no bound
/// evaluated.
#[test]
fn beside_an_invented_value_only_a_read_with_candidates_evaluates_the_bounds() {
    let invented = "<urn:test:C9> <http://www.w3.org/2000/01/rdf-schema#subClassOf> [ \
        a owl:Restriction ; owl:onProperty :d ; \
        owl:someValuesFrom <http://www.w3.org/2001/XMLSchema#integer> ] . \
        :d a owl:DatatypeProperty . :x a :C9 .";
    let store = lower_true_store_with(crate::StoreConfig::in_memory(), invented);
    let run = |query: &str| {
        let request = crate::SparqlQueryRequest::all(query);
        let prepared = store.prepare_query(&request).unwrap();
        crate::query_executor::BOUND_EVALUATIONS.with(|n| n.set(0));
        let outcome = answer(
            &store,
            Revision::Committed(&store.engine().snapshot()),
            &prepared,
            &CancellationToken::new(),
            &nrese_exec::Envelope::unlimited(),
            DlAnswers::CertainWhereComplete,
            None,
        )
        .unwrap();
        let evaluated = crate::query_executor::BOUND_EVALUATIONS.with(|n| n.get());
        (outcome, evaluated)
    };
    let (outcome, evaluated) = run("SELECT ?x { ?x a <urn:test:B> }");
    let Outcome::Answers(_, status, detail) = outcome else {
        panic!("the candidate :a is decided")
    };
    assert_eq!((detail.refuted, evaluated), (1, 2), "{:?}", detail.paths);
    assert!(!status.complete);
    let (outcome, evaluated) = run("SELECT ?x { ?x a <urn:test:C9> }");
    let Outcome::Stream(status, _, _) = outcome else {
        panic!("streamed over L")
    };
    assert_eq!(evaluated, 0, "no bound evaluated");
    assert!(!status.complete);
}

#[test]
fn retained_dl_answers_honor_reporting_cancellation_before_writing() {
    let store = lower_true_store();
    let mut request = crate::SparqlQueryRequest::all("ASK { ?x a <urn:test:B> }");
    request.dl_answers = Some(DlAnswers::Exact);
    let prepared = store.prepare_query(&request).unwrap();
    let token = CancellationToken::new();
    let mut reported = false;
    let mut bytes = Vec::new();
    let result = store.run_query_reporting(&prepared, &token, &mut bytes, |status, _| {
        assert!(status.unwrap().complete);
        reported = true;
        token.cancel();
        None
    });
    assert!(reported);
    assert!(matches!(
        result,
        Err(StoreError::SparqlEvaluation(
            nrese_sparql::QueryEvaluationError::Cancelled
        ))
    ));
    assert!(
        bytes.is_empty(),
        "report cancellation precedes retained bytes"
    );
}

#[test]
fn cancelled_consistency_is_not_published_or_reused_by_another_request() {
    let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    store.rematerialise(Ruleset::Owl2Rl).unwrap();
    let snapshot = store.read_snapshot(None).unwrap();
    let deadline = Deadline::after(store.config().dl.timeout);
    let view = unproved_view(&snapshot);
    let token = CancellationToken::new();
    let flag = token.flag();
    // Hold the existing ontology-cache lock so the consistency path is in flight
    // when cancelled. Its shared flag handle proves it passed the entry check.
    let cache = store.dl().query_ontology.0.lock().unwrap();
    std::thread::scope(|scope| {
        let checking = scope.spawn(|| {
            consistency_at(
                &store,
                &snapshot,
                &view,
                &token,
                deadline,
                &nrese_exec::Envelope::unlimited(),
            )
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while Arc::strong_count(&flag) == 2 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let entered = Arc::strong_count(&flag) > 2;
        token.cancel();
        drop(cache);
        let verdict = checking.join().unwrap();
        assert!(
            entered,
            "the request must enter the nested consistency path"
        );
        assert_eq!(verdict, Verdict::Unknown("cancelled".to_owned()));
    });
    assert!(
        store.dl().status().is_none(),
        "cancellation is request-local"
    );
    let fresh = CancellationToken::new();
    assert_eq!(
        consistency_at(
            &store,
            &snapshot,
            &view,
            &fresh,
            deadline,
            &nrese_exec::Envelope::unlimited()
        ),
        Verdict::Consistent
    );
    let recorded = store.dl().status().unwrap();
    assert_eq!(recorded.consistency.verdict, Verdict::Consistent);
    assert_eq!(
        consistency_at(
            &store,
            &snapshot,
            &view,
            &token,
            deadline,
            &nrese_exec::Envelope::unlimited()
        ),
        Verdict::Unknown("cancelled".to_owned())
    );
    assert_eq!(
        store.dl().status().unwrap().consistency,
        recorded.consistency
    );
}

fn unproved_view(snapshot: &Snapshot) -> View {
    View::unproved_for_test(snapshot)
}

#[test]
fn expired_consistency_keeps_request_timeout_out_of_shared_status() {
    let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    store.rematerialise(Ruleset::Owl2Rl).unwrap();
    let snapshot = store.read_snapshot(None).unwrap();
    let view = unproved_view(&snapshot);
    let fresh = CancellationToken::new();
    let expired = Deadline::at(std::time::Instant::now());
    assert_eq!(
        consistency_at(
            &store,
            &snapshot,
            &view,
            &fresh,
            expired,
            &nrese_exec::Envelope::unlimited()
        ),
        Verdict::Unknown(nrese_dl::limits::Limit::Time.reached("the deadline passed"))
    );
    assert!(store.dl().status().is_none());
    assert!(store.dl().query_ontology.0.lock().unwrap().is_none());
    let deadline = Deadline::after(store.config().dl.timeout);
    assert_eq!(
        consistency_at(
            &store,
            &snapshot,
            &view,
            &fresh,
            deadline,
            &nrese_exec::Envelope::unlimited()
        ),
        Verdict::Consistent
    );
    let recorded = store.dl().status().unwrap();
    // A cached proof remains usable after a new request's reasoning budget expires.
    assert_eq!(
        consistency_at(
            &store,
            &snapshot,
            &view,
            &fresh,
            expired,
            &nrese_exec::Envelope::unlimited()
        ),
        Verdict::Consistent
    );
    fresh.cancel();
    assert_eq!(
        consistency_at(
            &store,
            &snapshot,
            &view,
            &fresh,
            expired,
            &nrese_exec::Envelope::unlimited()
        ),
        Verdict::Unknown("cancelled".to_owned())
    );
    assert_eq!(
        store.dl().status().unwrap().consistency,
        recorded.consistency
    );
}

#[test]
fn an_upper_bound_proof_survives_expiry_but_not_request_cancellation() {
    let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    store.rematerialise(Ruleset::Owl2Rl).unwrap();
    let snapshot = store.read_snapshot(None).unwrap();
    let mut view = unproved_view(&snapshot);
    view.proves_consistency = true;
    let token = CancellationToken::new();
    let expired = Deadline::at(std::time::Instant::now());
    assert_eq!(
        consistency_at(
            &store,
            &snapshot,
            &view,
            &token,
            expired,
            &nrese_exec::Envelope::unlimited()
        ),
        Verdict::Consistent
    );
    token.cancel();
    assert_eq!(
        consistency_at(
            &store,
            &snapshot,
            &view,
            &token,
            expired,
            &nrese_exec::Envelope::unlimited()
        ),
        Verdict::Unknown("cancelled".to_owned())
    );
    assert!(store.dl().status().is_none());
}

#[test]
fn cancellation_takes_precedence_over_partial_answers_and_incompleteness() {
    let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    let prepared = PreparedQuery::parse(&crate::SparqlQueryRequest::all(
        "SELECT ?s FROM <http://example.org/g> WHERE { ?s ?p ?o }",
    ))
    .unwrap();
    for mode in [
        DlAnswers::Sound,
        DlAnswers::CertainWhereComplete,
        DlAnswers::Exact,
    ] {
        let token = CancellationToken::new();
        let outcome = decide_answers(
            &store,
            &prepared,
            &analyse(prepared.query()),
            &crate::dl::bounds::view(&store),
            (&token, Deadline::after(store.config().dl.timeout)),
            &nrese_exec::Envelope::unlimited(),
            mode,
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::Stream((ref status, _), _, _) if !status.complete));
        token.cancel();
        assert!(matches!(
            answer(
                &store,
                Revision::Committed(&store.engine().snapshot()),
                &prepared,
                &token,
                &nrese_exec::Envelope::unlimited(),
                mode,
                None,
            ),
            Err(StoreError::SparqlEvaluation(
                nrese_sparql::QueryEvaluationError::Cancelled
            ))
        ));
    }
}

/// A read cancelled while U1's element for every element is posed (`owl:Thing ⊑ C`, every name
/// in C) ends as the cancellation it is, in each answer mode that poses it (`sound` reads L
/// alone, never `complete`): never an answer whose status the cut short question made
/// incomplete, nor an exact read refused for it.
#[test]
fn a_cancellation_while_the_element_is_posed_is_the_reads() {
    let store = lower_true_store_with(
        crate::StoreConfig::in_memory(),
        "owl:Thing <http://www.w3.org/2000/01/rdf-schema#subClassOf> :C .",
    );
    let prepared = PreparedQuery::parse(&crate::SparqlQueryRequest::all(
        "SELECT ?x { ?x a <urn:test:C> }",
    ))
    .unwrap();
    for mode in [DlAnswers::CertainWhereComplete, DlAnswers::Exact] {
        let token = CancellationToken::new();
        let cancel = token.clone();
        crate::service::hooks::BEFORE_STAND_IN.set(Some(Box::new(move || cancel.cancel())));
        let outcome = answer(
            &store,
            Revision::Committed(&store.engine().snapshot()),
            &prepared,
            &token,
            &nrese_exec::Envelope::unlimited(),
            mode,
            None,
        )
        .err();
        assert!(
            matches!(
                outcome,
                Some(StoreError::SparqlEvaluation(
                    nrese_sparql::QueryEvaluationError::Cancelled
                ))
            ),
            "{mode:?}: {outcome:?}"
        );
        assert!(
            token.is_cancelled(),
            "{mode:?}: the element was never posed"
        );
    }
}

/// A store whose U1 takes the existential route (not OWL 2 RL's), written past the pipeline:
/// its first read builds U1 cold, and that build's taxonomy fills the query-ontology cache.
fn existential_store() -> Arc<StoreService> {
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    store
        .update_str_ungated(
            "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
             PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA { :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
                 owl:someValuesFrom :B ] . :a a :A . }",
        )
        .unwrap();
    store
}

/// The revision of the query-ontology cache's entry.
fn cached(store: &StoreService) -> Option<u64> {
    let cache = store.dl().query_ontology.0.lock().unwrap();
    cache.as_ref().map(|(revision, _)| *revision)
}

/// What the cache holds as U1's next cold build begins (`None`: no build began).
fn cached_as_a_build_begins(
    store: &Arc<StoreService>,
) -> Arc<std::sync::Mutex<Option<Option<u64>>>> {
    use super::super::bounds::seam;
    let seen = Arc::new(std::sync::Mutex::new(None));
    let (at, into) = (Arc::clone(store), Arc::clone(&seen));
    seam::set(&store.dl().bounds, seam::Point::Build, move || {
        *into.lock().unwrap() = Some(cached(&at));
    });
    seen
}

/// A cold build of U1 begins with no older revision's ontology that only the cache keeps:
/// its charge would hold the room the build's own reading needs, and
/// the cache lets it go only when the build's taxonomy reads the new one, after.
#[test]
fn a_cold_build_begins_with_no_older_cached_ontology() {
    let store = existential_store();
    let first = super::super::bounds::report(&store);
    assert_eq!(first.unavailable, None, "{first:?}");
    assert_eq!(
        cached(&store),
        Some(first.revision),
        "the first build's taxonomy"
    );
    store
        .update_str_ungated("PREFIX : <urn:test:> INSERT DATA { :b a :A . }")
        .unwrap();
    let seen = cached_as_a_build_begins(&store);
    let after = super::super::bounds::report(&store);
    assert_eq!(
        *seen.lock().unwrap(),
        Some(None),
        "the cache as revision {}'s build began",
        after.revision
    );
}

/// The cache's entry for the revision a cold build is of stays (N1): a reader that read it
/// first keeps it for the build's taxonomy, so it isn't read again.
#[test]
fn a_cold_build_keeps_the_cached_ontology_of_its_own_revision() {
    let store = existential_store();
    let first = super::super::bounds::report(&store);
    assert_eq!(first.unavailable, None, "{first:?}");
    store
        .update_str_ungated("PREFIX : <urn:test:> INSERT DATA { :b a :A . }")
        .unwrap();
    let snapshot = store.engine().snapshot();
    drop(ontology_at(&store, &snapshot, &|| false).unwrap());
    let seen = cached_as_a_build_begins(&store);
    let after = super::super::bounds::report(&store);
    assert_eq!(after.revision, snapshot.revision());
    assert_eq!(
        *seen.lock().unwrap(),
        Some(Some(after.revision)),
        "the cache as revision {}'s build began",
        after.revision
    );
}

/// Commits `update` (with the prefixes of [`decided_then`]) through the `owl2-dl` pipeline.
pub(super) fn commit(pipeline: &crate::MutationPipeline, update: &str) {
    use crate::{MutationCommand, MutationTicket, Requester, SparqlUpdateRequest};
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{MARK_PREFIXES}{update}"))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .unwrap();
}

pub(super) const MARK_PREFIXES: &str = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";

/// A store under `owl2-dl` with `first` committed, `then` set to be committed once what a
/// read reads is fixed, before its status (the hook `AFTER_DECIDED`), and whether it was.
fn racing(
    first: &str,
    then: &'static str,
) -> (Arc<StoreService>, std::rc::Rc<std::cell::Cell<bool>>) {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    let pipeline = std::rc::Rc::new(crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    ));
    commit(&pipeline, &format!("INSERT DATA {{ {first} }}"));
    let ran = std::rc::Rc::new(std::cell::Cell::new(false));
    let (racer, seen) = (std::rc::Rc::clone(&pipeline), std::rc::Rc::clone(&ran));
    crate::service::hooks::AFTER_DECIDED.set(Some(Box::new(move || {
        commit(&racer, then);
        seen.set(true);
    })));
    (store, ran)
}

/// `query` over [`racing`]`(first, then)`, run: the answer and its status.
fn decided_then(first: &str, then: &'static str, query: &str) -> (String, crate::Claim) {
    let (store, ran) = racing(first, then);
    let prepared = store
        .prepare_query(&crate::SparqlQueryRequest::all(format!(
            "{MARK_PREFIXES}{query}"
        )))
        .unwrap();
    let (mut out, mut status) = (Vec::new(), None);
    store
        .run_query_reporting(&prepared, &CancellationToken::new(), &mut out, |s, _| {
            status = s;
            None
        })
        .unwrap();
    assert!(
        ran.get(),
        "the commit ran between the decision and the status"
    );
    (String::from_utf8(out).unwrap(), status.expect("a status"))
}

/// One way: at the decided revision an annotation property's domain puts `:x a :C`
/// in L only (OWL 2 DL gives the domain no meaning for what it annotates); a commit then
/// removes the domain. The answer `true`, read at the decided revision, may only come
/// `unsound`: its status is that revision's, not the later one's.
#[test]
fn an_answer_keeps_the_mark_of_its_revision_when_a_commit_repairs_the_ontology() {
    let (answer, status) = decided_then(
        ":note a owl:AnnotationProperty ; rdfs:domain :C . :C a owl:Class . :x :note \"n\" .",
        "DELETE DATA { :note rdfs:domain :C }",
        "ASK { :x a :C }",
    );
    let line = format!("{answer} {} {:?}", status.as_str(), status.reasons);
    eprintln!("{line}");
    assert!(
        answer.contains("true"),
        "the decided revision's answer: {line}"
    );
    assert_eq!(status.as_str(), "unsound", "{line}");
}

/// The other way: at the decided revision an ordinary property's domain entails
/// `:x a :C` (the rules' route); a commit then adds an annotation property's domain on other
/// terms. The answer `true`, entailed at its revision, isn't marked by the later one.
#[test]
fn an_answer_takes_no_mark_from_a_later_revision() {
    let (answer, status) = decided_then(
        ":note a owl:ObjectProperty ; rdfs:domain :C . :C a owl:Class . :x :note :v .",
        "INSERT DATA { :other a owl:AnnotationProperty ; rdfs:domain :D . :D a owl:Class . }",
        "ASK { :x a :C }",
    );
    let line = format!("{answer} {} {:?}", status.as_str(), status.reasons);
    eprintln!("{line}");
    assert!(
        answer.contains("true"),
        "the decided revision's answer: {line}"
    );
    assert_ne!(status.as_str(), "unsound", "{line}");
}

/// A query naming its dataset: its rows are read at the revision its status was
/// decided on. A commit after the decision removes the statement it asks for; the answer
/// is still `true`.
#[test]
fn a_query_naming_its_dataset_reads_the_revision_it_was_decided_on() {
    let (answer, status) = decided_then(
        "GRAPH :g { :x a :C . :C a owl:Class . }",
        "DELETE DATA { GRAPH :g { :x a :C } }",
        "ASK FROM :g { :x a :C }",
    );
    let line = format!("{answer} {} {:?}", status.as_str(), status.reasons);
    eprintln!("{line}");
    assert!(
        answer.contains("true"),
        "the decided revision's answer: {line}"
    );
}

/// A read of the inferred statements alone (`FROM onto:implicit`): run, EXPLAIN and
/// the plan each give the status of the revision the read was on. There an annotation
/// property's domain puts `:x a :C` in L only; a commit between the read and its status
/// removes the domain. The status stays `unsound`.
#[test]
fn a_read_of_the_inferred_statements_alone_keeps_the_mark_of_its_revision() {
    let read = "ASK FROM <http://www.ontotext.com/implicit> { :x a :C }";
    for path in ["run", "explain", "plan"] {
        let (store, ran) = racing(
            ":note a owl:AnnotationProperty ; rdfs:domain :C . :C a owl:Class . :x :note \"n\" .",
            "DELETE DATA { :note rdfs:domain :C }",
        );
        let request = crate::SparqlQueryRequest::all(format!("{MARK_PREFIXES}{read}"));
        let (prepared, cancel) = (
            store.prepare_query(&request).unwrap(),
            CancellationToken::new(),
        );
        let (mut answer, mut status) = (Vec::new(), None);
        match path {
            "run" => store
                .run_query_reporting(&prepared, &cancel, &mut answer, |s, _| {
                    status = s;
                    None
                })
                .unwrap(),
            "explain" => {
                status = store
                    .explain_query(&prepared, &cancel)
                    .unwrap()
                    .completeness
            }
            _ => status = store.plan_query(&prepared, &cancel).unwrap().completeness,
        }
        let status = status.expect("a status");
        let answer = String::from_utf8(answer).unwrap();
        let line = format!("{path}: {answer} {} {:?}", status.as_str(), status.reasons);
        eprintln!("{line}");
        assert!(
            ran.get(),
            "{line}: no commit between the read and its status"
        );
        assert!(path != "run" || answer.contains("true"), "{line}");
        assert_eq!(status.as_str(), "unsound", "{line}");
    }
}

/// The ontology read the status needs, refused at its budget (nothing cached for the
/// revision, neither its ontology nor its mark, and the bounds' memory spent, between the
/// decision and the status): whether
/// OWL 2 DL reads the data otherwise than the rules isn't known, so the answers are
/// `unsound` with that reason, and an exact read is refused. The control: the same exact
/// read with the memory free is answered. The store holds a term equal to another, so the
/// status needs the ontology: its indexes alone don't decide the mark ([`by_index`]).
#[test]
fn an_ontology_read_refused_at_its_budget_leaves_the_answers_unsound() {
    let store = lower_true_store_with(
        crate::StoreConfig {
            total_query_memory_bytes: 64 << 20,
            ..crate::StoreConfig::in_memory()
        },
        ":b owl:sameAs :d .",
    );
    let mut request = crate::SparqlQueryRequest::all("ASK { ?x a <urn:test:B> }");
    request.dl_answers = Some(crate::DlAnswers::Exact);
    let prepared = store.prepare_query(&request).unwrap();
    let run = || {
        store.run_query_reporting(
            &prepared,
            &CancellationToken::new(),
            &mut Vec::new(),
            |_, _| None,
        )
    };
    assert!(run().is_ok(), "the control: {:?}", run().map(|_| ()));
    let kept = Arc::clone(store.dl().bounds.kept());
    let spent = std::rc::Rc::new(std::cell::Cell::new(0));
    let (cache, budget, held) = (
        Arc::clone(&store),
        Arc::clone(&kept),
        std::rc::Rc::clone(&spent),
    );
    crate::service::hooks::AFTER_DECIDED.set(Some(Box::new(move || {
        drop(cache.dl().query_ontology.0.lock().unwrap().take());
        // Nor the mark the control's read kept for the revision.
        let snapshot = cache.engine().snapshot();
        let basis = crate::service::PublicationBasis::of(&snapshot).expect("published basis");
        drop(basis.omission.lock().unwrap().take());
        let rest = budget.remaining();
        budget.charge(rest).unwrap();
        held.set(rest);
    })));
    let refused = run();
    kept.release(spent.get());
    assert!(spent.get() > 0, "the hook spent the bounds' memory");
    let answer = match refused {
        Err(crate::StoreError::Incomplete(answer)) => answer,
        other => panic!(
            "expected the exact read refused, got {:?}",
            other.map(|_| ())
        ),
    };
    let reasons: Vec<&str> = answer
        .status
        .reasons
        .iter()
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(answer.status.as_str(), "unsound", "{reasons:?}");
    assert!(
        reasons.iter().any(|r| r.contains("isn't known")),
        "{reasons:?}"
    );
}

thread_local! {
    /// How often this thread's marks went to the whole ontology, read or cached
    /// ([`reads_differently`]).
    pub(super) static ONTOLOGY_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Data a read leaves the rules route for: OWL 2 RL has no rule for a union as a superclass.
pub(super) const OFF_ROUTE: &str =
    ":Pet rdfs:subClassOf [ owl:unionOf ( :Dog :Cat ) ] . :tib a :Pet . ";

/// `ASK { :tib a :Pet }` over a store under `owl2-dl` (with `config`) with [`OFF_ROUTE`] and
/// `data` committed, read committed and then inside a transaction adding `pending`: for each
/// read, the mark's reasons and how often its mark went to the whole ontology; then the mark
/// the whole committed ontology gives ([`by_ontology`]).
fn marks_and_passes(
    config: crate::StoreConfig,
    data: &str,
    pending: &str,
) -> (Vec<(Vec<String>, usize)>, Option<String>) {
    use crate::{SparqlUpdateRequest, StatementOp, StatementsRequest};
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(StoreService::new(config).unwrap());
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    commit(&pipeline, &format!("INSERT DATA {{ {OFF_ROUTE}{data} }}"));
    let prepared = store
        .prepare_query(&crate::SparqlQueryRequest::all(format!(
            "{MARK_PREFIXES}ASK {{ :tib a :Pet }}"
        )))
        .unwrap();
    let update = format!("{MARK_PREFIXES}INSERT DATA {{ {pending} }}");
    let mut reads = Vec::new();
    for inside in [false, true] {
        ONTOLOGY_PASSES.set(0);
        let (mut status, cancel) = (None, CancellationToken::new());
        let out = Vec::<u8>::new();
        match inside {
            false => store.run_query_reporting(&prepared, &cancel, out, |s, _| {
                status = s;
                None
            }),
            true => store.run_query_pending_reporting(
                &StatementsRequest::new(vec![StatementOp::Update(SparqlUpdateRequest::new(
                    update.clone(),
                ))]),
                &prepared,
                &cancel,
                out,
                |s, _| {
                    status = s;
                    None
                },
            ),
        }
        .unwrap();
        let marks = status
            .expect("a status")
            .reasons
            .clone()
            .into_iter()
            .filter(|r| r.text.contains(ONLY))
            .map(|r| r.text)
            .collect();
        reads.push((marks, ONTOLOGY_PASSES.get()));
    }
    let snapshot = store.engine().snapshot();
    let whole = read_ontology(&store, &snapshot, &|| false).expect("the ontology");
    (reads, by_ontology(&snapshot, whole.value()))
}

/// A read off the rules route of a store with neither an annotation-property axiom nor an
/// equality is told no mark, committed and inside a transaction. Neither read's mark goes to
/// the whole ontology: the store's indexes and the commit's record show there is neither, and
/// the pending change, a member of a class the base declares, keeps the record
/// (`bounds::keeps_record`).
#[test]
fn a_store_without_annotation_axioms_or_equality_is_marked_without_the_ontology() {
    let (reads, _) = marks_and_passes(
        crate::StoreConfig::in_memory(),
        ":Pet a owl:Class . :tib :owner :ann . :ann rdfs:label \"Ann\" .",
        ":rex a :Pet .",
    );
    assert_eq!(
        reads,
        [(vec![], 0), (vec![], 0)],
        "[committed, pending]: (the mark's reasons, passes over the whole ontology)"
    );
}

/// Spec (a pending read takes its base's record of what the reader left out only where its
/// changes keep it, `bounds::keeps_record`): a change that
/// names a reserved name, changes the schema, says something about the ontology's node, or
/// gives a property an axiom names a second kind (a literal on an object property) may change
/// what the reader reads. Its pending read passes once over its own ontology and is told what
/// that tells: the reserved name and the second kind a mark, the schema and the header
/// statement none. A data-only change over a base whose premise has a break is told the
/// base's break, from the base's record, without the ontology.
#[test]
fn a_pending_read_takes_its_bases_record_only_where_its_changes_keep_it() {
    let owner = ":tib :owner :ann . ";
    // (the case, the base past the route's own data, the pending change, a word of the
    // pending read's one mark (`None`: no mark), its passes over the whole ontology)
    let cases = [
        (
            "a reserved name",
            String::new(),
            ":rex :owner rdfs:Resource .",
            Some("were left out"),
            1,
        ),
        (
            "a schema change",
            String::new(),
            ":Dog rdfs:subClassOf :Pet .",
            None,
            1,
        ),
        (
            "a header statement",
            ":onto a owl:Ontology . ".to_owned(),
            ":onto :owner :ann .",
            None,
            1,
        ),
        (
            "a second kind",
            ":owner rdfs:domain :Pet . ".to_owned(),
            ":rex :owner \"Rex\" .",
            Some("two kinds"),
            1,
        ),
        (
            "a base with a break",
            ":ann :owner rdfs:Resource . ".to_owned(),
            ":rex a :Pet .",
            Some("were left out"),
            0,
        ),
    ];
    let mut wrong = Vec::new();
    for (case, base, change, word, passes) in cases {
        let data = format!("{owner}{base}");
        let (reads, _) = marks_and_passes(crate::StoreConfig::in_memory(), &data, change);
        let (marks, made) = &reads[1];
        let told = match word {
            None => marks.is_empty(),
            Some(word) => marks.len() == 1 && marks[0].contains(word),
        };
        if !told || *made != passes {
            wrong.push(format!("{case}: (marks, passes) {:?}", reads[1]));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (*Mapping to RDF* Table 17: a reification annotates its main triple, which the graph
/// states; the reader reports one whose main triple is absent, `Diagnostic::Malformed`):
/// deleting a triple that a surviving `owl:Axiom` names as its main triple leaves that node
/// annotating nothing, so the base's record no longer holds. On the rules route and off it, a
/// read inside a transaction that deletes it, and a committed read after a commit that does,
/// are each told the mark a fresh read of that data gives: a part left out.
#[test]
fn a_deleted_triple_a_surviving_reification_names_is_told_as_a_fresh_read_tells_it() {
    use crate::{SparqlUpdateRequest, StatementOp, StatementsRequest};
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let reified = ":tib :owner :ann . [ a owl:Axiom ; owl:annotatedSource :tib ; \
                   owl:annotatedProperty :owner ; owl:annotatedTarget :ann ; \
                   rdfs:comment \"since 2020\" ] . ";
    let delete = "DELETE DATA { :tib :owner :ann . }";
    let left_out = |marks: &[String]| marks.len() == 1 && marks[0].contains("were left out");
    let mut wrong = Vec::new();
    for (route, base) in [
        ("off the route", OFF_ROUTE),
        ("on the route", ":tib a :Pet . "),
    ] {
        let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
        let pipeline = crate::MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                ReasoningMode::Owl2Dl,
            ))),
        );
        commit(&pipeline, &format!("INSERT DATA {{ {base}{reified} }}"));
        let ask = format!("{MARK_PREFIXES}ASK {{ :tib a :Pet }}");
        let prepared = || {
            let request = crate::SparqlQueryRequest::all(ask.clone());
            store.prepare_query(&request).unwrap()
        };
        let marks = |status: Option<crate::Claim>| -> Vec<String> {
            let reasons = status.expect("a status").reasons.clone().into_iter();
            reasons
                .filter(|r| r.text.contains(ONLY))
                .map(|r| r.text)
                .collect()
        };
        // Inside a transaction that deletes it.
        let (mut status, cancel) = (None, CancellationToken::new());
        let update = SparqlUpdateRequest::new(format!("{MARK_PREFIXES}{delete}"));
        let ops = StatementsRequest::new(vec![StatementOp::Update(update)]);
        let out = Vec::<u8>::new();
        let read = store.run_query_pending_reporting(&ops, &prepared(), &cancel, out, |s, _| {
            status = s;
            None
        });
        read.unwrap();
        let pending = marks(status);
        // After a commit that deletes it.
        commit(&pipeline, delete);
        let mut status = None;
        let out = Vec::<u8>::new();
        let read = store.run_query_reporting(&prepared(), &cancel, out, |s, _| {
            status = s;
            None
        });
        read.unwrap();
        let committed = marks(status);
        // A fresh read of that data.
        let snapshot = store.engine().snapshot();
        let whole = read_ontology(&store, &snapshot, &|| false).expect("the ontology");
        let fresh = by_ontology(&snapshot, whole.value());
        if !fresh.as_ref().is_some_and(|f| f.contains("were left out")) {
            wrong.push(format!("{route}: setup: a fresh read tells {fresh:?}"));
        }
        if !left_out(&pending) {
            wrong.push(format!("{route}: inside the transaction: {pending:?}"));
        }
        if !left_out(&committed) {
            wrong.push(format!("{route}: after the commit: {committed:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (*Mapping to RDF* Table 17, as above): a triple that a surviving `owl:Axiom` names,
/// deleted by one commit and inserted again by the next, gives the node its main triple back.
/// A committed read after the deletion is told the part left out, and after the insert what a
/// fresh read of that data tells: nothing. The property is declared an object property, so
/// the insert only asserts something over U1's signature, and the consistency check is off,
/// so no check reads the data again. Starting off the rules route and on it: the deletion
/// leaves a part out, so the insert's commit starts off the route either way.
#[test]
fn a_reinserted_triple_a_surviving_reification_names_is_told_as_a_fresh_read_tells_it() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let reified = ":owner a owl:ObjectProperty . :tib :owner :ann . [ a owl:Axiom ; \
                   owl:annotatedSource :tib ; owl:annotatedProperty :owner ; \
                   owl:annotatedTarget :ann ; rdfs:comment \"since 2020\" ] . ";
    let mut wrong = Vec::new();
    for (route, base) in [
        ("off the route", OFF_ROUTE),
        ("on the route", ":tib a :Pet . "),
    ] {
        let config = crate::StoreConfig {
            dl: crate::DlConfig {
                consistency: crate::DlConsistency::Off,
                ..crate::DlConfig::default()
            },
            ..crate::StoreConfig::in_memory()
        };
        let store = Arc::new(StoreService::new(config).unwrap());
        let pipeline = crate::MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                ReasoningMode::Owl2Dl,
            ))),
        );
        commit(&pipeline, &format!("INSERT DATA {{ {base}{reified} }}"));
        let marks = || -> Vec<String> {
            let request =
                crate::SparqlQueryRequest::all(format!("{MARK_PREFIXES}ASK {{ :tib a :Pet }}"));
            let prepared = store.prepare_query(&request).unwrap();
            let (mut status, out) = (None, Vec::<u8>::new());
            let read =
                store.run_query_reporting(&prepared, &CancellationToken::new(), out, |s, _| {
                    status = s;
                    None
                });
            read.unwrap();
            let reasons = status.expect("a status").reasons.clone().into_iter();
            reasons
                .filter(|r| r.text.contains(ONLY))
                .map(|r| r.text)
                .collect()
        };
        commit(&pipeline, "DELETE DATA { :tib :owner :ann . }");
        let deleted = marks();
        if !(deleted.len() == 1 && deleted[0].contains("were left out")) {
            wrong.push(format!("{route}: setup: after the deletion: {deleted:?}"));
        }
        commit(&pipeline, "INSERT DATA { :tib :owner :ann . }");
        let snapshot = store.engine().snapshot();
        let whole = read_ontology(&store, &snapshot, &|| false).expect("the ontology");
        let fresh = by_ontology(&snapshot, whole.value());
        let inserted = marks();
        if fresh.is_some() {
            wrong.push(format!(
                "{route}: setup: a fresh read after the insert tells {fresh:?}"
            ));
        }
        if !inserted.is_empty() {
            wrong.push(format!("{route}: after the insert: {inserted:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A store under `owl2-dl` with `base` committed and the consistency check off, so no check
/// reads the data again: a commit's record is the one it carries over or reads.
fn unchecked(base: &str) -> (Arc<StoreService>, crate::MutationPipeline) {
    let dl = crate::DlConfig {
        consistency: crate::DlConsistency::Off,
        ..crate::DlConfig::default()
    };
    opened(
        crate::StoreConfig {
            dl,
            ..crate::StoreConfig::in_memory()
        },
        base,
    )
}

/// A store of `config` under `owl2-dl` with `base` committed.
fn opened(config: crate::StoreConfig, base: &str) -> (Arc<StoreService>, crate::MutationPipeline) {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(StoreService::new(config).unwrap());
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    commit(&pipeline, &format!("INSERT DATA {{ {base} }}"));
    (store, pipeline)
}

/// Spec (the reader types an undeclared property by its uses, every statement of it counted:
/// `nrese_owl::mapping::use_kind`): `:p` has an IRI
/// value and, on the ontology's node, a literal one, so it is an object property (and, by the
/// header statement, an annotation property: a name of two kinds), whose range is a class's
/// complement. Deleting the IRI value leaves it a data property by the literal, whose range
/// is then no data range, which the reader leaves out. With no consistency check reading the
/// data again, the commit's record is what a fresh read of that data tells: the part left
/// out. (A read inside the deleting transaction is told its base's record, which names the
/// two kinds: a pending read takes a base's record that tells something whatever its
/// changes, `reads_differently`.)
#[test]
fn a_deleted_value_that_typed_an_undeclared_property_is_told_as_a_fresh_read_tells_it() {
    let (store, pipeline) = unchecked(&format!(
        "{OFF_ROUTE}:p rdfs:range [ owl:complementOf :C ] . :s :p :o . \
         :ont a owl:Ontology ; :p \"v\" . "
    ));
    let route = store.dl_bounds().last;
    commit(&pipeline, "DELETE DATA { :s :p :o . }");
    let (record, fresh) = record_and_fresh(&store);
    assert!(
        fresh.as_ref().is_some_and(|f| f.contains("were left out")),
        "setup: a fresh read tells {fresh:?}"
    );
    assert_eq!(
        first_named(&record),
        first_named(&fresh),
        "from {route}: the commit's record, and a fresh read"
    );
}

/// The record of what the reader left out that the latest commit published, which it must
/// have published, and what a fresh read of the data it left tells ([`by_ontology`]).
fn record_and_fresh(store: &StoreService) -> (Option<String>, Option<String>) {
    let snapshot = store.engine().snapshot();
    let record = (store.dl().status())
        .filter(|s| s.revision == snapshot.revision())
        .and_then(|s| s.left_out);
    let Some(record) = record else {
        panic!("the commit published no record of what the reader left out");
    };
    let whole = read_ontology(store, &snapshot, &|| false).expect("the ontology");
    (record, by_ontology(&snapshot, whole.value()))
}

/// Spec (the reader types an undeclared property by its uses, as above): `:p` is the inverse
/// of `:q`, so U1 knows it as an object property, and its one value, on the ontology's node,
/// is a literal, so the reader reads it as a data property, whose range, a class's
/// complement, is no data range. Inserting an IRI value makes it an object property, whose
/// range that is. With no consistency check reading the data again, the commit's record is
/// what a fresh read of that data tells: how many parts, and of which kind (left out, or read
/// otherwise by the rules); which part it names first follows the read's order, so it isn't
/// compared.
#[test]
fn an_inserted_value_that_retypes_an_undeclared_property_is_told_as_a_fresh_read_tells_it() {
    let (store, pipeline) = unchecked(&format!(
        "{OFF_ROUTE}:p owl:inverseOf :q ; rdfs:range [ owl:complementOf :C ] . \
         :ont a owl:Ontology ; :p \"v\" . "
    ));
    let route = store.dl_bounds().last;
    commit(&pipeline, "INSERT DATA { :s :p :o . }");
    let (record, fresh) = record_and_fresh(&store);
    let parts = |reason: &Option<String>| {
        let reason = reason.as_deref().unwrap_or("");
        let head = reason.split("; first: ").next().unwrap_or("");
        head.split(", whose statements")
            .next()
            .unwrap_or("")
            .to_owned()
    };
    assert_eq!(
        parts(&record),
        parts(&fresh),
        "from {route}: the commit's record {record:?}, and a fresh read {fresh:?}"
    );
}

/// Spec (*Mapping to RDF* Table 17: `owl:annotatedSource` is a reification's role, which the
/// reader reads only as one; a statement of it between two names is no OWL 2 DL, and is left
/// out): a store whose restriction on `owl:annotatedSource` the reader leaves out (a reserved
/// name), then a commit of `:x owl:annotatedSource :y`, with no consistency check reading the
/// data again. The commit's record is what a fresh read of that data tells: the parts it
/// leaves out, the new statement among them (which part it names first follows the read's
/// order, so it isn't compared).
#[test]
fn a_statement_of_a_reification_role_is_told_as_a_fresh_read_tells_it() {
    let (store, pipeline) = unchecked(&format!(
        "{OFF_ROUTE}:Pet rdfs:subClassOf [ a owl:Restriction ; \
         owl:onProperty owl:annotatedSource ; owl:someValuesFrom :Dog ] . "
    ));
    let route = store.dl_bounds().last;
    commit(&pipeline, "INSERT DATA { :x owl:annotatedSource :y . }");
    let (record, fresh) = record_and_fresh(&store);
    assert!(
        fresh.as_ref().is_some_and(|f| f.contains("were left out")),
        "setup: a fresh read tells {fresh:?}"
    );
    assert_eq!(
        first_named(&record),
        first_named(&fresh),
        "from {route}: the commit's record, and a fresh read"
    );
}

/// Spec (a read inside a transaction takes its base's clean record only where every change is
/// plain, a statement the reader takes as an assertion or an annotation and which gives no name
/// a kind it didn't have, `nrese_owl::all_plain`): each change found so far to alter what the
/// reader reports is refused (a reified main triple deleted and inserted again, a retyping
/// deletion and insertion, a statement of a reification's role, a second kind given to a name
/// that an axiom or an ontology's header uses, a triple term where an individual belongs, a
/// name read by a structure alone); a member of a class and a value of a property, declared or
/// used so by a statement that stays, or new to the data, and an annotation, inserted and
/// deleted, take the base's clean record, and are told what their own ontology tells. With a
/// second kind in assertions alone counted (the default) and fatal (`dl.treatments`).
#[test]
fn a_pending_read_takes_its_bases_record_only_for_plain_changes() {
    use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
    let iri = |t: &str| {
        let (ns, local) = match t.split_once(':') {
            Some(("", local)) => ("urn:test:", local),
            Some(("rdfs", local)) => ("http://www.w3.org/2000/01/rdf-schema#", local),
            Some(("owl", local)) => ("http://www.w3.org/2002/07/owl#", local),
            Some(("sh", local)) => ("http://www.w3.org/ns/shacl#", local),
            _ => ("http://www.w3.org/1999/02/22-rdf-syntax-ns#", "type"),
        };
        NamedNode::new_unchecked(format!("{ns}{local}"))
    };
    let quad = |[s, p, o]: [&str; 3]| {
        let o: Term = match o.strip_prefix('"') {
            Some(value) => Literal::new_simple_literal(value.trim_end_matches('"')).into(),
            None if o == "<<>>" => nrese_rdf::Triple::new(iri(":a"), iri(":b"), iri(":c")).into(),
            None => iri(o).into(),
        };
        Quad::new(iri(s), iri(p), o, GraphName::DefaultGraph)
    };
    let declared = format!(
        "{OFF_ROUTE}:Pet a owl:Class . :owns a owl:ObjectProperty . \
         :age a owl:DatatypeProperty . :tib :owns :ann ; :age \"3\" . "
    );
    let axiom = "[ a owl:Axiom ; owl:annotatedSource :tib ; owl:annotatedProperty :owner ; \
                 owl:annotatedTarget :ann ; rdfs:comment \"since 2020\" ] . ";
    let typed = ":p rdfs:range [ owl:complementOf :C ] . :ont a owl:Ontology ; :p \"v\" . ";
    let rules = ":Pet a owl:Class . :tib a :Pet ; rdfs:label \"tib\" ; owl:versionInfo \"1\" . ";
    let functional = ":p a owl:FunctionalProperty . ";
    // (the case, the base, inserted, deleted, whether it takes the record)
    type Change = &'static [[&'static str; 3]];
    let cases: Vec<(&str, String, Change, Change, bool)> = vec![
        (
            "a member",
            declared.clone(),
            &[[":rex", "a", ":Pet"]],
            &[],
            true,
        ),
        (
            "an object value",
            declared.clone(),
            &[[":rex", ":owns", ":bone"]],
            &[],
            true,
        ),
        (
            "a data value",
            declared.clone(),
            &[[":rex", ":age", "\"2\""]],
            &[],
            true,
        ),
        (
            "the three deleted",
            declared.clone(),
            &[],
            &[
                [":tib", "a", ":Pet"],
                [":tib", ":owns", ":ann"],
                [":tib", ":age", "\"3\""],
            ],
            true,
        ),
        (
            "a reified main triple deleted",
            format!("{OFF_ROUTE}:owner a owl:ObjectProperty . :tib :owner :ann . {axiom}"),
            &[],
            &[[":tib", ":owner", ":ann"]],
            false,
        ),
        (
            "a reified main triple inserted again",
            format!("{OFF_ROUTE}:owner a owl:ObjectProperty . {axiom}"),
            &[[":tib", ":owner", ":ann"]],
            &[],
            false,
        ),
        (
            "a retyping deletion",
            format!("{OFF_ROUTE}{typed}:s :p :o . "),
            &[],
            &[[":s", ":p", ":o"]],
            false,
        ),
        (
            "a statement of a reification's role",
            format!(
                "{OFF_ROUTE}:Pet rdfs:subClassOf [ a owl:Restriction ; \
                 owl:onProperty owl:annotatedSource ; owl:someValuesFrom :Dog ] . "
            ),
            &[[":x", "owl:annotatedSource", ":y"]],
            &[],
            false,
        ),
        (
            "a retyping insertion",
            format!("{OFF_ROUTE}:p owl:inverseOf :q . {typed}"),
            &[[":s", ":p", ":o"]],
            &[],
            false,
        ),
        (
            "a label on the rules route",
            rules.to_owned(),
            &[[":rex", "rdfs:label", "\"rex\""]],
            &[],
            true,
        ),
        (
            "a version on the rules route",
            rules.to_owned(),
            &[[":tib", "owl:versionInfo", "\"2\""]],
            &[],
            true,
        ),
        (
            "a value of a property declared a class too",
            ":knows a owl:ObjectProperty , rdfs:Class . :tib :knows :ann . ".to_owned(),
            &[[":rex", ":knows", ":bone"]],
            &[],
            true,
        ),
        (
            "a value about owl:Thing",
            declared.clone(),
            &[["owl:Thing", ":owns", ":bone"]],
            &[],
            false,
        ),
        (
            "a value about sh:NodeShape",
            declared.clone(),
            &[["sh:NodeShape", ":owns", ":bone"]],
            &[],
            true,
        ),
        (
            "a member of a class declared twice, as one kind",
            format!("{declared}:Pet a rdfs:Class . "),
            &[[":rex", "a", ":Pet"]],
            &[],
            true,
        ),
        (
            "the first use of an undeclared property and class",
            OFF_ROUTE.to_owned(),
            &[
                [":rex", ":likes", ":tib"],
                [":rex", ":name", "\"Rex\""],
                [":rex", "a", ":Dachshund"],
            ],
            &[],
            true,
        ),
        (
            "a further use of an undeclared property and class",
            format!("{OFF_ROUTE}:ann :likes :tib ; :name \"Ann\" ; a :Person . "),
            &[
                [":rex", ":likes", ":tib"],
                [":rex", ":name", "\"Rex\""],
                [":rex", "a", ":Person"],
            ],
            &[],
            true,
        ),
        (
            "one of two uses of an undeclared property deleted",
            format!("{OFF_ROUTE}:ann :likes :tib . :rex :likes :tib . "),
            &[],
            &[[":rex", ":likes", ":tib"]],
            true,
        ),
        (
            "a literal value of a functional property used with IRIs",
            format!("{OFF_ROUTE}{functional}:x :p :y . "),
            &[[":z", ":p", "\"v\""]],
            &[],
            false,
        ),
        (
            "a value of a property only a header uses",
            format!("{OFF_ROUTE}:h a owl:Ontology ; :p \"v\" . "),
            &[[":x", ":p", "\"w\""]],
            &[],
            false,
        ),
        (
            "the first link of a property whose one name as a value is reserved",
            format!("{OFF_ROUTE}:x :p owl:Thing , \"v\" . "),
            &[[":y", ":p", ":z"]],
            &[],
            false,
        ),
        (
            "the last such link deleted",
            format!("{OFF_ROUTE}:x :p owl:Thing , \"v\" . :y :p :z . "),
            &[],
            &[[":y", ":p", ":z"]],
            false,
        ),
        (
            "the last literal of a property used with IRIs deleted",
            format!("{OFF_ROUTE}:x :p :y . :z :p \"v\" . "),
            &[],
            &[[":z", ":p", "\"v\""]],
            false,
        ),
        (
            "two kinds of value in the first use of a property",
            OFF_ROUTE.to_owned(),
            &[[":x", ":p", "\"v\""], [":y", ":p", ":z"]],
            &[],
            false,
        ),
        (
            "the first value of a property the data names as functional",
            format!("{OFF_ROUTE}{functional}"),
            &[[":x", ":p", "\"v\""]],
            &[],
            false,
        ),
        (
            "a triple term as a declared object property's value",
            declared.clone(),
            &[[":rex", ":owns", "<<>>"]],
            &[],
            false,
        ),
        (
            "a triple term as a new property's value",
            OFF_ROUTE.to_owned(),
            &[[":rex", ":says", "<<>>"]],
            &[],
            false,
        ),
        (
            "a member of a class used as a datatype",
            format!("{OFF_ROUTE}:age a owl:DatatypeProperty ; rdfs:range :T . "),
            &[[":x", "a", ":T"]],
            &[],
            false,
        ),
        (
            "a statement about the ontology's node",
            format!("{declared}:h a owl:Ontology . "),
            &[[":h", ":likes", "\"v\""]],
            &[],
            false,
        ),
    ];
    let mut wrong = Vec::new();
    let bare = [nrese_owl::Treatment::Counted, nrese_owl::Treatment::Fatal];
    let settings = bare.map(|two_kinds_bare| crate::StoreConfig {
        dl: crate::DlConfig {
            treatments: nrese_owl::Treatments {
                two_kinds_bare,
                ..nrese_owl::Treatments::default()
            },
            ..crate::DlConfig::default()
        },
        ..crate::StoreConfig::in_memory()
    });
    let runs = (cases.iter()).flat_map(|case| settings.iter().map(move |config| (case, config)));
    for ((case, base, inserted, deleted, takes), config) in runs {
        let (inserted, deleted, takes) = (*inserted, *deleted, *takes);
        let (store, _pipeline) = opened(config.clone(), base);
        let route = store.dl_bounds().last;
        let case = format!("{case}, {:?}", config.dl.treatments.two_kinds_bare);
        if case.contains("on the rules route") && route != "rules" {
            wrong.push(format!(
                "{case}: setup: the base is off the rules route ({route})"
            ));
        }
        let snapshot = store.engine().snapshot();
        let mut tx = store
            .engine()
            .speculative(Arc::new(nrese_exec::Budget::unlimited()));
        for &change in inserted {
            tx.try_insert(quad(change).as_ref()).unwrap();
        }
        for &change in deleted {
            tx.remove(quad(change).as_ref()).unwrap();
        }
        let keeps_record = crate::dl::bounds::transaction_keeps_record(&tx);
        if keeps_record != takes {
            wrong.push(format!(
                "{case} (from {route}): takes the record: {keeps_record}"
            ));
        }
        if !takes {
            // What a record taken for these would hide: a full read tells the second kind.
            let fatal = config.dl.treatments.two_kinds_bare == nrese_owl::Treatment::Fatal;
            if case.starts_with("a literal value of a functional property")
                || fatal && case.starts_with("a value of a property only a header uses")
            {
                let pending = tx.pending_snapshot().unwrap();
                let at = Revision::Pending {
                    base: &snapshot,
                    snapshot: &pending,
                    deletes: false,
                    cancel: &CancellationToken::new(),
                    facts: None,
                    memory: None,
                };
                let own = reads_differently(&store, at);
                if !own.as_ref().is_some_and(|why| why.contains("two kinds")) {
                    wrong.push(format!("{case}: setup: its own ontology tells {own:?}"));
                }
            }
            continue;
        }
        // The record is taken, and clean, and tells what its own ontology tells.
        let pending = tx.pending_snapshot().unwrap();
        let record = (store.dl().status())
            .filter(|s| s.revision == snapshot.revision())
            .and_then(|s| s.left_out);
        if record != Some(None) || by_index(&pending) != Some(None) {
            wrong.push(format!(
                "{case}: setup: the record {record:?} isn't taken alone"
            ));
        }
        PendingAnswers::keep_changes(&pending, &tx, &nrese_exec::Envelope::unlimited());
        let at = Revision::Pending {
            base: &snapshot,
            snapshot: &pending,
            deletes: !deleted.is_empty(),
            cancel: &CancellationToken::new(),
            facts: None,
            memory: None,
        };
        let told = reads_differently(&store, at);
        let own = super::pending_reading_tests::alone(|| reads_differently(&store, at));
        if told != own {
            wrong.push(format!("{case}: told {told:?}, its own ontology {own:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A revision with no record of what the reader left out (as a reopened store has none; a
/// commit after a delta takes its base's). Committed reads at that revision (a plan, EXPLAIN,
/// the inferred statements alone), one after another, are each told the same mark, the
/// reader's, and their marks pass over the whole ontology at most once between them, not
/// once per read. (Two that miss at once may each pass; both publish the same mark.)
#[test]
fn committed_reads_without_a_record_pass_over_the_ontology_at_most_once() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let value = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#value>";
    let stores = [
        ("nothing left out", ":tib :owner :ann .".to_owned(), false),
        (
            "a reserved name",
            format!("{value} rdfs:domain :Pet . :ann {value} :tib ."),
            true,
        ),
    ];
    let mut wrong = Vec::new();
    for (name, data, left_out) in stores {
        let config = crate::StoreConfig {
            dl: crate::DlConfig {
                consistency: crate::DlConsistency::Off,
                ..crate::DlConfig::default()
            },
            ..crate::StoreConfig::in_memory()
        };
        let store = Arc::new(StoreService::new(config).unwrap());
        let reasoner = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl);
        let pipeline = crate::MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(reasoner)),
        );
        commit(&pipeline, &format!("INSERT DATA {{ {OFF_ROUTE}{data} }}"));
        commit(&pipeline, "INSERT DATA { :rex a :Pet . }");
        *store.dl().status.lock().unwrap() = None;
        let snapshot = store.engine().snapshot();
        let reads: Vec<(bool, usize)> = (0..3)
            .map(|_| {
                ONTOLOGY_PASSES.set(0);
                let told = reads_differently(&store, Revision::Committed(&snapshot));
                (told.is_some(), ONTOLOGY_PASSES.get())
            })
            .collect();
        let passes: usize = reads.iter().map(|&(_, p)| p).sum();
        if passes > 1 || reads.iter().any(|&(told, _)| told != left_out) {
            wrong.push(format!("{name}: (told, passes) {reads:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Off the route, `:p` has a domain and is given a literal and an IRI: a name of two kinds,
/// which breaks the premise of the rules' closure. With no record of the revision (as a
/// reopened store has none), the consistency check a read runs records what the premise
/// tells, never "nothing left out", and a committed read is told it.
#[test]
fn a_consistency_check_records_what_the_premise_tells() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let dir = tempfile::tempdir().expect("store directory");
    let config = crate::StoreConfig::on_disk(dir.path());
    let store = Arc::new(StoreService::new(config.clone()).unwrap());
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    let two_kinds = ":C a owl:Class . :p rdfs:domain :C . :a :p \"x\" . :b :p :c .";
    commit(
        &pipeline,
        &format!("INSERT DATA {{ {OFF_ROUTE}{two_kinds} }}"),
    );
    drop(pipeline);
    drop(store);
    let store = StoreService::new(config).expect("reopen store");
    store.use_dl(true, false);
    let snapshot = store.engine().snapshot();
    assert!(crate::service::PublicationBasis::dl_status(&snapshot).is_none());
    let _ = consistency_at(
        &store,
        &snapshot,
        &unproved_view(&snapshot),
        &CancellationToken::new(),
        Deadline::after(store.config().dl.timeout),
        &nrese_exec::Envelope::unlimited(),
    );
    let recorded = crate::service::PublicationBasis::dl_status(&snapshot)
        .expect("a record")
        .left_out;
    assert!(
        matches!(&recorded, Some(Some(why)) if why.contains("two kinds")),
        "the record names the two kinds: {recorded:?}"
    );
    let told = reads_differently(&store, Revision::Committed(&snapshot));
    assert!(told.is_some(), "a committed read is told it");
}

/// A read reports omissions from the ontology of its pinned publication.
#[test]
fn an_omission_record_follows_the_publication_that_read_it() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    commit(&pipeline, &format!("INSERT DATA {{ {OFF_ROUTE} }}"));
    let clean = store.engine().snapshot();
    commit(
        &pipeline,
        "INSERT DATA {
        :C a owl:Class . :p rdfs:domain :C . :a :p \"x\" . :b :p :c .
    }",
    );
    let omitted = store.engine().snapshot();
    commit(&pipeline, "DELETE DATA { :a :p \"x\" . }");
    let repaired = store.engine().snapshot();
    ONTOLOGY_PASSES.set(0);
    assert!(reads_differently(&store, Revision::Committed(&clean)).is_none());
    assert!(
        reads_differently(&store, Revision::Committed(&omitted))
            .is_some_and(|why| why.contains("two kinds"))
    );
    assert!(reads_differently(&store, Revision::Committed(&repaired)).is_none());
    assert_eq!(
        ONTOLOGY_PASSES.get(),
        0,
        "the publications carry their own records"
    );
}

const PREF_LABEL: &str = "<http://www.w3.org/2004/02/skos/core#prefLabel>";

/// A store with an annotation-property axiom of each kind (a domain, a range, a
/// super-property: SKOS declares its labels annotation properties under `rdfs:label`), or
/// with two annotation properties that have axioms, and no term equal to another. A read off
/// the rules route is told the mark the whole ontology gives, naming the property, committed
/// and inside a transaction, and its mark takes it from the store's indexes, without going
/// to the whole ontology. A blank node declared an annotation property names none: the reader
/// leaves its axiom out, and the store is told that part left out (the commit's record, which
/// names the part where the whole ontology alone doesn't: compared without it, [`first_named`]).
#[test]
fn an_annotation_property_axiom_marks_the_read_without_the_ontology() {
    let property = |p: &str| format!("{p} a owl:AnnotationProperty ; ");
    let stores: [(&str, String, &[&str]); 5] = [
        (
            "domain only",
            property(":d") + "rdfs:domain :Pet .",
            &["<urn:test:d>"],
        ),
        (
            "range only",
            property(":r") + "rdfs:range :Pet .",
            &["<urn:test:r>"],
        ),
        (
            "sub-property only",
            property(PREF_LABEL)
                + &format!("rdfs:subPropertyOf rdfs:label . :tib {PREF_LABEL} \"Tib\" ."),
            &[PREF_LABEL],
        ),
        (
            "two properties",
            property(":m") + "rdfs:domain :Pet . " + &property(":n") + "rdfs:range :Pet .",
            &["<urn:test:m>", "<urn:test:n>"],
        ),
        ("a blank node", property("[]") + "rdfs:domain :Pet .", &[]),
    ];
    let mut wrong = Vec::new();
    for (store, data, names) in stores {
        let (reads, whole) =
            marks_and_passes(crate::StoreConfig::in_memory(), &data, ":rex a :Pet .");
        eprintln!("{store}: [committed, pending] {reads:?}, the whole ontology {whole:?}");
        let named = |w: &String| {
            let name = |n: &&str| w.starts_with(&format!("{n} has annotation-property axioms"));
            let left_out = "1 part(s) of the data aren't OWL 2 DL and were left out";
            names.iter().any(name) || names.is_empty() && w.starts_with(left_out)
        };
        let unnamed = |w: &String| first_named(&Some(w.clone()));
        let told: Vec<_> = whole.iter().map(unnamed).collect();
        let right = whole.as_ref().is_some_and(named)
            && reads.len() == 2
            && reads.iter().all(|(r, passes)| {
                (r.iter().map(unnamed).collect::<Vec<_>>(), *passes) == (told.clone(), 0)
            });
        if !right {
            wrong.push(store);
        }
    }
    assert!(
        wrong.is_empty(),
        "wrong: {wrong:?}; each store's (the mark's reasons, passes over the whole ontology) above"
    );
}

/// The control: a class name that is also an individual equal to another (under compact
/// equality) is a case only the ontology decides. Each read is told the mark naming it,
/// committed and inside a transaction, and its mark goes to the whole ontology once.
#[test]
fn a_punned_name_equal_to_another_is_marked_by_one_pass_over_the_ontology() {
    let config = crate::StoreConfig {
        equality_by_representatives: true,
        equality_compact: true,
        ..crate::StoreConfig::in_memory()
    };
    let (reads, _) = marks_and_passes(
        config,
        ":Dog a owl:Class , :Species ; owl:sameAs :Canis . :rex a :Dog .",
        ":fido a :Dog .",
    );
    let right = |(marks, passes): &(Vec<String>, usize)| {
        *passes == 1
            && marks.len() == 1
            && marks[0].starts_with("<urn:test:Dog> is a class, datatype or property name")
    };
    assert!(
        reads.len() == 2 && reads.iter().all(right),
        "[committed, pending]: (the mark's reasons, passes over the whole ontology): {reads:#?}"
    );
}

/// A small deterministic generator (the tests need no randomness crate).
pub(super) struct Draw(pub(super) u64);

impl Draw {
    pub(super) fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n as u64) as usize
    }

    pub(super) fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }
}

/// A reason without the part left out it names first (`left_out`): the commit's read and a
/// later one may meet the parts in another order. Of the part read otherwise, its kind stays
/// and its name goes (`Diagnostic::describe`'s "<kind>: <name>", a name may hold ": "): the
/// commit's record names it, a fresh read writes `_`.
fn first_named(reason: &Option<String>) -> Option<String> {
    let reason = reason.as_ref()?;
    let first = reason.find("; first: ");
    let tail = reason.rfind(&format!(": {ONLY}"));
    Some(match (first, reason.find(", whose statements"), tail) {
        (Some(a), Some(b), _) if a < b => format!("{}{}", &reason[..a], &reason[b..]),
        (Some(a), _, Some(b)) if a < b => {
            let kind = a + "; first: ".len();
            let end = reason[kind..b].find(": ").map_or(b, |k| kind + k);
            format!("{}{}", &reason[..end], &reason[b..])
        }
        _ => reason.clone(),
    })
}

/// What the store's indexes decide of the mark is what the whole ontology decides. Random
/// stores under `owl2-dl`, with and without compact equality: declarations (OWL 1's
/// `owl:OntologyProperty` among them), schema
/// statements and blank-node class expressions (whole or broken) on names, on blank nodes and
/// on the nine built-in annotation properties, as subjects and as super-properties; property
/// assertions with names and
/// literals (a property's kind flips with its use); `owl:sameAs`, asserted and through
/// functional properties; over the default and two named graphs. Each is read committed and
/// with random pending additions and deletions: the mark equals the whole ontology's, reason
/// for reason, but for the parts left out: a committed read is told what the commit recorded
/// (which must be the whole's), a pending one the base's record; a part left out that no
/// record tells comes after the indexes' decision. Which part left out a reason names first
/// follows the read's order, so it isn't compared. And wherever the indexes decide, their
/// answer is the whole ontology's past what it left out (most random stores leave a part out,
/// whose reason comes first). `NRESE_FUZZ_SEED` (default 0) varies the stores; each run prints
/// how often the indexes decided and how often the whole ontology found each reason.
#[test]
fn seeded_the_mark_by_the_indexes_is_the_mark_of_the_whole_ontology_on_random_stores() {
    use crate::{MutationCommand, MutationTicket, Requester, SparqlUpdateRequest};
    use nrese_rdf::{BlankNode, GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, Term};
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    const CASES: usize = 40;
    let iri = |ns: &str, local: &str| NamedNode::new_unchecked(format!("{ns}{local}"));
    let rdf = |l: &str| iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#", l);
    let rdfs = |l: &str| iri("http://www.w3.org/2000/01/rdf-schema#", l);
    let owl = |l: &str| iri("http://www.w3.org/2002/07/owl#", l);
    let mut names: Vec<NamedNode> = ["a", "b", "c", "A", "B", "p", "q"]
        .iter()
        .map(|n| iri("urn:test:", n))
        .collect();
    names.extend([
        iri("http://www.w3.org/2004/02/skos/core#", "prefLabel"),
        rdfs("label"),
    ]);
    // The other eight built-in annotation properties (rdfs:label is a name), as subjects and
    // as objects (a property's super-property), never declared.
    let builtins: Vec<NamedNode> = nrese_owl::BUILTIN_ANNOTATIONS[1..]
        .iter()
        .map(|i| NamedNode::new_unchecked(*i))
        .collect();
    let blanks: Vec<BlankNode> = (0..4)
        .map(|i| BlankNode::new_unchecked(format!("x{i}")))
        .collect();
    let mut types: Vec<NamedNode> = [
        "Class",
        "ObjectProperty",
        "DatatypeProperty",
        "AnnotationProperty",
        "OntologyProperty",
        "NamedIndividual",
        "Restriction",
        "FunctionalProperty",
    ]
    .into_iter()
    .map(owl)
    .collect();
    types.extend(names.iter().cloned());
    let mut schema: Vec<NamedNode> = ["subClassOf", "domain", "range", "subPropertyOf"]
        .into_iter()
        .map(rdfs)
        .collect();
    schema.extend(
        ["equivalentClass", "onProperty", "someValuesFrom", "unionOf"]
            .into_iter()
            .map(owl),
    );
    schema.extend([rdf("first"), rdf("rest"), rdfs("comment")]);
    let properties = [
        names[5].clone(),
        names[6].clone(),
        names[7].clone(),
        rdfs("label"),
    ];
    let mut objects: Vec<Term> = names.iter().cloned().map(Term::from).collect();
    objects.extend(blanks.iter().cloned().map(Term::from));
    objects.extend(builtins.iter().cloned().map(Term::from));
    objects.extend([
        Literal::new_simple_literal("l").into(),
        rdf("nil").into(),
        owl("Class").into(),
        owl("Thing").into(),
    ]);
    let graphs = [
        GraphName::DefaultGraph,
        iri("urn:test:", "g1").into(),
        iri("urn:test:", "g2").into(),
    ];
    let statement = |r: &mut Draw| {
        let subject: NamedOrBlankNode = match r.below(5) {
            0 => r.pick(&blanks).into(),
            1 => r.pick(&builtins).into(),
            _ => r.pick(&names).into(),
        };
        let (predicate, object): (NamedNode, Term) = match r.below(6) {
            0 | 1 => (rdf("type"), r.pick(&types).into()),
            2 | 3 => (r.pick(&schema), r.pick(&objects)),
            4 => (r.pick(&properties), r.pick(&objects)),
            _ => (owl("sameAs"), r.pick(&names).into()),
        };
        Quad::new(subject, predicate, object, r.pick(&graphs))
    };
    let sparql = |q: &Quad| match &q.graph_name {
        GraphName::DefaultGraph => format!("{} {} {} . ", q.subject, q.predicate, q.object),
        g => format!(
            "GRAPH {g} {{ {} {} {} . }} ",
            q.subject, q.predicate, q.object
        ),
    };
    let fuzz = nrese_seed::seed().unwrap_or(0);
    let mut r = Draw(fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x6d61_726b);
    let (mut wrong, mut refused, mut keeping) = (Vec::new(), 0, 0);
    // By the indexes: a reason, none, the ontology's to decide; by the whole ontology: an
    // annotation reason, a part left out, a punning one.
    let (mut by_indexes, mut found) = ([0usize; 3], [0usize; 3]);
    // Past what the whole ontology left out: an annotation reason, a punning one.
    let mut past_found = [0usize; 2];
    for case in 0..CASES {
        let compact = r.below(2) == 0;
        let config = crate::StoreConfig {
            equality_by_representatives: compact,
            equality_compact: compact,
            ..crate::StoreConfig::in_memory()
        };
        let store = Arc::new(StoreService::new(config).unwrap());
        let pipeline = crate::MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                ReasoningMode::Owl2Dl,
            ))),
        );
        let data: String = (0..4 + r.below(14))
            .map(|_| sparql(&statement(&mut r)))
            .collect();
        let insert = SparqlUpdateRequest::new(format!("INSERT DATA {{ {data} }}"));
        let committed = pipeline.apply(
            MutationCommand::Update(insert),
            &Requester::all(),
            &MutationTicket::new(),
        );
        if committed.is_err() {
            refused += 1;
            continue;
        }
        let snapshot = store.engine().snapshot();
        let mut tx = store
            .engine()
            .speculative(Arc::new(nrese_exec::Budget::unlimited()));
        let added: Vec<String> = (0..r.below(5))
            .map(|_| {
                let quad = statement(&mut r);
                tx.try_insert(quad.as_ref()).unwrap();
                quad.to_string()
            })
            .collect();
        let asserted: Vec<_> = snapshot
            .quads_for_pattern_in(ReadModel::Asserted, &nrese_engine::QuadPattern::all())
            .collect();
        let removed: Vec<String> = (0..r.below(3))
            .filter(|_| !asserted.is_empty())
            .map(|_| {
                let quad = asserted[r.below(asserted.len())];
                tx.try_remove_encoded(quad).unwrap();
                format!("{:?}", snapshot.decode_quad(quad))
            })
            .collect();
        let pending = tx.pending_snapshot().unwrap();
        let keeps_record = crate::dl::bounds::transaction_keeps_record(&tx);
        keeping += usize::from(keeps_record);
        PendingAnswers::keep_changes(&pending, &tx, &nrese_exec::Envelope::unlimited());
        let at = Revision::Pending {
            base: &snapshot,
            snapshot: &pending,
            deletes: true,
            cancel: &CancellationToken::new(),
            facts: None,
            memory: None,
        };
        let reads = [
            ("committed", Revision::Committed(&snapshot), &snapshot),
            ("pending", at, &pending),
        ];
        // What the commit recorded left out; a committed read checks it against the whole.
        let record = store
            .dl()
            .status()
            .filter(|s| s.revision == snapshot.revision())
            .and_then(|s| s.left_out);
        for (of, at, read) in reads {
            let Ok(whole) = read_ontology(&store, read, &|| false) else {
                refused += 1;
                continue;
            };
            let full = by_ontology(read, whole.value());
            let left = full.as_ref().is_some_and(|f| f.contains("were left out"));
            let expected = match (of, &record) {
                // Pending: the base's record, where it has one.
                ("pending", Some(Some(why))) => Some(why.clone()),
                ("committed", Some(_)) => full.clone(),
                // The limit: a part left out that no record tells (a revision the store
                // didn't check) comes after the indexes' decision. A pending read takes a
                // clean record from its base only where its changes keep it: the mark is then
                // still the whole pending ontology's.
                _ if left => match by_index(read) {
                    Some(Some(why)) => Some(why),
                    _ => full.clone(),
                },
                _ => full.clone(),
            };
            let mark = reads_differently(&store, at);
            by_indexes[match by_index(read) {
                Some(Some(_)) => 0,
                Some(None) => 1,
                None => 2,
            }] += 1;
            // The indexes decide annotation-property axioms and punning, which the whole
            // ontology tells after what it left out and what the rules read otherwise (a name
            // of two kinds, a structure no axiom uses): the indexes never see those, and
            // decide only beside a record that tells them.
            let mut kept = nrese_owl::Ontology::clone(whole.value());
            kept.diagnostics
                .retain(|d| !d.leaves_out() && !d.reads_otherwise());
            let past = by_ontology(read, &kept);
            if let Some(reason) = &past {
                past_found[usize::from(!reason.contains("annotation-property axioms"))] += 1;
            }
            if let Some(decided) = by_index(read)
                && decided != past
            {
                wrong.push(format!(
                    "case {case} ({of}, compact equality {compact}): the indexes {decided:?}, \
                     the whole ontology past what it left out {past:?}\n  committed: {data}\n  \
                     pending: + {added:?} - {removed:?}"
                ));
            }
            if let Some(reason) = &full {
                found[if reason.contains("annotation-property axioms") {
                    0
                } else if left {
                    1
                } else {
                    2
                }] += 1;
            }
            if first_named(&mark) != first_named(&expected) {
                wrong.push(format!(
                    "case {case} ({of}, compact equality {compact}): the mark {mark:?}, \
                     expected {expected:?}, the whole ontology {full:?}\n  committed: \
                     {data}\n  pending: + {added:?} - {removed:?}"
                ));
            }
        }
    }
    eprintln!(
        "NRESE_FUZZ_SEED={fuzz}: {CASES} stores, {refused} refused, {keeping} transactions that \
         keep their base's record; by the indexes: {} reasons, {} none, {} to the ontology; by \
         the whole ontology: {} annotation, {} left-out and {} punning reasons; past what it \
         left out: {} annotation and {} punning",
        by_indexes[0],
        by_indexes[1],
        by_indexes[2],
        found[0],
        found[1],
        found[2],
        past_found[0],
        past_found[1]
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(
        refused * 4 < CASES,
        "{refused} of {CASES} stores or reads refused"
    );
}

/// Spec (a pending read takes its base's record of what the reader left out only where its
/// changes keep it, `bounds::keeps_record`): on random stores off the
/// rules route over a small vocabulary (declared classes, an object property with a domain, a
/// data property, an undeclared property with a range), and random transactions of
/// statements about its individuals that may add or delete (a class membership, a name of the
/// vocabulary as an individual, a property's value of either kind, an equality), the mark a
/// pending read is told is the mark it is told where it takes no record and reads its own
/// ontology. Each store also has `:a :p :b`, sometimes with a reification of it, and besides a
/// random transaction three fixed ones: one adding `:c a :A`, one deleting `:a :p :b`, one
/// adding `:b owl:sameAs :c`; the first store has nothing random, so each seed has a record
/// taken over by an insert and by a delete (an equality is no plain change). `NRESE_FUZZ_SEED`
/// (default 0) varies them; each run prints, per kind of transaction, how many kept the record
/// and how many of those the base's clean record answered, and how many deletions a
/// reification kept from it.
#[test]
fn seeded_a_kept_record_marks_a_pending_read_as_its_own_ontology_does() {
    use crate::{MutationCommand, MutationTicket, Requester, SparqlUpdateRequest};
    use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    const CASES: usize = 40;
    let ex = |local: &str| NamedNode::new_unchecked(format!("urn:test:{local}"));
    let schema = ":A a owl:Class . :B a owl:Class . :p a owl:ObjectProperty ; rdfs:domain :A . \
                  :d a owl:DatatypeProperty . :q rdfs:range :B . ";
    let individuals: Vec<NamedNode> = ["a", "b", "c", "tib"].map(ex).into();
    // Classes, and names of the vocabulary as an individual's class or its equal.
    let types: Vec<NamedNode> = ["A", "B", "Pet", "Dog", "p"].map(ex).into();
    let properties: Vec<NamedNode> = ["p", "d", "q", "owner"].map(ex).into();
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    // `equal`: whether an equality may be drawn (the base has none: U1 then has no classes).
    let statement = |r: &mut Draw, equal: bool| {
        let s = r.pick(&individuals);
        let (p, o): (NamedNode, Term) = match r.below(if equal { 5 } else { 4 }) {
            0 => (rdf_type.clone(), r.pick(&types).into()),
            1 => (r.pick(&properties), r.pick(&individuals).into()),
            2 => (r.pick(&properties), Literal::new_simple_literal("v").into()),
            3 => (r.pick(&properties), r.pick(&types).into()),
            _ => (same_as.clone(), r.pick(&individuals).into()),
        };
        Quad::new(s, p, o, GraphName::DefaultGraph)
    };
    let fuzz = nrese_seed::seed().unwrap_or(0);
    let mut r = Draw(fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x6b65_6570);
    // `:a :p :b`, which every store has and the fixed deletion removes, and its reification.
    let anchor = Quad::new(ex("a"), ex("p"), ex("b"), GraphName::DefaultGraph);
    let reification = "[ a owl:Axiom ; owl:annotatedSource :a ; owl:annotatedProperty :p ; \
                       owl:annotatedTarget :b ; rdfs:comment \"r\" ] . ";
    let member = Quad::new(ex("c"), rdf_type.clone(), ex("A"), GraphName::DefaultGraph);
    let equal = Quad::new(ex("b"), same_as.clone(), ex("c"), GraphName::DefaultGraph);
    const KINDS: [&str; 4] = ["random", "insert", "delete", "same-as"];
    let (mut wrong, mut refused, mut reified_kept_out) = (Vec::new(), 0, 0);
    // Per kind of transaction: how many kept the record, how many the clean record answered.
    let (mut keeping, mut answered) = ([0usize; 4], [0usize; 4]);
    for case in 0..CASES {
        let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
        let pipeline = crate::MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                ReasoningMode::Owl2Dl,
            ))),
        );
        let random = if case == 0 { 0 } else { 2 + r.below(6) };
        let reified = case > 0 && r.below(3) == 0;
        let mut data: String = (0..random)
            .map(|_| {
                let q = statement(&mut r, false);
                format!("{} {} {} . ", q.subject, q.predicate, q.object)
            })
            .collect();
        data += ":a :p :b . ";
        if reified {
            data += reification;
        }
        let insert = format!("{MARK_PREFIXES}INSERT DATA {{ {OFF_ROUTE}{schema}{data} }}");
        let committed = pipeline.apply(
            MutationCommand::Update(SparqlUpdateRequest::new(insert)),
            &Requester::all(),
            &MutationTicket::new(),
        );
        if committed.is_err() {
            refused += 1;
            continue;
        }
        let snapshot = store.engine().snapshot();
        let record = (store.dl().status())
            .filter(|s| s.revision == snapshot.revision())
            .and_then(|s| s.left_out);
        for (kind, name) in KINDS.iter().enumerate() {
            let mut tx = store
                .engine()
                .speculative(Arc::new(nrese_exec::Budget::unlimited()));
            let (mut added, mut removed) = (Vec::new(), Vec::new());
            match kind {
                0 => {
                    for _ in 0..1 + r.below(3) {
                        let quad = statement(&mut r, true);
                        tx.try_insert(quad.as_ref()).unwrap();
                        added.push(quad.to_string());
                    }
                    let asserted: Vec<_> = snapshot
                        .quads_for_pattern_in(
                            ReadModel::Asserted,
                            &nrese_engine::QuadPattern::all(),
                        )
                        .collect();
                    for _ in 0..r.below(2) {
                        let quad = asserted[r.below(asserted.len())];
                        tx.try_remove_encoded(quad).unwrap();
                        removed.push(format!("{:?}", snapshot.decode_quad(quad)));
                    }
                }
                1 => {
                    tx.try_insert(member.as_ref()).unwrap();
                    added.push(member.to_string());
                }
                2 => {
                    tx.remove(anchor.as_ref()).unwrap();
                    removed.push(anchor.to_string());
                }
                _ => {
                    tx.try_insert(equal.as_ref()).unwrap();
                    added.push(equal.to_string());
                }
            }
            let pending = tx.pending_snapshot().unwrap();
            let keeps_record = crate::dl::bounds::transaction_keeps_record(&tx);
            PendingAnswers::keep_changes(&pending, &tx, &nrese_exec::Envelope::unlimited());
            let at = Revision::Pending {
                base: &snapshot,
                snapshot: &pending,
                deletes: !removed.is_empty(),
                cancel: &CancellationToken::new(),
                facts: None,
                memory: None,
            };
            let told = reads_differently(&store, at);
            let own = super::pending_reading_tests::alone(|| reads_differently(&store, at));
            keeping[kind] += usize::from(keeps_record);
            // The base's clean record and the indexes decided it, without the ontology.
            let by_record =
                keeps_record && record == Some(None) && by_index(&pending) == Some(None);
            answered[kind] += usize::from(by_record);
            reified_kept_out += usize::from(kind == 2 && reified && !keeps_record);
            if told != own {
                wrong.push(format!(
                    "case {case}, {name}: told {told:?}, its own ontology {own:?}\n  \
                     committed: {data}\n  pending: + {added:?} - {removed:?}"
                ));
            }
        }
    }
    eprintln!(
        "NRESE_FUZZ_SEED={fuzz}: {CASES} stores, {refused} refused; kept the record (random, \
         insert, delete, same-as): {keeping:?}; answered clean by it: {answered:?}; deletions \
         of a reified triple that took no record: {reified_kept_out}"
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(refused * 4 < CASES, "{refused} of {CASES} stores refused");
    assert!(
        answered[1] > 0 && answered[2] > 0,
        "no insert or no delete took its base's clean record: {answered:?}"
    );
}

/// A question naming an individual the data doesn't name is decided only where the
/// ontology has no key. Where the ontology can't be read within its budget (nothing cached
/// for the revision and the bounds' memory spent, between the decision and the status), it
/// isn't known whether it has one, so the answer is `sound-only`; it is still given, evaluated
/// afresh with the memory back (the cached one was `complete`'s). On the rules route, whose
/// status reads no ontology otherwise. The control: the same read with the memory free, over
/// an ontology without keys, is decided.
#[test]
fn a_question_naming_an_individual_the_data_doesnt_is_not_complete_when_the_ontology_isnt_read() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(
        StoreService::new(crate::StoreConfig {
            total_query_memory_bytes: 64 << 20,
            ..crate::StoreConfig::in_memory()
        })
        .unwrap(),
    );
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    commit(
        &pipeline,
        "INSERT DATA { :A a owl:Class . :a a :A . :r a owl:ObjectProperty . :a :r :x . }",
    );
    assert_eq!(store.dl_bounds().last, "rules", "the rules route");
    let prepared = store
        .prepare_query(&crate::SparqlQueryRequest::all(format!(
            "{MARK_PREFIXES}ASK {{ :b a :A }}"
        )))
        .unwrap();
    // The run's answer and status. The status is told before the answers are evaluated, and
    // `told` runs then: a status other than the cached answer's evaluates them afresh, so
    // the memory the hook spent is given back there.
    let run = |told: &dyn Fn()| {
        let (mut status, mut out) = (None, Vec::new());
        store
            .run_query_reporting(&prepared, &CancellationToken::new(), &mut out, |s, _| {
                status = s;
                told();
                None
            })
            .unwrap();
        (String::from_utf8(out).unwrap(), status.expect("a status"))
    };
    let (answer, free) = run(&|| {});
    assert!(
        free.complete && answer.contains("false"),
        "the control: {answer} {free:?}"
    );
    let kept = Arc::clone(store.dl().bounds.kept());
    let spent = std::rc::Rc::new(std::cell::Cell::new(0));
    let (cache, budget, held) = (
        Arc::clone(&store),
        Arc::clone(&kept),
        std::rc::Rc::clone(&spent),
    );
    crate::service::hooks::AFTER_DECIDED.set(Some(Box::new(move || {
        drop(cache.dl().query_ontology.0.lock().unwrap().take());
        let rest = budget.remaining();
        budget.charge(rest).unwrap();
        held.set(rest);
    })));
    let given = std::cell::Cell::new(0);
    let (answer, refused) = run(&|| {
        given.set(spent.take());
        kept.release(given.get());
    });
    assert!(given.get() > 0, "the hook spent the bounds' memory");
    assert!(
        refused.sound && !refused.complete,
        "with the ontology unread: {refused:?}"
    );
    assert!(
        answer.contains("false"),
        "the answer, evaluated afresh: {answer}"
    );
}

/// The unions store of `tests/it/dl/model_labels.rs` with `n` individuals, the `k`-th with
/// the value `v(k mod 4)`, a candidate limit of 4, and the model's refutations on or off.
fn unions_store(model_labels: bool, n: usize) -> Arc<StoreService> {
    padded_unions_store(model_labels, n, 0)
}

/// [`unions_store`], the names of the individuals with `v2` and `v3` (the gap of `?x a :U0`)
/// longer by `pad` bytes.
fn padded_unions_store(model_labels: bool, n: usize, pad: usize) -> Arc<StoreService> {
    let dl = crate::DlConfig {
        max_candidates: Some(4),
        model_labels,
        ..crate::DlConfig::default()
    };
    unions_store_with(dl, n, pad)
}

/// [`padded_unions_store`] under the DL settings `dl`.
fn unions_store_with(dl: crate::DlConfig, n: usize, pad: usize) -> Arc<StoreService> {
    let mut data = String::new();
    for k in 0..n {
        let pad = "x".repeat(if k % 4 < 2 { 0 } else { pad });
        data.push_str(&format!(":i{k}{pad} :val :v{} .\n", k % 4));
    }
    unions_store_of(dl, &data)
}

/// The unions of `tests/it/dl/model_labels_unions.ttl` with the individuals `data` states,
/// committed in that order, under the DL settings `dl`.
fn unions_store_of(dl: crate::DlConfig, data: &str) -> Arc<StoreService> {
    let data = format!(
        "{}{data}",
        include_str!("../../tests/it/dl/model_labels_unions.ttl")
    );
    let config = crate::StoreConfig {
        dl,
        ..crate::StoreConfig::in_memory()
    };
    lower_true_store_with(config, &data)
}

/// A read's answers' bytes and its status with what decided it.
type Read = (Vec<u8>, Option<(crate::Claim, crate::dl::DlDetail)>);

/// `SELECT ?x { ?x a :U0 }` over `store` within `memory` bytes.
fn unions_read(store: &StoreService, memory: Option<usize>) -> crate::StoreResult<Read> {
    unions_read_of(store, "?x a <urn:test:U0>", memory)
}

/// `SELECT ?x { pattern }` over `store` within `memory` bytes.
fn unions_read_of(
    store: &StoreService,
    pattern: &str,
    memory: Option<usize>,
) -> crate::StoreResult<Read> {
    let mut request = crate::SparqlQueryRequest::all(format!("SELECT ?x {{ {pattern} }}"));
    request.memory_limit = memory;
    let prepared = store.prepare_query(&request)?;
    let mut out = Vec::new();
    let status = store.run_query_dl(&prepared, &CancellationToken::new(), &mut out)?;
    Ok((out, status))
}

/// Limit comparisons use a freshly committed store for each read.
fn first_reads<T>(
    store: impl Fn(T) -> Arc<StoreService>,
    pattern: &'static str,
) -> impl Fn(T, usize) -> crate::StoreResult<Read> {
    move |input, limit| unions_read_of(&store(input), pattern, Some(limit))
}

const LIMIT_STEP: usize = 256;
const BAND_POINTS: usize = 64;

fn least_limit(
    mut low: usize,
    mut high: usize,
    precision: usize,
    reached: impl Fn(usize) -> bool,
) -> usize {
    while high - low > precision {
        let middle = low + (high - low) / 2;
        if reached(middle) {
            high = middle;
        } else {
            low = middle;
        }
    }
    high
}

fn limit_band(first: usize) -> impl Iterator<Item = usize> {
    (0..BAND_POINTS).map(move |i| first + i * LIMIT_STEP)
}

fn geometric_limits(low: usize, high: usize, divisor: usize) -> impl Iterator<Item = usize> {
    std::iter::successors(Some(low), move |limit| Some(limit + limit / divisor))
        .take_while(move |&limit| limit <= high)
}

/// Keep a band above the least answering limit, and centre bands on any other switches.
/// The full form keeps its original band and geometric probes in their original order.
fn sweep_limits<const N: usize>(
    low: usize,
    least: usize,
    top: usize,
    divisor: usize,
    switches: impl FnOnce() -> [usize; N],
) -> Vec<usize> {
    if nightly() {
        return limit_band(least)
            .chain(geometric_limits(low, top, divisor))
            .collect();
    }
    focused_limits(low, least, switches())
}

fn focused_limits(
    low: usize,
    least: usize,
    switches: impl IntoIterator<Item = usize>,
) -> Vec<usize> {
    let bands = switches.into_iter().flat_map(|switch| {
        let first = switch.saturating_sub(BAND_POINTS / 2 * LIMIT_STEP).max(low);
        limit_band(first).chain([switch])
    });
    let mut limits: Vec<_> = limit_band(least).chain(bands).collect();
    limits.sort_unstable();
    limits.dedup();
    limits
}

fn detail_limit(
    low: usize,
    top: usize,
    precision: usize,
    first: impl Fn(usize) -> crate::StoreResult<Read>,
    reached: impl Fn(&crate::dl::DlDetail) -> bool,
) -> usize {
    least_limit(low, top, precision, |limit| {
        first(limit).is_ok_and(|(_, status)| status.is_some_and(|(_, detail)| reached(&detail)))
    })
}

/// Count the limits answered and refused with labels off. At each answered limit, require
/// an answer with labels on, then inspect the detail if the answer carries it.
fn compare_first_reads(
    first: &impl Fn(bool, usize) -> crate::StoreResult<Read>,
    limits: impl IntoIterator<Item = usize>,
    mut inspect: impl FnMut(usize, &crate::dl::DlDetail),
) -> (usize, usize) {
    let (mut answered, mut refused) = (0, 0);
    for limit in limits {
        if first(false, limit).is_err() {
            refused += 1;
            continue;
        }
        answered += 1;
        let (_, status) = first(true, limit)
            .unwrap_or_else(|error| panic!("{limit} bytes: off answered, on {error:?}"));
        if let Some((_, detail)) = status {
            inspect(limit, &detail);
        }
    }
    (answered, refused)
}

/// Spec: a setting turns the model's refutations on, off by default, and off a read is decided
/// by each candidate's own test as before: over the 24 individuals with a candidate limit of 4,
/// the 4 admitted refuted, 8 unresolved, the read not `complete`, none refuted by labels. On,
/// the model refutes all 12 (*Direct Semantics* §2.5: one model with the candidate outside the
/// class), the read is `complete`, and its rows are the same 12.
#[test]
fn without_model_labels_a_read_is_decided_by_its_tests_alone() {
    let default = crate::DlConfig::default().model_labels;
    assert!(!default, "off by default");
    let (off, on) = (unions_store(default, 24), unions_store(true, 24));
    let (off_rows, off_status) = unions_read(&off, None).unwrap();
    let (on_rows, on_status) = unions_read(&on, None).unwrap();
    let ((off_status, off_detail), (on_status, on_detail)) =
        (off_status.unwrap(), on_status.unwrap());
    println!("off {off_status:?} {off_detail:?}; on {on_status:?} {on_detail:?}");
    let bounds = |s: &crate::Claim| s.bounds.map(|b| (b.lower, b.upper, b.unresolved));
    assert_eq!(bounds(&off_status), Some((12, 24, 8)));
    assert_eq!(
        (
            off_detail.proved,
            off_detail.refuted,
            off_detail.refuted_by_labels
        ),
        (0, 4, 0)
    );
    assert!(!off_status.complete);
    assert_eq!(off_rows, on_rows, "the same rows");
    assert_eq!(bounds(&on_status), Some((12, 24, 0)));
    assert_eq!(
        (
            on_detail.proved,
            on_detail.refuted,
            on_detail.refuted_by_labels
        ),
        (0, 12, 12)
    );
    assert!(on_status.complete, "{:?}", on_status.reasons);
}

/// Spec: the model's refutations need the whole gap selected, but never fail a read: under
/// each request memory limit from 16 KiB to 64 MiB (steps of a tenth), over 400 individuals,
/// a read answered with the refutations off is answered with them on. And the fallback is
/// reached: at the least limit the read is answered under with them off (found to 256 bytes),
/// or within 16 KiB above it, the whole gap (400 rows) has no room beside what the capped
/// selection needs, and the read with them on says so (`capped-gap`) and is answered. Every
/// read, on both sides, is the first of a store just committed: a store's first read holds
/// more than its later ones, so only first reads compare like with like.
/// The sweep and the fallback band are unchanged by `NRESE_CHECK_TIER`.
#[test]
fn a_read_answered_without_model_labels_is_answered_with_them_under_every_memory_limit() {
    let first = first_reads(|labels| unions_store(labels, 400), "?x a <urn:test:U0>");
    let (low, top) = (16 << 10, 64 << 20);
    let (answered, failed) = compare_first_reads(&first, geometric_limits(low, top, 10), |_, _| {});
    println!("off answered under {answered} limits and failed under {failed}");
    assert!(
        answered > 0 && failed > 0,
        "the limits cross the read's need"
    );
    let high = least_limit(low, top, LIMIT_STEP, |limit| first(false, limit).is_ok());
    let capped = |limit: usize| match first(true, limit) {
        Ok((_, Some((_, detail)))) => detail.paths.contains(&"capped-gap"),
        _ => false,
    };
    let fallback = limit_band(high).find(|&limit| capped(limit));
    println!("off answered from {high} bytes; on fell back to the capped gap at {fallback:?}");
    assert!(
        fallback.is_some(),
        "no fallback within 16 KiB of {high} bytes"
    );
}

/// Spec: where the whole gap's selection fits but the labels' own run has no room, the read
/// with them on refutes none by labels, and it needs no more than the read with them off. With
/// the gap's 200 candidates named by 8000-byte IRIs, the decoded rows of a batch, not the
/// selection's fixed size per term, set a read's need. Under each request memory limit from
/// 16 KiB to 4 MiB (steps of a fiftieth), and in steps of 256 bytes over the 16 KiB from the
/// least limit the read is answered under with them off (found to 256 bytes), every read the
/// first of a store just committed, a read answered with the refutations off is answered with
/// them on. And the case is reached: under some limit the read with them on selects the whole
/// gap (no `capped-gap`), refutes none by labels, and is answered; and under the largest limit
/// the same store's read refutes all 200 by labels, so no room is why none were.
/// By default, probe the least-answering, whole-gap and labels-with-room bands and the top
/// limit. `NRESE_CHECK_TIER=nightly` uses the original geometric sweep and least-answering band.
#[test]
fn a_read_whose_labels_have_no_room_needs_no_more_memory_than_without_them() {
    let first = first_reads(
        |labels| padded_unions_store(labels, 400, 8000),
        "?x a <urn:test:U0>",
    );
    let (low, top) = (16 << 10, 4 << 20);
    let high = least_limit(low, top, LIMIT_STEP, |limit| first(false, limit).is_ok());
    let on = |limit| first(true, limit);
    let limits = sweep_limits(low, high, top, 50, || {
        [
            detail_limit(low, top, LIMIT_STEP, on, |d| {
                !d.paths.contains(&"capped-gap")
            }),
            detail_limit(low, top, LIMIT_STEP, on, |d| d.refuted_by_labels == 200),
        ]
    });
    let largest = if nightly() {
        *limits.iter().max().unwrap()
    } else {
        top
    };
    let mut reached = Vec::new();
    compare_first_reads(&first, limits, |limit, detail| {
        if !detail.paths.contains(&"capped-gap") && detail.refuted_by_labels == 0 {
            reached.push(limit);
        }
    });
    println!(
        "off answered from {high} bytes; the whole gap selected, none refuted by labels, answered under {reached:?}"
    );
    assert!(!reached.is_empty(), "no limit reaches the case");
    let (_, status) = first(true, largest).unwrap();
    let detail = status.expect("a status").1;
    println!("under {largest} bytes: {detail:?}");
    assert_eq!(detail.refuted_by_labels, 200, "with room, all 200");
}

/// Spec: the labels' quarter is taken from what the read has left, never from a fresh clock: a
/// read whose deadline has passed when it begins gives them no time, so no model is run. With
/// `dl.timeout` an hour (a fresh quarter: 15 minutes) and a deadline passed before the read,
/// over the 24 individuals with a candidate limit of 4: the read with the labels on is decided
/// exactly as with them off, by its tests alone, which the deadline leaves undecided: none
/// proved or refuted, none by labels, 12 unresolved, not `complete`, the same status and
/// detail. And the labels are live: the same read under the hour refutes all 12 by labels.
/// Nothing waits; no time is measured.
// By reading only: the labels' deadline is fixed before `gap::select`, and `run.deadline` is set.
#[test]
fn a_read_whose_deadline_has_passed_gives_the_labels_no_time() {
    let read = |model_labels: bool, deadline: Deadline| {
        let dl = crate::DlConfig {
            max_candidates: Some(4),
            model_labels,
            timeout: Some(std::time::Duration::from_secs(3600)),
            ..crate::DlConfig::default()
        };
        let store = unions_store_with(dl, 24, 0);
        let request = crate::SparqlQueryRequest::all("SELECT ?x { ?x a <urn:test:U0> }");
        let prepared = PreparedQuery::parse(&request).unwrap();
        let outcome = decide_answers(
            &store,
            &prepared,
            &analyse(prepared.query()),
            &crate::dl::bounds::view(&store),
            (&CancellationToken::new(), deadline),
            &nrese_exec::Envelope::unlimited(),
            DlAnswers::default(),
        )
        .unwrap();
        let (Outcome::Stream((status, _), _, detail) | Outcome::Answers(_, (status, _), detail)) =
            outcome;
        println!("labels {model_labels}: {status:?} {detail:?}");
        (status, detail)
    };
    let passed = Deadline::at(std::time::Instant::now());
    let (off, off_detail) = read(false, passed);
    let bounds = off.bounds.map(|b| (b.lower, b.upper, b.unresolved));
    assert_eq!(bounds, Some((12, 24, 12)));
    let counts = |d: &crate::dl::DlDetail| (d.proved, d.refuted, d.refuted_by_labels);
    assert_eq!((counts(&off_detail), off.complete), ((0, 0, 0), false));
    let (on, on_detail) = read(true, passed);
    assert_eq!(
        format!("{on:?} {on_detail:?}"),
        format!("{off:?} {off_detail:?}"),
        "status and detail as with them off"
    );
    let hour = Deadline::after(Some(std::time::Duration::from_secs(3600)));
    assert_eq!(counts(&read(true, hour).1).2, 12, "under the hour, all 12");
}

/// The unions' store of 24 individuals with a candidate limit of 4 and no `dl.timeout`, its
/// view built.
fn capped_unions_store() -> Arc<StoreService> {
    let dl = crate::DlConfig {
        max_candidates: Some(4),
        timeout: None,
        ..crate::DlConfig::default()
    };
    let store = unions_store_with(dl, 24, 0);
    let _ = crate::dl::bounds::view(&store);
    store
}

/// `SELECT ?x { ?x a :U0 }` with the request's `deadline`.
fn request_until(deadline: Option<std::time::Instant>) -> crate::SparqlQueryRequest {
    let mut request = crate::SparqlQueryRequest::all("SELECT ?x { ?x a <urn:test:U0> }");
    request.deadline = deadline;
    request
}

/// Spec: at the request's deadline a read is told incomplete with the rows it has, never an
/// error. Over [`capped_unions_store`], a read whose request's deadline has passed returns
/// the rows the read with no deadline returns (L's), decides none of its candidates (none
/// refuted, 12 unresolved) and is not `complete`; with no deadline, 4 are refuted. Nothing
/// waits; no time is measured.
#[test]
fn a_read_past_its_requests_deadline_is_told_incomplete_with_its_rows() {
    let store = capped_unions_store();
    let read = |deadline| {
        let prepared = store.prepare_query(&request_until(deadline)).unwrap();
        let mut out = Vec::new();
        let status = store.run_query_dl(&prepared, &CancellationToken::new(), &mut out);
        let status = status.expect("an answer, not an error");
        (out, status.expect("a DL status"))
    };
    let (rows, (status, detail)) = read(Some(std::time::Instant::now()));
    let (free_rows, (free, free_detail)) = read(None);
    println!("passed {status:?} {detail:?}; no deadline {free:?} {free_detail:?}");
    let bounds = |s: &crate::Claim| s.bounds.map(|b| (b.lower, b.upper, b.unresolved));
    let counts = |d: &crate::dl::DlDetail| (d.proved, d.refuted);
    assert_eq!(
        (bounds(&status), counts(&detail), status.complete),
        (Some((12, 24, 12)), (0, 0), false)
    );
    assert_eq!(
        (bounds(&free), counts(&free_detail)),
        (Some((12, 24, 8)), (0, 4)),
        "with no deadline"
    );
    assert_eq!(rows, free_rows, "the rows in hand");
}

/// Spec (reasoning semantics, the DL budget: the deadline stops only work that hasn't
/// finished): past the deadline the exact services keep the candidates they decided and
/// leave the others unresolved, so the read isn't complete.
///
/// - Input: over the unions store, `?x a :U0` with three candidates: `owl:Class`, a reserved
///   IRI where an individual goes, refuted without a test; then `:i2` and `:i3`. A 2 s
///   deadline, and the read paused 4 s once it has read the first candidate.
/// - Expected: the first refuted, the other two unresolved, and a reason given.
#[test]
fn candidates_decided_before_the_deadline_keep_their_answers() {
    use nrese_rdf::NamedNode;
    let store = unions_store_with(crate::DlConfig::default(), 8, 0);
    let request = crate::SparqlQueryRequest::all("SELECT ?x { ?x a <urn:test:U0> }");
    let analysis = analyse(PreparedQuery::parse(&request).unwrap().query());
    let variables = analysis.shape.as_ref().unwrap().projected.clone();
    let iri = |s: &str| -> Option<Term> { Some(NamedNode::new_unchecked(s).into()) };
    let rows = vec![
        vec![iri("http://www.w3.org/2002/07/owl#Class")],
        vec![iri("urn:test:i2")],
        vec![iri("urn:test:i3")],
    ];
    let timeout = std::time::Duration::from_secs(2);
    let deadline = Deadline::after(Some(timeout));
    super::exact::AFTER_ROW_READ.set(Some(Box::new(move || std::thread::sleep(timeout * 2))));
    let decided = super::exact::decide_until(
        &store,
        &store.engine().snapshot(),
        &analysis,
        &variables,
        &rows,
        &CancellationToken::new(),
        deadline,
        &nrese_exec::Envelope::unlimited(),
    );
    super::exact::AFTER_ROW_READ.set(None);
    let verdicts = &decided.verdicts;
    assert_eq!(verdicts[0], Entailed::No, "{verdicts:?}");
    assert!(
        verdicts[1..]
            .iter()
            .all(|v| matches!(v, Entailed::Unknown(_))),
        "{verdicts:?}"
    );
    assert!(decided.why.is_some(), "not complete");
}

/// Spec: the cancellation stays the operator's stop and an error, whether the request's
/// deadline has passed or not: a read cancelled once its answers are decided ends
/// `Cancelled`, never as an incomplete answer.
#[test]
fn an_operators_cancel_is_an_error_past_the_deadline_too() {
    let store = capped_unions_store();
    for deadline in [None, Some(std::time::Instant::now())] {
        let prepared = store.prepare_query(&request_until(deadline)).unwrap();
        let token = CancellationToken::new();
        let cancel = token.clone();
        crate::service::hooks::AFTER_DECIDED.set(Some(Box::new(move || cancel.cancel())));
        let outcome = answer(
            &store,
            Revision::Committed(&store.engine().snapshot()),
            &prepared,
            &token,
            &nrese_exec::Envelope::unlimited(),
            DlAnswers::default(),
            None,
        )
        .err();
        assert!(
            token.is_cancelled(),
            "{deadline:?}: the read was never cancelled"
        );
        assert!(
            matches!(
                outcome,
                Some(StoreError::SparqlEvaluation(
                    nrese_sparql::QueryEvaluationError::Cancelled
                ))
            ),
            "{deadline:?}: {outcome:?}"
        );
    }
}

/// Spec: where the labels refute the rows the capped read would admit first, the read with
/// them on admits no later row whose batch costs more, so it never needs more memory than the
/// read with them off. Under `?x a :U0 . ?x a :U1`, the candidate limit 4: eight individuals
/// each with `v0`, `v1` and `v2`, short-named and committed first, and six with `v3`, named by
/// IRIs longer by 64000 bytes and committed last (term-id order is the admission order). The
/// rows with `v0` and `v2` keep one class assertion, which the labels refute; the six with
/// `v3` keep both. Under each request memory limit from 16 KiB to 8 MiB (steps of a fiftieth),
/// and in steps of 256 bytes over the 16 KiB from the least limit the read is answered under
/// with them off, every read the first of a store just committed, a read answered with them off
/// is answered with them on. And the case is reached: under some limit the read with them on
/// refutes all 16 by labels and is answered.
/// By default, probe the least-answering and 16-refutation bands. `NRESE_CHECK_TIER=nightly` also sweeps.
#[test]
fn rows_the_labels_promote_past_the_capped_prefix_cost_no_more_memory() {
    let mut data = String::new();
    for k in 0..24 {
        data.push_str(&format!(":i{k} :val :v{} .\n", k % 3));
    }
    let pad = "x".repeat(64000);
    for k in 0..6 {
        data.push_str(&format!(":j{k}{pad} :val :v3 .\n"));
    }
    let store = |model_labels: bool| {
        let dl = crate::DlConfig {
            max_candidates: Some(4),
            model_labels,
            ..crate::DlConfig::default()
        };
        unions_store_of(dl, &data)
    };
    let first = first_reads(store, PROMOTED);
    let (low, top) = (16 << 10, 8 << 20);
    let high = least_limit(low, top, LIMIT_STEP, |limit| first(false, limit).is_ok());
    let on = |limit| first(true, limit);
    let limits = sweep_limits(low, high, top, 50, || {
        [detail_limit(low, top, LIMIT_STEP, on, |d| {
            d.refuted_by_labels == 16
        })]
    });
    let mut reached = Vec::new();
    compare_first_reads(&first, limits, |limit, detail| {
        if detail.refuted_by_labels == 16 {
            reached.push(limit);
        }
    });
    println!(
        "off answered from {high} bytes; all 16 refuted by labels, answered under {reached:?}"
    );
    assert!(!reached.is_empty(), "no limit reaches the case");
}

/// Spec: where the labels refute rows the capped read would admit and its batches would mix
/// with others, the read with them on puts the rows they leave in no batch that costs more than
/// the capped read's did. Under `?x a :U0 . ?x a :U1`, the default candidate limit: twice 32
/// short-named individuals with `v0`, which the labels refute, each followed by 32 with `v3`,
/// named by IRIs longer by 8000 bytes, committed in that order (term-id order is the admission
/// order). With them off each batch of 64 holds 32 of each; with them on the 64 long rows are
/// left. Under each request memory limit from 16 KiB to 4 MiB (steps of a tenth), and in
/// steps of 256 bytes over the 16 KiB from the least limit the read is answered under with them
/// off, every read the first of a store just committed, a read answered with them off is
/// answered with them on. And the case is reached: under some limit below the least one a read
/// of the 64 long rows alone (with them off: one batch) is answered under, the read with them on
/// refutes the 64 short rows by labels and is answered.
#[test]
fn rows_the_labels_leave_are_batched_no_costlier_than_the_capped_read() {
    let pad = "x".repeat(8000);
    let (mut data, mut long) = (String::new(), String::new());
    for g in 0..2 {
        for k in g * 32..(g + 1) * 32 {
            data.push_str(&format!(":a{k} :val :v0 .\n"));
        }
        for k in g * 32..(g + 1) * 32 {
            long.push_str(&format!(":b{k}{pad} :val :v3 .\n"));
            data.push_str(&format!(":b{k}{pad} :val :v3 .\n"));
        }
    }
    let first = |model_labels: bool, data: &str, limit: usize| {
        let dl = crate::DlConfig {
            model_labels,
            ..crate::DlConfig::default()
        };
        let store = unions_store_of(dl, data);
        unions_read_of(
            &store,
            "?x a <urn:test:U0> . ?x a <urn:test:U1>",
            Some(limit),
        )
    };
    let least = |data: &str| {
        let (mut low, mut high) = (16usize << 10, 4usize << 20);
        while high - low > 256 {
            let middle = low + (high - low) / 2;
            match first(false, data, middle) {
                Ok(_) => high = middle,
                Err(_) => low = middle,
            }
        }
        high
    };
    let (high, one_batch) = (least(&data), least(&long));
    let mut limits: Vec<usize> = (0..64).map(|k| high + k * 256).collect();
    let mut limit = 16usize << 10;
    while limit <= 4 << 20 {
        limits.push(limit);
        limit += limit / 10;
    }
    let mut reached = Vec::new();
    for limit in limits {
        if first(false, &data, limit).is_ok() {
            let with = first(true, &data, limit);
            assert!(
                with.is_ok(),
                "{limit} bytes: off answered, on {:?}",
                with.err()
            );
            if let Ok((_, Some((_, detail)))) = &with
                && detail.refuted_by_labels == 64
                && limit < one_batch
            {
                reached.push(limit);
            }
        }
    }
    println!(
        "off answered from {high} bytes, the 64 long rows alone from {one_batch}; all 64 short refuted by labels, answered under {reached:?}"
    );
    assert!(!reached.is_empty(), "no limit reaches the case");
}

/// The pattern of [`promoted_store`]'s and [`past_prefix_store`]'s reads.
const PROMOTED: &str = "?x a <urn:test:U0> . ?x a <urn:test:U1>";

/// The unions store under [`PROMOTED`], a candidate limit of 64 and the labels on or off, with
/// its gap in commit order (term-id order is the admission order): 60 short-named individuals
/// with `v0` (`:a{k}`, each keeping one class assertion, which the labels refute), 4 with `v3`
/// (`:b{k}`), then 100 with `v3` named a byte longer (`:c{k}x`). The capped read's first 64
/// rows are the `a`s and `b`s; the labels leave the 4 `b`s of them, then the `c`s, whose rows
/// cost more than the `a`s they follow. Each `v3` row's own test refutes it.
fn promoted_store(model_labels: bool) -> Arc<StoreService> {
    let mut data = String::new();
    for k in 0..60 {
        data.push_str(&format!(":a{k} :val :v0 .\n"));
    }
    for k in 0..4 {
        data.push_str(&format!(":b{k} :val :v3 .\n"));
    }
    for k in 0..100 {
        data.push_str(&format!(":c{k}x :val :v3 .\n"));
    }
    let dl = crate::DlConfig {
        max_candidates: Some(64),
        model_labels,
        ..crate::DlConfig::default()
    };
    unions_store_of(dl, &data)
}

/// [`promoted_store`]'s read with the labels on and no memory limit: what decided it, its status.
fn promoted_read() -> (crate::dl::DlDetail, crate::Claim) {
    let (_, status) = unions_read_of(&promoted_store(true), PROMOTED, None).unwrap();
    let (status, detail) = status.expect("a status");
    println!("{status:?} {detail:?}");
    (detail, status)
}

/// Spec: a read says the candidate limit stopped it only where that many candidates went to
/// their tests. In [`promoted_read`] the labels refute 60 of the capped read's first 64 rows,
/// and 104 candidates survive them: a reason names `dl.max_candidates` (64), and 64 of the
/// survivors were tested (here each refuted by its test, so refuted less refuted by labels).
#[test]
fn the_candidate_limit_is_named_only_where_that_many_were_tested() {
    let (detail, status) = promoted_read();
    assert_eq!(detail.refuted_by_labels, 60, "the 60 `a`s");
    let tested = detail.proved + detail.refuted - detail.refuted_by_labels;
    for reason in status.reasons.iter().map(|r| &r.text) {
        if reason.contains("dl.max_candidates reached") {
            assert_eq!(tested, 64, "{reason}, with {tested} tested");
        }
    }
    let named = |r: &String| r.contains("dl.max_candidates reached (64)");
    assert!(
        status.reasons.iter().map(|r| &r.text).any(named),
        "the limit named: {:?}",
        status.reasons
    );
}

/// Spec: the survivors of the labels past the capped read's first rows are tested, in batches
/// no costlier than its own, and fail no read: in [`promoted_read`] the labels leave 4 of the
/// capped read's first 64 rows, and 64 survivors are tested, those 4 and 60 past them. Under
/// each request memory limit from 16 KiB to 4 MiB (steps of a fiftieth), and in steps of 256
/// bytes over the 16 KiB from the least limit the read is answered under with the labels off
/// (found to 256 bytes), every read the first of a store just committed, a read answered with
/// the labels off is answered with them on. And the case is reached: under some compared limit
/// the labels refute the 60 `a`s.
/// By default, probe the least-answering limit and the switch where labels refute 60.
/// With `NRESE_CHECK_TIER=nightly` the geometric sweep covers the switch.
#[test]
fn survivors_past_the_capped_prefix_are_tested_and_fail_no_read() {
    let (detail, _) = promoted_read();
    let tested = detail.proved + detail.refuted - detail.refuted_by_labels;
    assert_eq!(tested, 64, "the 4 left of the first 64, and 60 past them");
    let first = first_reads(promoted_store, PROMOTED);
    let (low, top) = (16 << 10, 4 << 20);
    let high = least_limit(low, top, LIMIT_STEP, |limit| first(false, limit).is_ok());
    let on = |limit| first(true, limit);
    let limits = sweep_limits(low, high, top, 50, || {
        [detail_limit(low, top, LIMIT_STEP, on, |d| {
            d.refuted_by_labels == 60
        })]
    });
    let mut reached = false;
    let (answered, _) = compare_first_reads(&first, limits, |_, detail| {
        reached |= detail.refuted_by_labels == 60;
    });
    println!("off answered from {high} bytes, under {answered} limits; on under each");
    assert!(answered > 0, "off answers under some limit");
    assert!(
        reached,
        "no compared limit reaches the 60 label refutations"
    );
}

/// The unions store under [`PROMOTED`] with a candidate limit of 4 and the labels on, its gap
/// in commit order: 3 individuals with `v0` (`:a{k}`, refuted by the labels) and `:b0` with
/// `v3`, the capped read's first 4 rows, then `past` with `v3` past them (`:c{k}`). The `a`s
/// are named by IRIs longer by `pads.0` bytes, the `c`s by `pads.1`: with both 100000, the
/// `c`s' rows together cost no more than the first 4 rows' batch, but each more than `:b0`'s,
/// the one row the labels leave of them.
fn past_prefix_store(pads: (usize, usize), past: usize) -> Arc<StoreService> {
    let (pad, long) = ("x".repeat(pads.0), "x".repeat(pads.1));
    let mut data = String::new();
    for k in 0..3 {
        data.push_str(&format!(":a{k}{pad} :val :v0 .\n"));
    }
    data.push_str(":b0 :val :v3 .\n");
    for k in 0..past {
        data.push_str(&format!(":c{k}{long} :val :v3 .\n"));
    }
    let dl = crate::DlConfig {
        max_candidates: Some(4),
        model_labels: true,
        ..crate::DlConfig::default()
    };
    unions_store_of(dl, &data)
}

/// Spec: rows past the capped read's first ones never fail a read answered without them: a
/// batch of them the request has no room for ends the tests there, its rows left unresolved for
/// the request's memory. Over [`past_prefix_store`] with IRIs longer by 100000 bytes, without
/// `c`s and with 3 (their one batch costing more than any one row), under each request memory
/// limit from 64 KiB to 2 MiB (steps of a fiftieth), every read the first of a store just
/// committed: where the read without the `c`s is answered, the read with them is answered. And
/// the case is reached: some such read leaves the 3 `c`s unresolved, with the 3 `a`s refuted by
/// the labels and `:b0` by its test, and a reason naming the request's memory envelope.
/// By default, the reached band admits tenth steps. `NRESE_CHECK_TIER=nightly` keeps fiftieth steps.
#[test]
fn a_batch_past_the_capped_prefix_without_room_leaves_its_rows_unresolved() {
    use nrese_dl::limits::Limit;
    let read = first_reads(|past| past_prefix_store((100_000, 100_000), past), PROMOTED);
    let mut reached = Vec::new();
    let divisor = if nightly() { 50 } else { 10 };
    for limit in geometric_limits(64 << 10, 2 << 20, divisor) {
        if read(0, limit).is_err() {
            println!("{limit}: failed without the `c`s");
            continue;
        }
        let (status, detail) = match read(3, limit) {
            Ok((_, Some(status))) => status,
            other => panic!(
                "{limit} bytes: answered without the `c`s, with them {:?}",
                other.err()
            ),
        };
        let reasons: Vec<_> = status.reasons.iter().map(|r| r.text.as_str()).collect();
        let counts = (detail.refuted_by_labels, detail.refuted, detail.proved);
        let unresolved = &detail.unresolved;
        println!(
            "{limit}: {counts:?}, {} unresolved, {reasons:?}",
            unresolved.len()
        );
        if counts == (3, 4, 0)
            && unresolved.len() == 3
            && unresolved.iter().all(|r| r.contains("urn:test:c"))
            && reasons
                .iter()
                .any(|r| Limit::named_in(r) == Some(Limit::Envelope))
        {
            reached.push(limit);
        }
    }
    println!("the `c`s without room, the read answered, under {reached:?}");
    assert!(!reached.is_empty(), "no limit reaches the case");
}

/// Spec: a candidate past the capped read's first rows whose row alone costs more than its
/// costliest batch is in no batch: the tests end there, the read is answered, told incomplete,
/// and says why by name. Over [`past_prefix_store`] with short-named `a`s and one `c` named by
/// an IRI longer by 100000 bytes, with no memory limit: the 3 `a`s refuted by the labels,
/// `:b0` by its test, `:c0` unresolved, and the reason "the next candidate's row costs more
/// than" the batch's bytes.
#[test]
fn a_row_costlier_than_the_capped_batches_is_left_unresolved_and_named() {
    let store = past_prefix_store((0, 100_000), 1);
    let (_, status) = unions_read_of(&store, PROMOTED, None).unwrap();
    let (status, detail) = status.expect("a status");
    let reasons: Vec<_> = status.reasons.iter().map(|r| r.text.as_str()).collect();
    let counts = (detail.refuted_by_labels, detail.refuted, detail.proved);
    println!(
        "{counts:?}, {} unresolved, {reasons:?}",
        detail.unresolved.len()
    );
    assert_eq!(counts, (3, 4, 0), "the `a`s by labels, `:b0` by its test");
    assert!(detail.unresolved.len() == 1 && detail.unresolved[0].contains("urn:test:c0"));
    assert!(!status.complete, "told incomplete");
    let named = |r: &&str| r.contains("the next candidate's row costs more than");
    assert!(
        reasons.iter().any(named),
        "the reason by name, in {reasons:?}"
    );
}

/// Spec: where the tests past the capped read's first rows end, the read says why, beside what
/// an earlier batch said: a stop is named even where a batch before it was left unresolved for
/// a reason of its own. Over [`past_prefix_store`] with short-named `a`s and one `c` named by an
/// IRI longer by 100000 bytes, under each request memory limit from 4 KiB to 2 MiB (steps of a
/// fiftieth), every read the first of a store just committed: where the read is answered with
/// the 3 `a`s refuted by the labels and both `:b0` and `:c0` unresolved (`:b0`'s batch without
/// room for its run), its reasons name the request's memory envelope and "the next candidate's
/// row costs more than". And the case is reached.
/// By default, probe the first answer and both refutation switches.
/// With `NRESE_CHECK_TIER=nightly` the test uses the geometric sweep.
#[test]
fn a_stop_past_the_capped_rows_is_named_beside_an_earlier_reason() {
    let read = first_reads(|()| past_prefix_store((0, 100_000), 1), PROMOTED);
    let mut reached = Vec::new();
    let (low, top) = (4 << 10, 2 << 20);
    let limits = if nightly() {
        geometric_limits(low, top, 50).collect()
    } else {
        let read = |limit| read((), limit);
        let first = least_limit(low, top, LIMIT_STEP, |limit| read(limit).is_ok());
        // The interval between these switches may be narrower than a band step.
        let labels = detail_limit(low, top, 1, read, |d| d.refuted_by_labels == 3);
        let decided = detail_limit(low, top, 1, read, |d| d.refuted == 4);
        focused_limits(low, first, [labels, decided])
    };
    for limit in limits {
        if let Ok((_, Some((status, detail)))) = read((), limit) {
            let reasons: Vec<_> = status.reasons.iter().map(|r| r.text.as_str()).collect();
            let counts = (detail.refuted_by_labels, detail.refuted, detail.proved);
            println!(
                "{limit}: {counts:?}, {} unresolved, {reasons:?}",
                detail.unresolved.len()
            );
            if counts == (3, 3, 0) && detail.unresolved.len() == 2 {
                let both = |r: &&str| {
                    r.contains("budgets.query_memory")
                        && r.contains("the next candidate's row costs more than")
                };
                assert!(reasons.iter().any(both), "{limit} bytes: {reasons:?}");
                reached.push(limit);
            }
        }
    }
    println!("`:b0` unresolved, then `:c0` stopped, both named, under {reached:?}");
    assert!(!reached.is_empty(), "no limit reaches the case");
}

/// Four individuals `:m0`..`:m3`, each in `:C` and with `:p` to the literal `"v{k}"`, and the
/// rows of `?x :p ?l` (`?x`, `?l`) over them.
fn labels_store() -> (Arc<StoreService>, Vec<Vec<Option<Term>>>) {
    use nrese_rdf::{Literal, NamedNode};
    let mut data = String::new();
    let mut rows = Vec::new();
    for k in 0..4 {
        data.push_str(&format!(":m{k} a :C ; :p \"v{k}\" .\n"));
        rows.push(vec![
            Some(NamedNode::new_unchecked(format!("urn:test:m{k}")).into()),
            Some(Literal::new_simple_literal(format!("v{k}")).into()),
        ]);
    }
    let store = lower_true_store_with(crate::StoreConfig::in_memory(), &data);
    (store, rows)
}

/// The model's refutations over `rows` of `SELECT * { pattern }` in `store`, under `token` and
/// `deadline`, with a fresh envelope of `limit` bytes: the mask; what the envelope held while the
/// mask the call returned lived, then once it was dropped; the most it held; and whether it was
/// marked refused.
fn labels_of(
    store: &StoreService,
    pattern: &str,
    rows: &[Vec<Option<Term>>],
    token: &CancellationToken,
    deadline: Deadline,
    limit: usize,
) -> (Vec<bool>, (usize, usize), usize, bool) {
    let request = crate::SparqlQueryRequest::all(format!("SELECT * {{ {pattern} }}"));
    let analysis = analyse(PreparedQuery::parse(&request).unwrap().query());
    let variables = analysis.shape.as_ref().unwrap().projected.clone();
    let memory = nrese_exec::Envelope::new(Some(limit), None);
    let mask = super::exact::refuted_by_labels(
        store,
        &store.engine().snapshot(),
        &analysis,
        &variables,
        rows.len(),
        &|i| rows[i].clone(),
        token,
        deadline,
        &memory,
    );
    let (alive, copy) = (memory.used(), mask.to_vec());
    drop(mask);
    (
        copy,
        (alive, memory.used()),
        memory.peak(),
        memory.refused(),
    )
}

/// Spec: the model refutes only rows whose one test is `C(a)`, so a query whose atoms aren't all
/// `?x a C` (an answer variable, a named class) gets no mask, and the premise is neither loaded
/// nor charged for it: its rows' tests could otherwise add to the premise's copy, uncharged
/// (a literal's text, an existential's expression). Over four rows of `?x :p ?l`, a fresh
/// envelope holds nothing at any time. And the measure is live: over the same store, `?x a :C`
/// charges the premise.
#[test]
fn a_query_the_labels_cant_read_loads_and_charges_nothing() {
    let (store, rows) = labels_store();
    let (token, deadline) = (CancellationToken::new(), Deadline::after(None));
    let (mask, _, peak, _) = labels_of(
        &store,
        "?x <urn:test:p> ?l",
        &rows,
        &token,
        deadline,
        1 << 30,
    );
    println!("?x :p ?l: mask {mask:?}, the envelope's peak {peak}");
    assert!(mask.is_empty(), "no mask");
    assert_eq!(peak, 0, "nothing charged");
    let typed: Vec<_> = rows.iter().map(|r| r[..1].to_vec()).collect();
    let (_, _, peak, _) = labels_of(
        &store,
        "?x a <urn:test:C>",
        &typed,
        &token,
        deadline,
        1 << 30,
    );
    println!("?x a :C: the envelope's peak {peak}");
    assert!(peak > 0, "the premise charged");
}

/// Spec: labels whose deadline has passed, or whose read is cancelled, load and charge nothing:
/// no mask, and a fresh envelope holds nothing at any time, over four rows of `?x a :C` (a shape
/// the labels read, which charges the premise when neither has happened).
#[test]
fn labels_past_their_deadline_or_cancelled_load_and_charge_nothing() {
    let (store, rows) = labels_store();
    let rows: Vec<_> = rows.iter().map(|r| r[..1].to_vec()).collect();
    let expired = Deadline::at(std::time::Instant::now());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    for (token, deadline) in [
        (CancellationToken::new(), expired),
        (cancelled, Deadline::after(None)),
    ] {
        let (mask, _, peak, _) = labels_of(
            &store,
            "?x a <urn:test:C>",
            &rows,
            &token,
            deadline,
            1 << 30,
        );
        assert!(mask.is_empty(), "no mask");
        assert_eq!(peak, 0, "nothing charged");
    }
}

/// Spec: the mask the labels return is charged for as long as it lives, not only while it is
/// built: over the unions store's 12 gap rows of `?x a :U0` (the individuals with `v2` and
/// `v3`), all refuted by one model, the request's envelope holds at least the mask's 12 bytes
/// while the caller holds it, and nothing once the caller drops it.
#[test]
fn the_labels_mask_is_charged_while_it_lives() {
    use nrese_rdf::NamedNode;
    let store = unions_store_with(crate::DlConfig::default(), 24, 0);
    let iri = |k: usize| -> Term { NamedNode::new_unchecked(format!("urn:test:i{k}")).into() };
    let rows: Vec<_> = (0..24)
        .filter(|k| k % 4 >= 2)
        .map(|k| vec![Some(iri(k))])
        .collect();
    let (token, deadline) = (CancellationToken::new(), Deadline::after(None));
    let (mask, (alive, dropped), _, _) = labels_of(
        &store,
        "?x a <urn:test:U0>",
        &rows,
        &token,
        deadline,
        1 << 30,
    );
    println!("mask {mask:?}; the envelope held {alive} bytes with it, {dropped} without");
    assert_eq!(mask, vec![true; 12], "all 12 refuted by the model");
    assert!(alive >= 12, "the mask's 12 bytes charged while it lives");
    assert_eq!(dropped, 0, "nothing once it is dropped");
}

/// Spec: the labels' work is work the read can do without, so a charge they are refused inside
/// it marks only their own part: the envelope the caller passed is never marked refused (which
/// would keep the request's result from being published beyond it), whether the labels had
/// room or not. Over the unions store's 12 gap rows of `?x a :U0`, all refuted by one model,
/// under each limit from 64 bytes up (steps of a tenth) to the least that gives the whole mask:
/// the envelope isn't marked refused. And the case is reached: some limit gives no mask (the
/// labels refused), and the last gives all 12 refuted.
#[test]
fn labels_refused_their_memory_leave_the_request_unmarked() {
    use nrese_rdf::NamedNode;
    let store = unions_store_with(crate::DlConfig::default(), 24, 0);
    let iri = |k: usize| -> Term { NamedNode::new_unchecked(format!("urn:test:i{k}")).into() };
    let rows: Vec<_> = (0..24)
        .filter(|k| k % 4 >= 2)
        .map(|k| vec![Some(iri(k))])
        .collect();
    let (token, deadline) = (CancellationToken::new(), Deadline::after(None));
    let (mut limit, mut empty) = (64usize, 0);
    let mask = loop {
        let (mask, _, _, refused) =
            labels_of(&store, "?x a <urn:test:U0>", &rows, &token, deadline, limit);
        println!("{limit}: mask of {} rows, refused {refused}", mask.len());
        assert!(
            !refused,
            "{limit} bytes: the labels' refusal marked the caller's envelope"
        );
        if mask.len() == rows.len() || limit > 1 << 30 {
            break mask;
        }
        empty += usize::from(mask.is_empty());
        limit += limit / 10;
    };
    println!("the whole mask from {limit} bytes; {empty} limits gave none");
    assert!(empty > 0, "no limit refuses the labels");
    assert_eq!(mask, vec![true; 12], "all 12 refuted under the last limit");
}

/// The store of [`lower_true_store_with`] with `:x` in `:A` or `:E`: `:A` below `≥ 200 :r` (200
/// successors, about a megabyte with their inequalities), `:E` a class of nothing else. `:A`
/// is first in the union if `a_first.0`, and committed before `:E` if `a_first.1`.
fn at_least_or_e_store(a_first: (bool, bool)) -> Arc<StoreService> {
    let union = if a_first.0 { "( :A :E )" } else { "( :E :A )" };
    let a = ":A <http://www.w3.org/2000/01/rdf-schema#subClassOf> [ a owl:Restriction ; \
             owl:onProperty :r ; owl:minCardinality \
             \"200\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger> ] .";
    let classes = if a_first.1 {
        format!("{a} :E a owl:Class .")
    } else {
        format!(":E a owl:Class . {a}")
    };
    let data = format!(":r a owl:ObjectProperty . {classes} :x a [ owl:unionOf {union} ] .");
    lower_true_store_with(crate::StoreConfig::in_memory(), &data)
}

/// Spec: the labels give a mask only from a run none of their charges was refused in: a model
/// found after a branch was abandoned for want of room is no mask (the optional part's terms:
/// no call goes on past a refusal). Over [`at_least_or_e_store`] in each union and commit
/// order, the rows of `?x a :E` (`:x`), under each limit from 4 KiB to 16 MiB (steps of a
/// tenth): the labels give no mask or the one they give under 1 GiB. And the case is reached:
/// in an order whose model under 1 GiB takes the `≥ 200` branch (`:x` refuted), some limit
/// gives no mask though the labels' premise was charged (the envelope's peak above 0).
#[test]
fn labels_whose_run_abandoned_a_branch_give_no_mask() {
    use nrese_rdf::NamedNode;
    let rows = vec![vec![Some(NamedNode::new_unchecked("urn:test:x").into())]];
    let (token, deadline) = (CancellationToken::new(), Deadline::after(None));
    let mut reached = false;
    for order in [(true, true), (false, true), (true, false), (false, false)] {
        let store = at_least_or_e_store(order);
        let of = |limit| labels_of(&store, "?x a <urn:test:E>", &rows, &token, deadline, limit);
        let (whole, ..) = of(1 << 30);
        let (mut limit, mut none) = (4usize << 10, 0);
        while limit <= 16 << 20 {
            let (mask, _, peak, _) = of(limit);
            println!("order {order:?}, {limit}: mask {mask:?}, peak {peak}");
            assert!(
                mask.is_empty() || mask == whole,
                "{limit} bytes: {mask:?}, not {whole:?}, from a run past a refusal"
            );
            none += usize::from(mask.is_empty() && peak > 0);
            limit += limit / 10;
        }
        println!("order {order:?}: {whole:?} under 1 GiB, {none} gave none past the premise");
        reached |= whole == [true] && none > 0;
    }
    assert!(reached, "no order reaches the case");
}

/// `query` (prefixes of [`MARK_PREFIXES`]) read at `at` through the DL route a run takes
/// (`answer`, as the store asks it), a streamed answer evaluated over the snapshot it names:
/// the answers as written, their status, and what decided them.
pub(in crate::dl) fn read_at(
    store: &StoreService,
    at: &Snapshot,
    query: &str,
) -> (String, &'static str, crate::dl::DlDetail) {
    let prepared = store
        .prepare_query(&crate::SparqlQueryRequest::all(format!(
            "{MARK_PREFIXES}{query}"
        )))
        .unwrap();
    let (cancellation, memory) = (CancellationToken::new(), nrese_exec::Envelope::unlimited());
    let outcome = answer(
        store,
        Revision::Committed(at),
        &prepared,
        &cancellation,
        &memory,
        DlAnswers::default(),
        None,
    )
    .unwrap();
    let mut out = Vec::new();
    let (claim, detail) = match outcome {
        Outcome::Answers(answers, claim, detail) => {
            crate::query_executor::write_answers(&prepared, answers, &cancellation, &mut out)
                .unwrap();
            (claim, detail)
        }
        Outcome::Stream(claim, super::Read::At(view) | super::Read::Lower(view), detail) => {
            crate::query_executor::run_query(
                &view,
                &prepared,
                store.query_settings(),
                &cancellation,
                &memory,
                &mut out,
                |_| (Vec::new(), |_| None),
            )
            .unwrap();
            (claim, detail)
        }
    };
    (String::from_utf8(out).unwrap(), claim.as_str(), detail)
}

/// An ASK's answer and status as [`read_at`] tells them, with what decided it.
type Told = ((bool, &'static str), crate::dl::DlDetail);

fn asked_at(store: &StoreService, at: &Snapshot, query: &str) -> Told {
    let (text, status, detail) = read_at(store, at, query);
    ((text.contains("true"), status), detail)
}

/// Under `owl2-dl`, `data` committed, the ASK `query` asked, `change` (an update) committed,
/// `query` asked again, and asked once more by a reader pinned to the first revision.
fn across(data: &str, query: &str, change: &str) -> [Told; 3] {
    let (store, pipeline) = opened(crate::StoreConfig::in_memory(), data);
    let first = store.engine().snapshot();
    let before = asked_at(&store, &first, query);
    commit(&pipeline, change);
    let after = asked_at(&store, &store.engine().snapshot(), query);
    let pinned = asked_at(&store, &first, query);
    let told = [before, after, pinned];
    println!("{query} before, after {change}, pinned: {told:?}");
    told
}

const SHAPE_1: &str = ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D . \
     :C rdfs:subClassOf :D . :E rdfs:subClassOf [ owl:unionOf ( :B :F ) ] . :a a :A, :E .";

/// Spec (OWL 2 Direct Semantics; check 1 of the bound and verdict reuse report, the
/// unchanged-gap proof of R1 §7 row 11): A ⊑ B ⊔ C, B ⊑ D, C ⊑ D, E ⊑ B ⊔ F with A(a), E(a)
/// entail D(a), which L has through the named subsumption A ⊑ D, so D is in no gap and L's
/// answer is complete by the closed predicates: (true, complete). Deleting
/// A(a) leaves a model (a in E and F only) where D(a) is false, while the lower bound still
/// lacks D(a) and the upper still has it through E: the exact service, given the room it
/// needs, refutes it: (false, complete), never the earlier verdict carried over. A reader
/// pinned to the first revision gets that revision's (true, complete).
#[test]
fn an_exact_verdict_is_not_carried_across_a_delete_that_leaves_the_bounds_unchanged() {
    let [before, after, pinned] = across(SHAPE_1, "ASK { :a a :D }", "DELETE DATA { :a a :A . }");
    assert_eq!(before.0, (true, "complete"), "D(a) is entailed before");
    assert!(
        before.1.paths.contains(&"closed-predicates"),
        "by L: {before:?}"
    );
    assert_eq!(after.0, (false, "complete"), "D(a) is not entailed after");
    assert_eq!(
        after.1.refuted, 1,
        "refuted by the exact service: {after:?}"
    );
    assert_eq!(pinned.0, (true, "complete"), "the pinned revision's answer");
}

const SHAPE_2: &str = ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . \
     [ owl:intersectionOf ( :C :D ) ] rdfs:subClassOf :B . :a a :A, :D . :G a owl:Class . :b a :G .";

/// Spec (as above, the unchanged-gap proof of R2 §6 row 1): A ⊑ B ⊔ C, C ⊓ D ⊑ B with A(a),
/// D(a) entail B(a) by cases, which no named subsumption gives L: the exact service proves
/// it, (true, complete). Deleting D(a) leaves a model (a in A and C only) where B(a) is false,
/// with the bounds' bits on B(a) unchanged: (false, complete), refuted. The pinned first
/// revision keeps (true, complete). And `G`, which nothing in the TBox reaches, is in no gap:
/// its members are L's, complete by the closed predicates.
#[test]
fn an_exact_verdict_by_cases_is_not_carried_across_a_delete() {
    let [before, after, pinned] = across(SHAPE_2, "ASK { :a a :B }", "DELETE DATA { :a a :D . }");
    assert_eq!(before.0, (true, "complete"), "B(a) is entailed before");
    assert_eq!(
        before.1.proved, 1,
        "proved by the exact service: {before:?}"
    );
    assert_eq!(after.0, (false, "complete"), "B(a) is not entailed after");
    assert_eq!(
        after.1.refuted, 1,
        "refuted by the exact service: {after:?}"
    );
    assert_eq!(pinned.0, (true, "complete"), "the pinned revision's answer");
    let (store, _) = opened(crate::StoreConfig::in_memory(), SHAPE_2);
    let (rows, status, detail) = read_at(
        &store,
        &store.engine().snapshot(),
        "SELECT ?x WHERE { ?x a :G }",
    );
    println!("G(?x): {rows} {status} {detail:?}");
    assert!(rows.contains("urn:test:b"), "{rows}");
    assert_eq!(status, "complete");
    assert!(detail.paths.contains(&"closed-predicates"), "{detail:?}");
}

const REVERSE: &str = ":H rdfs:subClassOf [ owl:unionOf ( :G :K ) ] . \
     [ owl:intersectionOf ( :K :M ) ] rdfs:subClassOf :G . :c a :N .";

/// Spec (the reverse of the shapes above): H ⊑ G ⊔ K, K ⊓ M ⊑ G with c a member of an unrelated
/// class only: G(c) is not entailed, and G is in no gap: (false, complete) by the closed
/// predicates. One commit of ABox data, H(c) and M(c), which U1 takes by its delta, entails
/// G(c) by cases, which no named subsumption gives L: (true, complete), proved by the exact
/// service, never the earlier (false, complete) kept. The pinned first revision keeps it.
#[test]
fn an_exact_verdict_is_not_carried_across_an_insert_that_entails_by_cases() {
    let [before, after, pinned] =
        across(REVERSE, "ASK { :c a :G }", "INSERT DATA { :c a :H, :M . }");
    assert_eq!(before.0, (false, "complete"), "G(c) is not entailed before");
    assert!(before.1.paths.contains(&"closed-predicates"), "{before:?}");
    assert_eq!(after.0, (true, "complete"), "G(c) is entailed after");
    assert_eq!(after.1.proved, 1, "proved by the exact service: {after:?}");
    assert_eq!(
        pinned.0,
        (false, "complete"),
        "the pinned revision's answer"
    );
}

/// A write that changes nothing records its check on the version it checked unless that
/// version's status is decided: a check of the same data that decides replaces an undecided
/// one, and one stopped or out of time never replaces a decided one.
#[test]
fn a_decided_check_replaces_an_undecided_one_never_the_other_way() {
    use crate::dl::{Checked, DlStatus, Verdict};
    use crate::service::PublicationBasis;
    let status = |snapshot: &Snapshot, verdict| DlStatus {
        revision: snapshot.revision(),
        consistency: Checked {
            verdict,
            engine: "rules",
            elapsed: std::time::Duration::ZERO,
        },
        left_out: None,
    };
    let stopped = || Verdict::Unknown("the deadline passed".to_owned());
    for (first, then) in [
        (Verdict::Consistent, stopped()),
        (stopped(), Verdict::Consistent),
    ] {
        let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let snapshot = store.engine().snapshot();
        PublicationBasis::record_dl(&snapshot, status(&snapshot, first));
        PublicationBasis::record_dl(&snapshot, status(&snapshot, then));
        let kept = PublicationBasis::dl_status(&snapshot).expect("a record");
        assert_eq!(kept.consistency.verdict, Verdict::Consistent);
    }
}

/// Spec (review of the no-op status, its blocking race): a read's check that ends undecided
/// after a write that changes nothing has recorded `consistent` on the same version leaves
/// that verdict standing. A reopened store has no record; its engines may hold one byte, so
/// the read's check (on a view without a proof) gives up, while the rules prove the write's.
/// The read's undecided result is held at the seam after its engine's verdict until the
/// write has recorded.
#[test]
fn a_read_that_ends_undecided_never_undoes_a_writes_decided_check() {
    use crate::dl::Verdict;
    use crate::service::PublicationBasis;
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let dl = || {
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        )))
    };
    let dir = tempfile::tempdir().expect("store directory");
    let mut config = crate::StoreConfig::on_disk(dir.path());
    let store = Arc::new(StoreService::new(config.clone()).unwrap());
    let pipeline = crate::MutationPipeline::new(Arc::clone(&store), dl());
    commit(
        &pipeline,
        "INSERT DATA { :A rdfs:subClassOf :B . :a a :A . :b a :A . }",
    );
    drop(pipeline);
    drop(store);
    config.dl.memory_bytes = Some(1);
    let store = Arc::new(StoreService::new(config).expect("reopen store"));
    store.use_dl(true, false);
    let pipeline = std::rc::Rc::new(crate::MutationPipeline::new(Arc::clone(&store), dl()));
    let snapshot = store.engine().snapshot();
    assert!(
        PublicationBasis::dl_status(&snapshot).is_none(),
        "no record after the reopen"
    );
    let (writer, version) = (std::rc::Rc::clone(&pipeline), snapshot.clone());
    crate::dl::consistency::AFTER_ENGINE_VERDICT.set(Some(Box::new(move || {
        commit(&writer, "INSERT DATA { :a a :A . }");
        let written = PublicationBasis::dl_status(&version).map(|s| s.consistency.verdict);
        assert_eq!(
            written,
            Some(Verdict::Consistent),
            "the write recorded its check"
        );
    })));
    let read = consistency_at(
        &store,
        &snapshot,
        &unproved_view(&snapshot),
        &CancellationToken::new(),
        Deadline::after(store.config().dl.timeout),
        &nrese_exec::Envelope::unlimited(),
    );
    let held = crate::dl::consistency::AFTER_ENGINE_VERDICT
        .take()
        .is_none();
    assert!(held, "the read's check reached the seam");
    assert!(
        matches!(read, Verdict::Unknown(_)),
        "the read's check gave up: {read:?}"
    );
    assert!(
        store.engine().snapshot().same_version(&snapshot),
        "the write published nothing"
    );
    let kept = PublicationBasis::dl_status(&snapshot).expect("a record");
    assert_eq!(kept.consistency.verdict, Verdict::Consistent);
}

/// Spec (docs/spec/reasoning-semantics.md: a version no record vouches for is `not-certified`):
/// there the plan of a query doesn't take a proof of the upper bound for the data's consistency,
/// as the run doesn't.
#[test]
fn the_plan_of_a_version_nobody_vouches_for_knows_no_consistency() {
    let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    store
        .update_str_ungated("INSERT DATA { <urn:test:a> a <urn:test:A> }")
        .unwrap();
    store.use_dl(true, false);
    let snapshot = store.engine().snapshot();
    assert!(crate::service::Certificate::of(&snapshot).is_none());
    let mut view = unproved_view(&snapshot);
    view.proves_consistency = true;
    let known = consistency_known(&store, &snapshot, &view, &CancellationToken::new());
    assert!(matches!(known, Some(Verdict::Unknown(_))), "{known:?}");
}

/// Spec (*OWL 2 Structural Specification* §5.7, and `StoreService::classify_until`: a report ended
/// by its stop says nothing it didn't find): a stop heard once ends the search for a literal of no
/// value undecided, also where the next question says to go on, as a reading of memory can.
#[test]
fn a_stop_heard_once_leaves_the_axioms_literals_undecided() {
    let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    store
        .update_str_ungated("INSERT DATA { <urn:test:a> <urn:test:p> 1 }")
        .unwrap();
    let snapshot = store.engine().snapshot();
    let ontology = source::read_snapshot(&snapshot, &Default::default(), &|| false).unwrap();
    let asked = std::cell::Cell::new(0);
    let once = || asked.replace(asked.get() + 1) == 0;
    let search = |stop: &dyn Fn() -> bool| axiom_holds_ill_typed(&ontology, &snapshot, stop, None);
    assert_eq!(search(&once), Err(Stop::Cancelled));
    assert_eq!(search(&|| false), Ok(false), "with nothing to stop it");
}

/// Spec ([`polled`]): an engine's read asks before the work it counts, so after a grant of a
/// poll's units the next visit hears the stop, whatever it counts; a literal's read tells work
/// it has done, which counts at once.
#[test]
fn a_poll_hears_its_stop_at_the_first_question_past_its_units() {
    let fired = std::cell::Cell::new(false);
    let stop = || fired.get();
    for next in [0, 1] {
        fired.set(false);
        let poll = polled(&stop);
        assert!(!poll.spend(4096), "granted");
        fired.set(true);
        assert!(poll.spend(next), "a visit of {next} after a full grant");
    }
    fired.set(false);
    let poll = polled(&stop);
    assert!(!poll.ask(), "a step before the literal's");
    fired.set(true);
    assert_eq!(poll.want(4096, 0), Err(Stop::Cancelled));
}

/// What a search for an ill-typed literal answers ([`ill_typed`]).
type Found = Result<Option<TermId>, Stop>;

/// One valid `rdf:JSON` literal of a megabyte, an object whose members each have a name of their
/// own, searched as what a commit brings and then as stored data, under a stop that says yes from
/// its question `from` on and the process watch `room`: what each search found and how often it
/// asked; and the literal's bytes.
fn searched_a_long_json_literal(
    from: usize,
    room: Option<&MemoryWatch>,
) -> ([(Found, usize); 2], usize) {
    fn search(from: usize, search: impl Fn(&dyn Fn() -> bool) -> Found) -> (Found, usize) {
        let asked = std::cell::Cell::new(0);
        let found = search(&|| {
            asked.set(asked.get() + 1);
            asked.get() >= from
        });
        (found, asked.get())
    }
    let (_, literal) = crate::service::test_memory_watch::long_json();
    let name = NamedNodeRef::new_unchecked("urn:test:a");
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    tx.insert(nrese_rdf::QuadRef::new(
        name,
        name,
        &literal,
        nrese_rdf::GraphNameRef::DefaultGraph,
    ));
    let brought = search(from, |stop| ill_typed_after(&tx, None, stop, room));
    tx.commit().unwrap();
    let stored = search(from, |stop| ill_typed(&engine.snapshot(), stop, room));
    ([brought, stored], literal.value().len())
}

/// Spec: the search asks its stop about once for each 4,096 units of work ([`polled`]), and the
/// bytes of a long literal are work: within one literal as well.
#[test]
fn an_ill_typed_search_asks_its_stop_within_a_long_json_literal() {
    let (searches, bytes) = searched_a_long_json_literal(usize::MAX, None);
    let about = bytes / 4096 / 2..=bytes / 4096 * 2;
    let asked = searches.map(|(found, asked)| {
        assert_eq!(found, Ok(None), "the literal is well-typed");
        asked
    });
    assert!(
        asked.iter().all(|asked| about.contains(asked)),
        "asked {asked:?} times over {bytes} bytes, must be within {about:?}"
    );
}

/// Spec: a stop that comes inside a literal ends the search there, and whether the data hold an
/// ill-typed literal isn't known.
#[test]
fn a_stop_within_a_long_json_literal_leaves_the_search_unknown() {
    let (searches, _) = searched_a_long_json_literal(4, None);
    let stopped = Err(Stop::Cancelled);
    assert_eq!(searches, [(stopped, 4), (stopped, 4)]);
}

/// Spec: a list a literal's read has no room for ends the search as a refusal, with its amounts,
/// though no stop fires; with room the same literal is judged.
#[test]
fn a_long_json_literal_without_room_leaves_the_search_unknown() {
    const LIMIT: u64 = 1 << 30;
    let little = MemoryWatch::with_reader(LIMIT, || Ok(LIMIT - (1 << 20) + 1));
    let (searches, _) = searched_a_long_json_literal(usize::MAX, Some(&little));
    for (found, _) in searches {
        assert!(
            matches!(found, Err(Stop::Memory(refused)) if refused.requested >= 1 << 20),
            "{found:?}"
        );
    }
    assert!(!little.exceeded(), "the watch goes on");
    let ample = MemoryWatch::with_reader(LIMIT, || Ok(0));
    let (searches, _) = searched_a_long_json_literal(usize::MAX, Some(&ample));
    assert_eq!(searches.map(|(found, _)| found), [Ok(None), Ok(None)]);
}

/// Spec: as above for the search in the ontology's axioms ([`axiom_holds_ill_typed`]), which holds
/// the literal as a property's value: a stop within it ends the search, and so does a list it has
/// no room for; neither is an answer.
#[test]
fn a_long_json_literal_in_an_axiom_is_searched_by_the_same_rule() {
    const LIMIT: u64 = 1 << 30;
    let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    let written = crate::service::test_memory_watch::long_json().0;
    let insert = format!("INSERT DATA {{ <urn:test:a> <urn:test:p> {written} }}");
    store.update_str_ungated(&insert).unwrap();
    let snapshot = store.engine().snapshot();
    let ontology = source::read_snapshot(&snapshot, &Default::default(), &|| false).unwrap();
    assert_eq!(ontology.data.literals.len(), 1, "the value is an axiom's");
    let search = |stop: &dyn Fn() -> bool, room: Option<&MemoryWatch>| {
        axiom_holds_ill_typed(&ontology, &snapshot, stop, room)
    };
    let asked = std::cell::Cell::new(0);
    let fourth = || asked.replace(asked.get() + 1) == 3;
    assert_eq!(search(&fourth, None), Err(Stop::Cancelled));
    assert_eq!(asked.get(), 4, "within the literal");
    let little = MemoryWatch::with_reader(LIMIT, || Ok(LIMIT - (1 << 20) + 1));
    let refused = search(&|| false, Some(&little));
    assert!(matches!(refused, Err(Stop::Memory(_))), "{refused:?}");
    let ample = MemoryWatch::with_reader(LIMIT, || Ok(0));
    assert_eq!(search(&|| false, Some(&ample)), Ok(false));
}
