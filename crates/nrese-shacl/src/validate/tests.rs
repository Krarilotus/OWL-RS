use crate as nrese_shacl;
use nrese_engine::{ReadModel, Snapshot, TermId};
use nrese_rdf::{GraphNameRef, NamedNodeRef, QuadRef, TermRef};
use nrese_sparql::{CancellationToken, QueryEvaluationError, ReadView, Resources};

#[path = "../../tests/support/validation_fixture.rs"]
mod fixture;
use crate::compile;
use fixture::{DEFAULT, compiled, engine, failing_component, id, shapes_selection};
use nrese_rdf::NamedNode;

thread_local! {
    static STANDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The constraints' queries asked on this thread.
    static ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Cancelled by the next constraint's query on this thread, as it starts.
    static CANCELLED: std::cell::Cell<Option<CancellationToken>> =
        const { std::cell::Cell::new(None) };
}

/// A constraint's query on its thread, from before it starts until it is dropped: none stands
/// there yet, and its thread's flag is set, in any test of this crate.
pub(super) struct Query;

impl Query {
    pub(super) fn starts() -> Self {
        assert!(!STANDS.replace(true), "a query on top of another");
        assert!(super::VALIDATES.get(), "a query of no task");
        ASKED.set(ASKED.get() + 1);
        if let Some(token) = CANCELLED.take() {
            token.cancel();
        }
        Self
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        STANDS.set(false);
    }
}

/// Spec: the nodes are cut into parts that hold each of them once, in order, and at least
/// [`super::TASK_NODES`] where there are as many.
#[test]
fn every_node_is_in_one_part() {
    for len in [0, 1, 31, 32, 63, 64, 65, 200, 2_000, 65_537] {
        let (tasks, part) = super::cut(len);
        let nodes: Vec<usize> = (0..tasks).flat_map(&part).collect();
        assert_eq!(nodes, (0..len).collect::<Vec<_>>());
        let least = (0..tasks).map(|i| part(i).len()).min();
        assert!(least >= Some(len.min(super::TASK_NODES)), "{len} nodes");
    }
    assert_eq!((super::cut(63).0, super::cut(64).0), (1, 2));
    // The longest list there could be, at its first, middle and last boundary.
    let (tasks, part) = super::cut(usize::MAX);
    for i in [1, tasks / 2, tasks - 1] {
        assert_eq!(part(i - 1).end, part(i).start);
        assert!((part(0).len() - 1..=part(0).len()).contains(&part(i).len()));
    }
    assert_eq!((part(0).start, part(tasks - 1).end), (0, usize::MAX));
}

