//! The status's annotation-property decision ([`by_index`]), kept once per publication: what
//! a read is told against what deciding anew tells, and what the read pays.

use super::cancellation_tests::{MARK_PREFIXES, OFF_ROUTE, commit};
use super::*;
use crate::service::PublicationBasis;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use std::cell::Cell;
use std::path::Path;

thread_local! {
    /// The statement probes this thread's [`by_index`] made: (asserted, `owl:sameAs`).
    static PROBES: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    /// Whether this thread's reads decide the annotation axioms anew, past what their
    /// publication keeps.
    pub(super) static UNKEPT: Cell<bool> = const { Cell::new(false) };
}

/// Counts a probe of [`PROBES`]: an asserted one, or one of `owl:sameAs`.
pub(super) fn probed(asserted: bool) {
    let (a, s) = PROBES.get();
    PROBES.set(if asserted { (a + 1, s) } else { (a, s + 1) });
}

/// `read`'s result and the probes [`by_index`] made meanwhile.
fn counted<T>(read: impl FnOnce() -> T) -> (T, (usize, usize)) {
    PROBES.set((0, 0));
    let result = read();
    (result, PROBES.get())
}

/// `read` with the publication's kept decision unread: the decision made anew.
fn unkept<T>(read: impl FnOnce() -> T) -> T {
    UNKEPT.set(true);
    let result = read();
    UNKEPT.set(false);
    result
}

/// An annotation property with an axiom: a domain.
const AXIOM: &str = ":d a owl:AnnotationProperty ; rdfs:domain :Pet . ";

/// Whether `decided` ([`by_index`]) names [`AXIOM`]'s property.
fn names_the_axiom(decided: &Option<Option<String>>) -> bool {
    let named = "<urn:test:d> has annotation-property axioms";
    matches!(decided, Some(Some(why)) if why.starts_with(named))
}

fn pipeline(store: &Arc<StoreService>, mode: ReasoningMode) -> crate::MutationPipeline {
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(mode));
    crate::MutationPipeline::new(Arc::clone(store), Arc::new(reasoner))
}