/// Spec: tasks put aside, because nodes are being validated on their thread already, are run
/// later: each node's three results are there once, in the nodes' order. Each is asked for the
/// last three of 4,200 values (ranked in parallel, from 4,096): in a pool with a quarter as many
/// threads as tasks; in two validations at once; in a pool of one; and where nodes are being
/// validated on every thread but the caller's, which then runs them all. Once stopped, no other
/// node's query is asked.
#[test]
fn nodes_put_aside_are_validated_later() {
    let nodes = 16 * super::TASK_NODES;
    let mut data: String = (0..4_200)
        .map(|n| format!("ex:v{n} ex:value \"{n:05}\" .\n"))
        .collect();
    data.extend((0..nodes).map(|n| format!("ex:m{n} a ex:C .\n")));
    let store = engine(
        &data,
        r#"ex:S sh:targetClass ex:C ; sh:sparql [ sh:select
        "SELECT $this ?value WHERE { $this a <http://example.com/C> . ?x <http://example.com/value> ?value } ORDER BY DESC(?value) LIMIT 3" ] ."#,
    );
    let snapshot = store.snapshot();
    let shapes = compiled(&snapshot);
    let shape = shapes.targeted().next().expect("the shape");
    let run = |resources: &Resources, nodes: usize| {
        let validator = super::Validator::new(&snapshot, &shapes, DEFAULT, resources);
        let focus = validator.focus_nodes(&shapes.shapes[shape]);
        let work: Vec<_> = focus.into_iter().map(|node| (shape, node)).collect();
        let found = validator.validate_all(&work[..nodes]);
        validator.into_failures().map(|_| found)
    };
    let open = Resources::default();
    let last = ["04199", "04198", "04197"].map(|value| {
        let value = nrese_rdf::LiteralRef::new_simple_literal(value);
        snapshot.lookup(value.into()).expect("a value")
    });
    let mut members: Vec<TermId> = (0..nodes)
        .map(|n| id(&snapshot, &format!("http://example.com/m{n}")))
        .collect();
    members.sort_unstable();
    let check = |found: Result<Vec<super::RawResult>, QueryEvaluationError>, nodes: usize| {
        let found = found.expect("a report").into_iter().map(|result| {
            let Some(super::ResultTerm::Stored(value)) = result.value else {
                panic!("a stored value: {result:?}")
            };
            (result.focus, value)
        });
        let expected = members[..nodes].iter().flat_map(|&m| last.map(|v| (m, v)));
        assert!(found.eq(expected), "{nodes} nodes");
    };
    let pool = |threads: usize| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build();
        pool.expect("a pool")
    };
    check(pool(4).install(|| run(&open, nodes)), nodes);
    std::thread::scope(|scope| {
        let other = scope.spawn(|| run(&open, nodes));
        check(run(&open, 100), 100);
        check(other.join().unwrap(), nodes);
    });
    let one = pool(1);
    check(one.install(|| run(&open, 100)), 100);
    let taken = pool(3);
    let found = taken.install(|| {
        let caller = rayon::current_thread_index();
        taken.broadcast(|at| super::VALIDATES.set(Some(at.index()) != caller));
        run(&open, 100)
    });
    check(found, 100);
    let mut asked = taken.broadcast(|_| ASKED.get());
    asked.sort_unstable();
    assert_eq!(asked, [0, 0, 100]);
    let token = CancellationToken::new();
    let stopping = Resources {
        cancellation: Some(token.clone()),
        ..Resources::default()
    };
    let (outcome, asked) = one.install(|| {
        ASKED.set(0);
        CANCELLED.set(Some(token));
        (run(&stopping, 100), ASKED.get())
    });
    assert!(matches!(outcome, Err(QueryEvaluationError::Cancelled)));
    assert_eq!(asked, 1);
}

/// Concurrent SPARQL reads of a large private transaction finish:
/// every focus node's check asks the one view for its evaluation snapshot, the first on a
/// cold memo builds it, and a pending state of 16,384 or more changes is built in parallel
/// (`index/run.rs`'s parallel build threshold). No reader may wait on a lock held across that
/// Rayon work, or a worker that steals a queued check while waiting for its build blocks on
/// the lock it holds.
///
/// - Input: committed shapes with a SPARQL constraint on `ex:C`; per round, a fresh private
///   transaction (a cold memo) with 16,384 filler statements and 512 members of `ex:C`, each
///   with a value of its own; validation in a 4-thread pool (more than one task of 32 nodes
///   each, so checks run concurrently), 8 rounds.
/// - Expected: each round reports its 512 results within the deadline. The deadline is a
///   hang guard, not a bound on the work: each round records its elapsed time.
#[test]
fn parallel_sparql_validation_of_a_large_private_transaction_finishes() {
    const ROUNDS: usize = 8;
    const MEMBERS: usize = 512;
    const FILLER: usize = 16 * 1024;
    let deadline = std::time::Duration::from_secs(300);
    let (done, outcome) = std::sync::mpsc::channel();
    // Not scoped: a deadlocked validation must not keep the test from failing.
    std::thread::spawn(move || {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("pool");
        let store = engine(
            "",
            r#"ex:S sh:targetClass ex:C ; sh:sparql [ sh:select
            "SELECT $this ?value WHERE { $this <http://example.com/q> ?value FILTER NOT EXISTS { ?value <http://example.com/ok> true } }" ] ."#,
        );
        let snapshot = store.snapshot();
        let iri = |local: String| NamedNode::new_unchecked(format!("http://example.com/{local}"));
        let (rdf_type, class, q, filler) = (
            NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            iri("C".to_owned()),
            iri("q".to_owned()),
            iri("filler".to_owned()),
        );
        for round in 0..ROUNDS {
            let started = std::time::Instant::now();
            let budget = std::sync::Arc::new(nrese_exec::Budget::unlimited());
            let mut tx = store.speculative_over(&snapshot, budget).expect("private");
            let mut insert =
                |subject: &NamedNode, predicate: &NamedNode, object: nrese_rdf::Term| {
                    tx.try_insert(QuadRef::new(
                        subject,
                        predicate,
                        &object,
                        GraphNameRef::DefaultGraph,
                    ))
                    .expect("room");
                };
            for n in 0..FILLER {
                let value = nrese_rdf::Literal::new_simple_literal(format!("filler {n}"));
                insert(&iri(format!("f{n}")), &filler, value.into());
            }
            for n in 0..MEMBERS {
                let member = iri(format!("m{n}"));
                insert(&member, &rdf_type, class.clone().into());
                let value = nrese_rdf::Literal::new_simple_literal(format!("member {n}"));
                insert(&member, &q, value.into());
            }
            let reads = std::sync::Arc::new(nrese_exec::Budget::unlimited());
            let view = nrese_sparql::PendingRead::new(&tx, &reads);
            let shapes = compile(&view, shapes_selection(&snapshot)).expect("shapes");
            let results = pool
                .install(|| {
                    crate::validate(&view, &shapes, DEFAULT, &Resources::default()).unwrap()
                })
                .results
                .len();
            eprintln!(
                "round {round}: {results} results in {:?}",
                started.elapsed()
            );
            if done.send(results).is_err() {
                return;
            }
        }
    });
    for round in 0..ROUNDS {
        match outcome.recv_timeout(deadline) {
            Ok(results) => assert_eq!(results, MEMBERS, "round {round}"),
            Err(_) => panic!(
                "round {round}: validation didn't finish within {deadline:?}: a reader waits on \
                 the private snapshot memo while its builder needs the pool"
            ),
        }
    }
}

/// The decoded report is charged before it is built. 16^2 = 256 results are
/// a few hundred bytes each as ids, but each decodes the shape's 16 KiB message: 4 MiB of
/// message text. A 1 MiB envelope holds the results (every combination runs: 256 queries)
/// and refuses their report.
#[test]
fn a_report_past_the_envelope_is_refused() {
    let store = engine("ex:a ex:q ex:b .", &failing_component(2, 16, 16 << 10));
    let snapshot = store.snapshot();
    // A view that never cancels: it counts the queries.
    let view = CancelAfter {
        inner: &snapshot,
        token: CancellationToken::new(),
        evaluations: std::sync::atomic::AtomicUsize::new(0),
        at: usize::MAX,
        in_report: false,
        reverse_scan: None,
        decodes: std::sync::atomic::AtomicUsize::new(0),
        at_decode: 0,
    };
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(1 << 20), None),
        ..Resources::default()
    };
    let outcome = crate::validate(&view, &compiled(&snapshot), DEFAULT, &resources);
    assert_eq!(
        view.evaluations.load(std::sync::atomic::Ordering::SeqCst),
        256,
        "the walk ran every combination before the refusal"
    );
    assert!(
        matches!(outcome, Err(QueryEvaluationError::MemoryLimit(_))),
        "{:?}",
        outcome.map(|report| report.results.len())
    );
}

/// A view of `inner` that cancels `token` at its `at`-th query evaluation, or, with
/// `in_report`, at the first term it decodes after that evaluation (by then the walk has
/// run every query, so the decode is the report's). `reverse_scan` cancels after the given
/// number of rows of a reverse scan of its predicate.
struct CancelAfter<'v> {
    inner: &'v Snapshot,
    token: CancellationToken,
    evaluations: std::sync::atomic::AtomicUsize,
    at: usize,
    in_report: bool,
    reverse_scan: Option<(TermId, usize)>,
    /// Terms decoded, and the count at which it cancels.
    decodes: std::sync::atomic::AtomicUsize,
    at_decode: usize,
}