/// A reader of the default graph, told the inferred statements its graphs derive.
fn reader_by_support() -> Arc<nrese_sparql::GraphAccess> {
    Arc::new(nrese_sparql::GraphAccess {
        patterns: nrese_sparql::GraphPatterns {
            default_graph: true,
            ..nrese_sparql::GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..nrese_sparql::GraphAccess::default()
    })
}

/// W1's store (contract A §6.2), under `owl2-dl`: `:Dog` a class and an individual, an
/// instance of `:Species`; `:Canis` an individual; in the graph `:g`, which
/// [`reader_by_support`] doesn't read, `:f` a functional property with `:x :f :Dog , :Canis`,
/// from which the rules derive `:Dog owl:sameAs :Canis`; and `extra`. Its record says nothing
/// was left out. The committed snapshot, and that reader's view of it, which keeps the
/// publication's state and asserted statements but not the equality.
fn w1(extra: &str) -> (Arc<StoreService>, Snapshot, Snapshot) {
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    commit(
        &pipeline(&store, ReasoningMode::Owl2Dl),
        &format!(
            "INSERT DATA {{ {OFF_ROUTE}:Dog a owl:Class , :Species . :Species a owl:Class . \
             :Canis a owl:NamedIndividual . :rex a :Dog . {extra} GRAPH :g {{ :f a \
             owl:ObjectProperty , owl:FunctionalProperty . :x :f :Dog , :Canis . }} }}"
        ),
    );
    let full = store.engine().snapshot();
    PublicationBasis::record_left_out(&full, None);
    let support = (store.read_snapshot(Some(&reader_by_support()))).expect("the reader's view");
    let setup = [
        (
            "nothing left out",
            PublicationBasis::left_out(&full) == Some(None),
        ),
        ("the snapshot equates two terms", equal_terms(&full, None)),
        ("the reader's view doesn't", !equal_terms(&support, None)),
        ("the view is published", support.shared_state().is_some()),
        (
            "the view's statements",
            support.asserted_identity() == full.asserted_identity(),
        ),
    ];
    let unmet: Vec<_> = setup.iter().filter(|(_, held)| !held).collect();
    assert!(unmet.is_empty(), "W1's setup unmet: {unmet:?}");
    (store, full, support)
}

/// Spec (contract A §6.5, the owner's bar item 9: a status pays per read only for what depends
/// on that read): after a publication's first read, the indexes' decision of a read makes no
/// asserted probe and at most one of `owl:sameAs`, whichever reader read first: a reader of
/// every graph, or a reader by support (a slot stuck on a wrong first filler would probe on).
/// W1's store, with and without an annotation-property axiom.
#[test]
fn after_a_publications_first_read_its_reads_probe_no_asserted_statement() {
    let mut wrong = Vec::new();
    for (data, extra) in [("no axiom", ""), ("an axiom", AXIOM)] {
        for first in ["every graph", "by support"] {
            let (store, full, support) = w1(extra);
            let read = |by_support: bool| match by_support {
                true => Revision::View {
                    base: &full,
                    snapshot: &support,
                    facts: None,
                    memory: None,
                },
                false => Revision::Committed(&full),
            };
            let order = [
                first == "by support",
                first != "by support",
                first == "by support",
            ];
            let probes: Vec<_> = order
                .into_iter()
                .map(|by_support| counted(|| reads_differently(&store, read(by_support))).1)
                .collect();
            let filled = probes[0].0 > 0;
            if !filled
                || probes[1..]
                    .iter()
                    .any(|&(asserted, same)| asserted > 0 || same > 1)
            {
                wrong.push(format!(
                    "{data}, read first by {first}: (asserted, owl:sameAs) probes {probes:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (contract A §6.2, W1): an equality derived only from a graph the reader by support
/// can't read, a punned class name and a clean record. A reader of every graph is told the
/// pun (`by_ontology`); the reader by support, who sees no equality, is told no mark; and
/// either order of the two reads tells each what deciding anew tells.
#[test]
fn a_reader_by_support_and_a_reader_of_every_graph_are_each_told_their_own_mark() {
    let pun =
        "<urn:test:Dog> is a class, datatype or property name and an individual equal to another";
    let mut wrong = Vec::new();
    for first in ["by support", "every graph"] {
        let (store, full, support) = w1("");
        let by_support = Revision::View {
            base: &full,
            snapshot: &support,
            facts: None,
            memory: None,
        };
        let every_graph = Revision::Committed(&full);
        let order = match first {
            "by support" => [by_support, every_graph],
            _ => [every_graph, by_support],
        };
        let told: Vec<_> = order.map(|at| reads_differently(&store, at)).into();
        let anew: Vec<_> = unkept(|| order.map(|at| reads_differently(&store, at))).into();
        let (support_told, full_told) = match first {
            "by support" => (&told[0], &told[1]),
            _ => (&told[1], &told[0]),
        };
        let right = support_told.is_none()
            && full_told.as_ref().is_some_and(|why| why.starts_with(pun))
            && told == anew;
        if !right {
            wrong.push(format!(
                "read first by {first}: told {told:?}, anew {anew:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (contract A §6.3; `AssertedIdentity`: a transaction's pending state has one of its
/// own): a pending state that adds an annotation-property axiom over a publication without one
/// is told the axiom, and the publication isn't, in either order: the pending read neither
/// leaves its decision for the publication's reads nor takes theirs. For a writer's pending
/// state and a private one.
#[test]
fn a_pending_state_neither_keeps_nor_takes_its_publications_decision() {
    use nrese_rdf::{GraphName, NamedNode, Quad};
    let iri = |i: &str| NamedNode::new_unchecked(i);
    let quads = [
        (
            "urn:test:d",
            RDF_TYPE,
            "http://www.w3.org/2002/07/owl#AnnotationProperty",
        ),
        (
            "urn:test:d",
            "http://www.w3.org/2000/01/rdf-schema#domain",
            "urn:test:Pet",
        ),
    ]
    .map(|(s, p, o)| Quad::new(iri(s), iri(p), iri(o), GraphName::DefaultGraph));
    let mut wrong = Vec::new();
    for state in ["a writer's", "a private"] {
        let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
        commit(
            &pipeline(&store, ReasoningMode::Owl2Dl),
            &format!("INSERT DATA {{ {OFF_ROUTE} }}"),
        );
        let snapshot = store.engine().snapshot();
        let pending = match state {
            "a writer's" => {
                let mut tx = store.engine().transaction();
                for quad in &quads {
                    tx.try_insert(quad.as_ref()).unwrap();
                }
                tx.pending_snapshot()
            }
            _ => {
                let budget = Arc::new(nrese_exec::Budget::unlimited());
                let mut tx = store.engine().speculative(budget);
                for quad in &quads {
                    tx.try_insert(quad.as_ref()).unwrap();
                }
                tx.pending_snapshot().unwrap()
            }
        };
        let at = Revision::Pending {
            base: &snapshot,
            snapshot: &pending,
            deletes: false,
            cancel: &CancellationToken::new(),
            facts: None,
            memory: None,
        };
        let read = |at: Revision<'_>| {
            let told = reads_differently(&store, at);
            (names_the_axiom(&by_index(at.snapshot())), told.is_some())
        };
        // (pending, committed, pending): (the indexes name the axiom, a mark)
        let reads = [read(at), read(Revision::Committed(&snapshot)), read(at)];
        if reads != [(true, true), (false, false), (true, true)] {
            wrong.push(format!("{state} pending state: {reads:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "(pending, committed, pending): (the indexes name the axiom, a mark): {wrong:#?}"
    );
}

/// Spec (contract A §3.5, the DL lead's C2: what the reader left out is told first, also when
/// recorded after the ontology's mark was kept): a store reopened without a record, read once
/// (its mark kept: none), then told a part left out, is told that part on its next read,
/// as deciding anew tells it.
#[test]
fn a_part_left_out_recorded_after_the_kept_mark_is_told_first() {
    let dir = tempfile::tempdir().expect("store directory");
    let config = crate::StoreConfig::on_disk(dir.path());
    let store = Arc::new(StoreService::new(config.clone()).unwrap());
    commit(
        &pipeline(&store, ReasoningMode::Owl2Dl),
        &format!("INSERT DATA {{ {OFF_ROUTE}:Pet a owl:Class . }}"),
    );
    drop(store);
    let store = StoreService::new(config).expect("reopened");
    store.use_dl(true, false);
    let snapshot = store.engine().snapshot();
    assert!(
        PublicationBasis::left_out(&snapshot).is_none(),
        "setup: a record"
    );
    let at = Revision::Committed(&snapshot);
    let first = reads_differently(&store, at);
    let kept = PublicationBasis::of(&snapshot).map(|b| b.omission.lock().unwrap().clone());
    assert_eq!(
        (&first, kept),
        (&None, Some(Some(None))),
        "setup: the kept mark"
    );
    let part = "a part the reader left out";
    PublicationBasis::record_left_out(&snapshot, Some(part.to_owned()));
    let told = (
        reads_differently(&store, at),
        unkept(|| reads_differently(&store, at)),
    );
    assert_eq!(
        told,
        (Some(part.to_owned()), Some(part.to_owned())),
        "(told, anew)"
    );
}

/// Writes `turtle` (with [`MARK_PREFIXES`]'s names) to a file and adds it to `store`'s
/// default graph, strictly.
fn load(store: &StoreService, turtle: &str) -> crate::StoreResult<()> {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("data.ttl");
    let prefixes = MARK_PREFIXES
        .replace("PREFIX", "@prefix")
        .replace("> ", "> . ");
    std::fs::write(&file, format!("{prefixes}\n{turtle}")).expect("file");
    store
        .bulk_load(&crate::BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: crate::GraphTarget::DefaultGraph,
            invalid: Some(crate::InvalidStatements::Strict),
        })
        .map(|_| ())
}

/// The events of contract A §6.1, each on a store in `dir` read before it, the publication's
/// decision kept: the store after the event, and whether the event leaves [`AXIOM`]; `Err` if
/// its setup didn't hold.
fn after(event: &str, dir: &Path) -> Result<(Arc<StoreService>, bool), String> {
    let open = || Arc::new(StoreService::new(crate::StoreConfig::on_disk(dir)).unwrap());
    let read = |store: &StoreService| {
        let snapshot = store.engine().snapshot();
        reads_differently(store, Revision::Committed(&snapshot));
    };
    // Commits [`OFF_ROUTE`], with [`AXIOM`] or without, under `owl2-dl`, and reads it.
    let started = |axiom: bool| {
        let store = open();
        let dl = pipeline(&store, ReasoningMode::Owl2Dl);
        let axiom = if axiom { AXIOM } else { "" };
        commit(&dl, &format!("INSERT DATA {{ {OFF_ROUTE}{axiom} }}"));
        read(&store);
        (store, dl)
    };
    let add = format!("INSERT DATA {{ {AXIOM} }}");
    let rules = || {
        let config = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl);
        config.materialised_program().expect("owl2-dl's closure")
    };
    let left = match event {
        "a commit adds the axiom" => {
            let (store, dl) = started(false);
            commit(&dl, &add);
            (store, true)
        }
        "a commit without maintained inference adds it" => {
            let (store, _) = started(false);
            commit(&pipeline(&store, ReasoningMode::Disabled), &add);
            (store, true)
        }
        "a commit removes it" => {
            let (store, dl) = started(true);
            commit(&dl, "DELETE DATA { :d rdfs:domain :Pet . }");
            (store, false)
        }
        "a rematerialisation" => {
            let (store, _) = started(true);
            store.rematerialise(rules()).unwrap();
            (store, true)
        }
        "a mode switch" => {
            let (store, _) = started(true);
            store.use_dl(false, false);
            store.use_dl(true, false);
            (store, true)
        }
        "a QL setting change" => {
            let (store, _) = started(true);
            store.set_ql_rewriting(crate::QlRewritingMode::On);
            (store, true)
        }
        "a restart" => {
            drop(started(true));
            let store = open();
            store.use_dl(true, false);
            (store, true)
        }
        "a load adds it" => {
            let (store, _) = started(false);
            load(&store, AXIOM).map_err(|e| format!("not loaded: {e}"))?;
            (store, true)
        }
        "a failed load" => {
            let (store, _) = started(false);
            if load(&store, &format!("{AXIOM} :a :b .")).is_ok() {
                return Err("the load of a broken file succeeded".into());
            }
            (store, false)
        }
        "a no-op load" => {
            let (store, _) = started(true);
            load(&store, AXIOM).map_err(|e| format!("not loaded: {e}"))?;
            (store, true)
        }
        "quarantine, a repair commit and revalidation" => {
            let store = open();
            let dl = pipeline(&store, ReasoningMode::Owl2Dl);
            load(
                &store,
                &format!(":Pet a owl:Class . :a a owl:Nothing . {AXIOM}"),
            )
            .map_err(|e| format!("not loaded: {e}"))?;
            store.rematerialise(rules()).unwrap();
            if !store.is_quarantined() {
                return Err(format!("not in quarantine: {:?}", store.consistency()));
            }
            read(&store);
            commit(
                &dl,
                "DELETE DATA { :a a owl:Nothing . :d rdfs:domain :Pet . }",
            );
            (store, false)
        }
        other => unreachable!("{other}"),
    };
    Ok(left)
}

/// Spec (contract A §6.1; R6, a cache's oracle is the read with it off): after each event that
/// publishes a new version or keeps one, a reader of every graph and a reader by support,
/// each read twice, are told what deciding anew tells, and the indexes name [`AXIOM`] exactly
/// where the event leaves it.
#[test]
fn a_kept_decision_is_told_as_deciding_anew_tells_after_each_event() {
    let events = [
        "a commit adds the axiom",
        "a commit without maintained inference adds it",
        "a commit removes it",
        "a rematerialisation",
        "a mode switch",
        "a QL setting change",
        "a restart",
        "a load adds it",
        "a failed load",
        "a no-op load",
        "quarantine, a repair commit and revalidation",
    ];
    let (mut wrong, mut unmet, mut refused) = (Vec::new(), Vec::new(), Vec::new());
    for event in events {
        let dir = tempfile::tempdir().expect("store directory");
        let (store, axiom) = match after(event, dir.path()) {
            Ok(after) => after,
            Err(why) => {
                unmet.push(format!("{event}: {why}"));
                continue;
            }
        };
        let full = store.engine().snapshot();
        // Where nothing vouches that the inferred statements are the rules' closure, the store
        // refuses the reader by support its view (`StoreError::NotRematerialised`): it is told
        // no status, and only the reader of every graph reads.
        let support = match store.read_snapshot(Some(&reader_by_support())) {
            Ok(view) => Some(view),
            Err(crate::StoreError::NotRematerialised { .. }) => {
                refused.push(event);
                None
            }
            Err(other) => panic!("{event}: the reader's view: {other}"),
        };
        let by_support = support.as_ref().map(|snapshot| Revision::View {
            base: &full,
            snapshot,
            facts: None,
            memory: None,
        });
        let reads = [
            ("every graph", Some(Revision::Committed(&full))),
            ("by support", by_support),
        ];
        for (reader, at) in reads.into_iter().filter_map(|(r, at)| Some((r, at?))) {
            let read = || (by_index(at.snapshot()), reads_differently(&store, at));
            let (told, again, anew) = (read(), read(), unkept(read));
            if told != anew || again != anew || names_the_axiom(&told.0) != axiom {
                wrong.push(format!(
                    "{event}, {reader}: told {told:?}, again {again:?}, anew {anew:?}, the axiom \
                     left {axiom}"
                ));
            }
        }
    }
    eprintln!("the reader by support refused its view after: {refused:?}");
    assert!(
        wrong.is_empty() && unmet.is_empty() && !refused.contains(&"a commit adds the axiom"),
        "wrong: {wrong:#?}\nunmet: {unmet:#?}\nthe reader by support refused after: {refused:?}"
    );
}

/// Spec (docs/spec/reasoning-semantics.md: an answer isn't `complete` while a list axiom is left
/// out): a version still held that leaves none out says so after a later commit that does, first
/// asked then, and so does a reader's view of it.
#[test]
fn a_held_version_isnt_told_of_a_list_a_later_commit_leaves_out() {
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    let writes = pipeline(&store, ReasoningMode::Owl2Rl);
    commit(&writes, "INSERT DATA { :rex :p :b }");
    let held = store.engine().snapshot();
    let view = store.read_snapshot(Some(&reader_by_support())).unwrap();
    commit(
        &writes,
        "INSERT DATA { :q owl:propertyChainAxiom _:l . \
         _:l <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> :r }",
    );
    let latest = store.engine().snapshot();
    let told = [(&held, &held), (&held, &view), (&latest, &latest)]
        .map(|read| list_left_out(&store, read, None));
    assert_eq!(told, [false, false, true], "held, a view of it, the latest");
}

/// Spec: an answer kept with a version is one read to its end. What a snapshot with a read
/// budget works out, which the budget may have cut off, is told to that snapshot alone,
/// whichever asks first; it takes no kept answer either.
#[test]
fn a_snapshot_with_a_read_budget_neither_leaves_nor_takes_a_kept_answer() {
    for budgeted_first in [true, false] {
        let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
        commit(
            &pipeline(&store, ReasoningMode::Owl2Rl),
            "INSERT DATA { :rex a :Dog }",
        );
        let version = store.engine().snapshot();
        let budget = Arc::new(nrese_exec::Budget::unlimited());
        let budgeted = version.reading_within(budget).expect("room for its state");
        let ask = |snapshot: &Snapshot, answer: &'static str| {
            let facts = facts_of(snapshot, None);
            once(&facts.key_without_property, || Some(answer.to_owned()))
        };
        if budgeted_first {
            assert_eq!(ask(&budgeted, "cut off").as_deref(), Some("cut off"));
        }
        assert_eq!(ask(&version, "whole").as_deref(), Some("whole"));
        assert_eq!(ask(&budgeted, "its own").as_deref(), Some("its own"));
        let kept = ask(&version, "asked again");
        assert_eq!(
            kept.as_deref(),
            Some("whole"),
            "the version's answer is kept"
        );
    }
}

/// Spec (contract A §6.5: a status pays per read only for what depends on that read): a property
/// the first of 1,000 ontology headers states is sought in no other, and only a walk to the last
/// is kept with the version, for the next.
#[cfg(debug_assertions)]
#[test]
fn a_header_property_is_sought_no_further_than_the_header_that_states_it() {
    use nrese_engine::witness::{Site, get};
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    let mut data = ":a owl:sameAs :b . :x :plain :y . ".to_owned();
    for i in 0..1_000 {
        data += &format!(":o{i} a owl:Ontology ; :by{i} :someone . ");
    }
    let insert = format!("INSERT DATA {{ {data} }}");
    commit(&pipeline(&store, ReasoningMode::Owl2Rl), &insert);
    let version = store.engine().snapshot();
    let read = |property: &str| {
        let before = get(Site::ScanSteps);
        let read = [Some(format!("urn:test:{property}"))];
        let told = copied(&version, None, &read).is_some();
        (told, get(Site::ScanSteps) - before)
    };
    // By the order of the walk, which the store's ids decide.
    let first = header_properties(&version, None).next().unwrap();
    let first = version.decode(first).unwrap().to_string();
    let first = first
        .trim_matches(['<', '>'])
        .trim_start_matches("urn:test:");
    let kept = || facts_of(&version, None).headers.get().is_some();
    let (told, steps) = read(first);
    assert!(
        told && steps <= 20 && !kept(),
        "the first's: {told}, {steps}"
    );
    let (told, steps) = read("plain");
    assert!(
        !told && steps >= 1_000 && kept(),
        "an ordinary one: {told}, {steps}"
    );
    let (told, steps) = read("plain");
    assert!(!told && steps <= 20, "again: {told}, {steps}");
}