impl<'v> ReadView for CancelAfter<'v> {
    fn quads_for_pattern_in<'a>(
        &'a self,
        model: ReadModel,
        pattern: &nrese_engine::QuadPattern,
    ) -> impl Iterator<Item = nrese_engine::EncodedQuad> + use<'a, 'v> {
        let cancel_at = self.reverse_scan.and_then(|(predicate, rows)| {
            (pattern.subject.is_none()
                && pattern.predicate == Some(predicate)
                && pattern.object.is_some())
            .then_some(rows)
        });
        self.inner
            .quads_for_pattern_in(model, pattern)
            .enumerate()
            .map(move |(i, quad)| {
                if Some(i) == cancel_at {
                    self.token.cancel();
                }
                quad
            })
    }

    fn named_graphs<'a>(&'a self) -> impl Iterator<Item = TermId> + use<'a, 'v> {
        ReadView::named_graphs(self.inner)
    }

    fn contains_named_graph(&self, graph: TermId) -> bool {
        ReadView::contains_named_graph(self.inner, graph)
    }

    fn lookup(&self, term: TermRef<'_>) -> Option<TermId> {
        ReadView::lookup(self.inner, term)
    }

    fn decode(&self, id: TermId) -> Option<nrese_rdf::Term> {
        let decoded = 1 + self
            .decodes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if decoded == self.at_decode {
            self.token.cancel();
        }
        if self.in_report && self.evaluations.load(std::sync::atomic::Ordering::SeqCst) >= self.at {
            self.token.cancel();
        }
        ReadView::decode(self.inner, id)
    }

    fn decode_quad(&self, quad: nrese_engine::EncodedQuad) -> Option<nrese_rdf::Quad> {
        ReadView::decode_quad(self.inner, quad)
    }

    fn snapshot(&self) -> Option<&Snapshot> {
        Some(self.inner)
    }

    fn evaluation_snapshot(&self) -> Result<std::borrow::Cow<'_, Snapshot>, QueryEvaluationError> {
        let n = self
            .evaluations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if !self.in_report && n == self.at {
            self.token.cancel();
        }
        Ok(std::borrow::Cow::Borrowed(self.inner))
    }
}

/// Validates `snapshot` against its shapes through a [`CancelAfter`] view: the outcome and
/// the number of queries evaluated.
fn cancelled_after(
    snapshot: &Snapshot,
    at: usize,
    in_report: bool,
) -> (Result<usize, QueryEvaluationError>, usize) {
    let token = CancellationToken::new();
    let view = CancelAfter {
        inner: snapshot,
        token: token.clone(),
        evaluations: std::sync::atomic::AtomicUsize::new(0),
        at,
        in_report,
        reverse_scan: None,
        decodes: std::sync::atomic::AtomicUsize::new(0),
        at_decode: 0,
    };
    let resources = Resources {
        cancellation: Some(token),
        ..Resources::default()
    };
    let outcome = crate::validate(&view, &compiled(snapshot), DEFAULT, &resources)
        .map(|report| report.results.len());
    let evaluations = view.evaluations.load(std::sync::atomic::Ordering::SeqCst);
    (outcome, evaluations)
}

/// Spec (docs/architecture/contracts.md, stops): the comparison of a node's values with those of
/// another property asks for a stop by the pairs it tries. Of 16 values against 512, a stop at the
/// second one's decode leaves those after the next question undecoded.
#[test]
fn a_comparison_of_two_lists_of_values_stops() {
    let list = |values: std::ops::Range<usize>| {
        values
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join(" , ")
    };
    let store = engine(
        &format!("ex:a ex:p {} ; ex:q {} .", list(1000..1016), list(0..512)),
        "ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:lessThan ex:q ] .",
    );
    let snapshot = store.snapshot();
    let token = CancellationToken::new();
    let view = CancelAfter {
        inner: &snapshot,
        token: token.clone(),
        evaluations: std::sync::atomic::AtomicUsize::new(0),
        at: usize::MAX,
        in_report: false,
        reverse_scan: None,
        decodes: std::sync::atomic::AtomicUsize::new(0),
        at_decode: 512 + 2,
    };
    let resources = Resources {
        cancellation: Some(token),
        ..Resources::default()
    };
    let outcome = crate::validate(&view, &compiled(&snapshot), DEFAULT, &resources)
        .map(|report| report.results.len());
    assert!(
        matches!(outcome, Err(QueryEvaluationError::Cancelled)),
        "{outcome:?}"
    );
    let values = view.decodes.into_inner() - 512;
    let asked_after = nrese_exec::POLL_UNITS as usize / 512;
    assert!(
        (2..=asked_after + 1).contains(&values),
        "{values} of 16 values decoded, with a question every {asked_after}"
    );
}

/// Guard: a cancellation after some combinations ran stops the walk: of 4^2
/// = 16 combinations, the cancellation at the 5th query leaves the 7th unrun.
#[test]
fn a_cancellation_between_combinations_stops_the_walk() {
    let store = engine("ex:a ex:q ex:b .", &failing_component(2, 4, 16));
    let snapshot = store.snapshot();
    let (outcome, evaluations) = cancelled_after(&snapshot, 5, false);
    assert!(
        matches!(outcome, Err(QueryEvaluationError::Cancelled)),
        "{outcome:?}"
    );
    assert!(evaluations <= 6, "{evaluations} queries ran");
}

/// A cancellation while the report is decoded, after all 4^2 = 16
/// combinations ran, is the outcome: no report.
#[test]
fn a_cancellation_while_the_report_is_decoded_stops_it() {
    let store = engine("ex:a ex:q ex:b .", &failing_component(2, 4, 16));
    let snapshot = store.snapshot();
    let (outcome, evaluations) = cancelled_after(&snapshot, 16, true);
    assert_eq!(evaluations, 16, "every combination ran first");
    assert!(
        matches!(outcome, Err(QueryEvaluationError::Cancelled)),
        "{outcome:?}"
    );
}

/// Spec: a cancelled path scan stops the change validation. The partial output
/// has more predecessors than the budget can hold, so trying to adopt it would refuse.
#[test]
fn cancelling_a_reverse_path_scan_stops_the_change() {
    const ROWS: usize = 1024;
    let data: String = (0..=ROWS)
        .map(|i| format!("ex:n{i} ex:p ex:b .\n"))
        .collect();
    let store = engine(
        &data,
        "ex:S a sh:PropertyShape ; sh:targetNode ex:z ; sh:path ex:p .",
    );
    let before = store.snapshot();
    let shapes = compiled(&before);
    let mut tx = store.transaction();
    tx.insert(QuadRef::new(
        NamedNodeRef::new_unchecked("http://example.com/z"),
        NamedNodeRef::new_unchecked("http://example.com/p"),
        NamedNodeRef::new_unchecked("http://example.com/b"),
        GraphNameRef::DefaultGraph,
    ));
    let changed: Vec<_> = tx.inserted().collect();
    let after = tx.pending_snapshot();
    let token = CancellationToken::new();
    let probe = |inner, reverse_scan| CancelAfter {
        inner,
        token: token.clone(),
        evaluations: std::sync::atomic::AtomicUsize::new(0),
        at: usize::MAX,
        in_report: false,
        reverse_scan,
        decodes: std::sync::atomic::AtomicUsize::new(0),
        at_decode: 0,
    };
    let before = probe(&before, Some((id(&before, "http://example.com/p"), ROWS)));
    let after = probe(&after, None);
    let resources = Resources {
        cancellation: Some(token),
        memory: nrese_exec::Envelope::new(Some(4 << 10), None),
        ..Resources::default()
    };
    let outcome = crate::incremental::validate_changes_with_probe(
        [&before, &after],
        &shapes,
        DEFAULT,
        &changed,
        &resources,
        crate::incremental::MAX_AFFECTED,
    )
    .map(|report| report.results.len());
    assert!(
        matches!(outcome, Err(QueryEvaluationError::Cancelled)),
        "{outcome:?}"
    );
    assert_eq!(resources.memory.used(), 0);
}

/// Whatever ends a validation, its charges end with it. The request's envelope
/// draws on a server budget; after a refusal, after a cancellation while the report was
/// decoded, and once a returned report is dropped, the server budget holds nothing.
#[test]
fn a_validation_s_charges_end_with_it() {
    let server = nrese_exec::SharedBudget::new(64 << 20);
    let envelope = || nrese_exec::Envelope::new(Some(1 << 20), Some(server.clone()));
    // Refused.
    let store = engine("ex:a ex:q ex:b .", &failing_component(4, 8, 4096));
    let snapshot = store.snapshot();
    let resources = Resources {
        memory: envelope(),
        ..Resources::default()
    };
    let refused = crate::validate(&snapshot, &compiled(&snapshot), DEFAULT, &resources);
    assert!(matches!(refused, Err(QueryEvaluationError::MemoryLimit(_))));
    assert_eq!(server.used(), 0, "after a refusal");
    // Cancelled while the report was decoded.
    let store = engine("ex:a ex:q ex:b .", &failing_component(2, 4, 16));
    let snapshot = store.snapshot();
    let token = CancellationToken::new();
    let view = CancelAfter {
        inner: &snapshot,
        token: token.clone(),
        evaluations: std::sync::atomic::AtomicUsize::new(0),
        at: 16,
        in_report: true,
        reverse_scan: None,
        decodes: std::sync::atomic::AtomicUsize::new(0),
        at_decode: 0,
    };
    let resources = Resources {
        cancellation: Some(token),
        memory: envelope(),
        ..Resources::default()
    };
    let cancelled = crate::validate(&view, &compiled(&snapshot), DEFAULT, &resources);
    assert!(matches!(cancelled, Err(QueryEvaluationError::Cancelled)));
    assert_eq!(server.used(), 0, "after a cancellation");
    // Returned, then dropped.
    let resources = Resources {
        memory: envelope(),
        ..Resources::default()
    };
    let report =
        crate::validate(&snapshot, &compiled(&snapshot), DEFAULT, &resources).expect("affordable");
    assert_eq!(report.results.len(), 16);
    assert!(server.used() > 0, "a report holds its charge");
    drop(report);
    assert_eq!(server.used(), 0, "after the report is dropped");
}

/// Spec: a property shape that nests none is checked in place, not in a frame of the walk;
/// either way a validation finds the same results in the same order. The
/// shapes hold such a property beside nested ones, a deactivated one, one inside a shape
/// `sh:node` probes, and a pair repeated on the active branch (`ex:a` and `ex:b` name each
/// other through `ex:q`).
#[test]
fn a_property_checked_in_place_finds_what_its_frame_would() {
    let data = "ex:a ex:p 1, \"x\" ; ex:q ex:b . ex:b ex:p 2 ; ex:q ex:a . ex:c ex:p \"y\" .";
    let shapes = "ex:S a sh:NodeShape ; sh:targetSubjectsOf ex:p ;
            sh:property [ sh:path ex:p ; sh:datatype xsd:integer ; sh:maxCount 1 ] ;
            sh:property [ sh:path ex:p ; sh:deactivated true ; sh:minCount 5 ] ;
            sh:property [ sh:path ex:q ; sh:node ex:S ] ;
            sh:property [ sh:path ex:q ; sh:node ex:L ] .
        ex:L a sh:NodeShape ; sh:property [ sh:path ex:p ; sh:minCount 2 ] .";
    let store = engine(data, shapes);
    let snapshot = store.snapshot();
    let shapes = compiled(&snapshot);
    let run = |in_place: bool, resources: &Resources| {
        let mut validator = super::Validator::new(&snapshot, &shapes, DEFAULT, resources);
        if !in_place {
            validator.leaves.fill(false);
        }
        let results = super::validate_every_focus(&validator, &shapes);
        (results, validator.has_stopped())
    };
    let open = Resources::default();
    let (found, stopped) = run(true, &open);
    assert!(!stopped && found.len() >= 4, "{found:?}");
    assert_eq!(run(false, &open), (found, false));
}

/// Spec: while a property shape's sh:property is checked, the shape's own path values are
/// held and charged; under an envelope too small for them a validation stops, whether the
/// sh:property is checked in place or in a frame of the walk. `ex:h` has 4,096 `ex:p`
/// values: 32 KiB of ids, the envelope 24 KiB.
#[test]
fn a_property_below_a_property_stops_as_its_frame_would() {
    let data: String = (0..4096).map(|i| format!("ex:h ex:p {i} .\n")).collect();
    let shapes = "ex:P a sh:PropertyShape ; sh:targetNode ex:h ; sh:path ex:p ;
            sh:property [ sh:path ex:q ; sh:maxCount 1 ] .";
    let store = engine(&data, shapes);
    let snapshot = store.snapshot();
    let shapes = compiled(&snapshot);
    let run = |in_place: bool| {
        let resources = Resources {
            memory: nrese_exec::Envelope::new(Some(24 << 10), None),
            ..Resources::default()
        };
        let mut validator = super::Validator::new(&snapshot, &shapes, DEFAULT, &resources);
        if !in_place {
            validator.leaves.fill(false);
        }
        let results = super::validate_every_focus(&validator, &shapes);
        (results, validator.has_stopped())
    };
    let walked = run(false);
    assert!(walked.1, "the walk stops: {:?}", walked.0);
    assert_eq!(run(true), walked);
}
