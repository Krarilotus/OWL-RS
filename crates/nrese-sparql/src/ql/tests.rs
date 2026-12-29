use super::*;
use crate::{GraphPatterns, QueryOptions, QueryResults, evaluate_query, plan_query};
use nrese_engine::{EncodedQuad, Engine, EngineConfig, InferredSubset};
use nrese_rdf::{GraphName, NamedNode, Quad};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql_syntax::SparqlParser;

const EX: &str = "http://example.org/";
const SCHEMA: &str = "@prefix : <http://example.org/> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix owl: <http://www.w3.org/2002/07/owl#> .
    :Employee rdfs:subClassOf _:restriction .
    _:restriction a owl:Restriction ; owl:onProperty :worksFor ;
        owl:someValuesFrom :Organisation .
    :ann a :Employee .";

fn engine(data: &str) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let text = format!("{SCHEMA} {data}");
    let mut tx = engine.transaction();
    for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
        tx.insert(q.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine
}

fn quad(s: &str, p: &str, o: &str) -> Quad {
    Quad::new(
        NamedNode::new_unchecked(format!("{EX}{s}")),
        NamedNode::new_unchecked(p),
        NamedNode::new_unchecked(format!("{EX}{o}")),
        GraphName::DefaultGraph,
    )
}

fn options() -> QueryOptions {
    QueryOptions {
        ql: Some(Arc::new(QlRewriting::new(Closure { lists: true }))),
        ..QueryOptions::default()
    }
}

fn replace_role(tx: &mut nrese_engine::Transaction<'_>) {
    let predicate = tx
        .lookup(NamedNodeRef::new_unchecked(&format!("{OWL}onProperty")).into())
        .unwrap();
    let original = tx
        .quads_for_pattern(&QuadPattern {
            predicate: Some(predicate),
            ..QuadPattern::all()
        })
        .next()
        .unwrap();
    let mut replacement = tx.decode_quad(original).unwrap();
    replacement.object = NamedNode::new_unchecked(format!("{EX}knows")).into();
    assert!(tx.remove_encoded(original));
    tx.insert(replacement.as_ref());
}

fn check(snapshot: &Snapshot, options: &QueryOptions, expected: &[&str]) -> QlReport {
    let query = SparqlParser::new()
        .parse_query("SELECT ?x WHERE { ?x <http://example.org/worksFor> ?y }")
        .unwrap();
    let report = plan_query(snapshot, &query, options).unwrap().ql.unwrap();
    let QueryResults::Solutions(rows) = evaluate_query(snapshot, &query, options).unwrap() else {
        panic!("solutions expected");
    };
    let mut got: Vec<_> = rows
        .map(|row| row.unwrap().get("x").unwrap().to_string())
        .collect();
    got.sort();
    assert_eq!(got, expected);
    report
}

#[test]
fn equal_count_pending_schema_replacements_and_rollback_use_their_own_tbox() {
    let engine = engine("");
    let options = options();
    let base = engine.snapshot();
    check(&base, &options, &["<http://example.org/ann>"]);
    let mut tx = engine.transaction();
    replace_role(&mut tx);
    let pending = tx.pending_snapshot();
    assert_eq!(
        (base.revision(), base.len()),
        (pending.revision(), pending.len())
    );
    check(&pending, &options, &[]);
    drop(tx);
    check(&engine.snapshot(), &options, &["<http://example.org/ann>"]);
}

#[test]
fn equal_count_pending_witness_replacements_and_rollback_keep_the_published_probes() {
    let engine = engine(":ann :worksFor :acme .");
    let options = options();
    let base = engine.snapshot();
    let report = check(&base, &options, &["<http://example.org/ann>"]);
    assert_eq!((report.patterns, report.realised, report.checks), (0, 1, 1));
    let mut tx = engine.transaction();
    tx.remove(quad("ann", &format!("{EX}worksFor"), "acme").as_ref());
    tx.insert(quad("ann", &format!("{EX}knows"), "acme").as_ref());
    let pending = tx.pending_snapshot();
    assert_eq!(
        (base.revision(), base.len()),
        (pending.revision(), pending.len())
    );
    let report = check(&pending, &options, &["<http://example.org/ann>"]);
    assert_eq!((report.patterns, report.realised, report.checks), (1, 0, 1));
    drop(tx);
    // The pending read left the published probes unchanged, so the published snapshot's own probe
    // still answers: no check is asked again.
    let report = check(&engine.snapshot(), &options, &["<http://example.org/ann>"]);
    assert_eq!((report.patterns, report.realised, report.checks), (0, 1, 0));
    let report = check(&engine.snapshot(), &options, &["<http://example.org/ann>"]);
    assert_eq!((report.realised, report.checks), (1, 0));
}

/// Each entry the rewriting keeps for other operations: its key, the asserted
/// state its memberships were read at, and its TBox.
fn kept_entries(ql: &QlRewriting) -> Vec<(SnapshotIdentity, AssertedIdentity, *const Tbox)> {
    let cached = ql.cached.lock().unwrap();
    cached
        .iter()
        .map(|c| (c.key, c.members.at, Arc::as_ptr(&c.tbox)))
        .collect()
}

/// The probes the rewriting keeps for other operations: the view they were
/// asked of, and each probe with its truth value.
fn kept_probes(ql: &QlRewriting) -> (Option<SnapshotIdentity>, ProbeAnswers) {
    let realised = ql.realised.lock().unwrap();
    (realised.0, realised.1.all())
}

/// Rewriting options with `ql`, sharing its state.
fn sharing(ql: &Arc<QlRewriting>) -> QueryOptions {
    QueryOptions {
        ql: Some(Arc::clone(ql)),
        ..QueryOptions::default()
    }
}

/// The schema's restriction, as the store holds it.
fn restriction(snapshot: &Snapshot) -> TermId {
    let on = iri(snapshot, OWL, "onProperty").unwrap();
    snapshot
        .quads_for_pattern_in(
            ReadModel::Asserted,
            &QuadPattern {
                subject: None,
                predicate: Some(on),
                object: None,
                graph: GraphSelector::Any,
            },
        )
        .next()
        .unwrap()
        .subject
}

/// The statement that `s` is in `class`, by ids the store has.
fn membership(snapshot: &Snapshot, s: &str, class: TermId) -> EncodedQuad {
    EncodedQuad {
        subject: snapshot
            .lookup(NamedNodeRef::new_unchecked(&format!("{EX}{s}")).into())
            .unwrap(),
        predicate: iri(snapshot, RDF, "type").unwrap(),
        object: class,
        graph: TermId::DEFAULT_GRAPH,
    }
}

/// The snapshots no commit published that `changes` (each added or removed, by ids the
/// store has) make over the latest: a writer's pending one, its canonical view, a
/// speculative one and a private one. None has a
/// `SharedState`.
fn unpublished(engine: &Engine, changes: &[(EncodedQuad, bool)]) -> Vec<(&'static str, Snapshot)> {
    let apply = |tx: &mut nrese_engine::Transaction<'_>| {
        for &(quad, added) in changes {
            match added {
                true => tx.insert_encoded(quad),
                false => tx.remove_encoded(quad),
            };
        }
    };
    let mut out = Vec::new();
    let mut tx = engine.transaction();
    apply(&mut tx);
    let pending = tx.pending_snapshot();
    drop(tx);
    out.push((
        "the canonical view of a pending",
        pending.with_canonical_equality(),
    ));
    out.push(("a pending", pending));
    // The old shared speculative kind, one of the unpublished snapshots, until V1b removes it.
    #[allow(clippy::disallowed_methods)]
    let mut tx = engine.speculative_shared();
    apply(&mut tx);
    out.push(("a speculative", tx.pending_snapshot()));
    drop(tx);
    let budget = Arc::new(nrese_exec::Budget::unlimited());
    let mut tx = engine.speculative_over(&engine.snapshot(), budget).unwrap();
    for &(quad, added) in changes {
        match added {
            true => tx.try_insert_encoded(quad).unwrap(),
            false => tx.try_remove_encoded(quad).unwrap(),
        };
    }
    out.push(("a private", tx.pending_snapshot().unwrap()));
    for (name, snapshot) in &out {
        assert!(
            snapshot.shared_state().is_none(),
            "{name} snapshot is published"
        );
    }
    out
}

/// Published-only admission, the TBox family (dictionary 3.3, G1): a snapshot no commit published whose
/// restriction gains a member reads its own schema, answering as a fresh rewriting does,
/// and leaves the kept entry as it found it. The next published read is the kept TBox,
/// with no membership scanned.
#[test]
fn unpublished_schema_reads_leave_the_kept_tbox() {
    let engine = engine("");
    let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
    let options = sharing(&ql);
    let published = engine.snapshot();
    let expected = ["<http://example.org/ann>"];
    check(&published, &options, &expected);
    let before = kept_entries(&ql);
    let gains = membership(&published, "ann", restriction(&published));
    // A version keeps what any rewriting reads of it (dictionary 3.0c), so the fresh
    // rewriting reads equal snapshots of versions of their own.
    let alike = unpublished(&engine, &[(gains, true)]);
    for ((name, snapshot), (_, same)) in unpublished(&engine, &[(gains, true)]).iter().zip(&alike) {
        let fresh = sharing(&Arc::new(QlRewriting::new(Closure { lists: true })));
        let own = check(same, &fresh, &expected);
        assert_eq!(check(snapshot, &options, &expected), own, "{name} snapshot");
        assert_eq!(kept_entries(&ql), before, "{name} snapshot");
    }
    MEMBER_SCANS.set(0);
    check(&published, &options, &expected);
    assert_eq!((kept_entries(&ql), MEMBER_SCANS.get()), (before, 0));
}

/// Published-only admission, the memberships family (G2): snapshots no commit published leave
/// the kept TBox's key and memberships as they were. They reuse the kept TBox where every
/// expression is present as it holds it (a member gained, whichever its id, no change, or
/// the only member swapped for another), and compile their own where one isn't (the only
/// member removed). The next published read scans no membership.
#[test]
fn unpublished_membership_reads_leave_the_kept_memberships() {
    // `:ann`, the schema's, has a lower id than `:m0`; `:zed`, interned after it, a higher.
    let engine = engine(":m0 a _:restriction . :zed :knows :m0 .");
    let ql = QlRewriting::new(Closure { lists: true });
    let published = engine.snapshot();
    let original = ql.tbox(&published, None);
    let before = kept_entries(&ql);
    let class = restriction(&published);
    let [lower, higher, only] = ["ann", "zed", "m0"].map(|s| membership(&published, s, class));
    for (changes, reuses) in [
        (&[(higher, true)][..], true),
        (&[][..], true),
        (&[(lower, true)][..], true),
        (&[(higher, true), (only, false)][..], true),
        (&[(only, false)][..], false),
    ] {
        for (name, snapshot) in unpublished(&engine, changes) {
            let tbox = ql.tbox(&snapshot, None);
            assert_eq!(
                Arc::ptr_eq(&original, &tbox),
                reuses,
                "{name} snapshot, {changes:?}"
            );
            assert_eq!(kept_entries(&ql), before, "{name} snapshot, {changes:?}");
        }
    }
    MEMBER_SCANS.set(0);
    assert!(Arc::ptr_eq(&original, &ql.tbox(&published, None)));
    assert_eq!((kept_entries(&ql), MEMBER_SCANS.get()), (before, 0));
}

/// Published-only admission, the probes family (G3): a probe asked of a snapshot no commit published is
/// answered from that snapshot's data and kept by its own version alone (dictionary 3.0c),
/// so asked again of the same snapshot it is answered without a check; the
/// published view's probes stay and answer it again. A probe the budget leaves unasked
/// keeps no truth value.
#[test]
fn unpublished_probes_are_kept_by_their_own_version_alone() {
    let engine = engine(":ann :worksFor :acme .");
    let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
    let options = sharing(&ql);
    let published = engine.snapshot();
    let expected = ["<http://example.org/ann>"];
    let report = check(&published, &options, &expected);
    assert_eq!((report.realised, report.checks), (1, 1));
    let before = kept_probes(&ql);
    assert!(!before.1.is_empty());
    let id = |s: &str| {
        published
            .lookup(NamedNodeRef::new_unchecked(&format!("{EX}{s}")).into())
            .unwrap()
    };
    let witness = EncodedQuad {
        subject: id("ann"),
        predicate: id("worksFor"),
        object: id("acme"),
        graph: TermId::DEFAULT_GRAPH,
    };
    let unasked = || {
        Arc::new(
            QlRewriting::new(Closure { lists: true }).with_limits(Limits {
                checks: 0,
                ..Limits::default()
            }),
        )
    };
    for (name, snapshot) in unpublished(&engine, &[(witness, false)]) {
        // Left unasked first, the version keeps nothing, so the next asks it.
        let report = check(&snapshot, &sharing(&unasked()), &expected);
        assert_eq!(report.checks, 0, "{name} snapshot, unasked");
        for (ask, checks) in [(0, 1), (1, 0)] {
            let report = check(&snapshot, &options, &expected);
            assert_eq!(
                (report.realised, report.checks),
                (0, checks),
                "{name} snapshot, ask {ask}"
            );
        }
        assert_eq!(kept_probes(&ql), before, "{name} snapshot");
    }
    let report = check(&published, &options, &expected);
    assert_eq!((report.realised, report.checks), (1, 0));
    let unasked = unasked();
    check(&published, &sharing(&unasked), &expected);
    assert!(kept_probes(&unasked).1.is_empty());
}

/// Dictionary 3.0c: a pending snapshot read again, as a store session's is,
/// reads its schema once. Its first read compiles, or reuses a published TBox its schema
/// matches; later reads of it scan no membership and give the same TBox, and the store's
/// shared entries stay as they were. A new pending snapshot is a new version, read afresh.
#[test]
fn a_retained_pending_snapshot_reads_its_schema_once() {
    for (data, gains, reuses) in [
        // The memberless restriction gains a member: its own TBox.
        ("", "ann", false),
        // The restriction has one and gains one with a lower id (`:ann`, the schema's), or a
        // higher (`:zed`, interned after `:m0`): present as before, the published TBox.
        (":m0 a _:restriction .", "ann", true),
        (":m0 a _:restriction . :zed :knows :m0 .", "zed", true),
    ] {
        let engine = engine(data);
        let ql = QlRewriting::new(Closure { lists: true });
        let published = engine.snapshot();
        let original = ql.tbox(&published, None);
        let before = kept_entries(&ql);
        let member = membership(&published, gains, restriction(&published));
        let mut tx = engine.transaction();
        tx.insert_encoded(member);
        let pending = tx.pending_snapshot();
        let first = ql.tbox(&pending, None);
        assert_eq!(Arc::ptr_eq(&original, &first), reuses, "{data:?}");
        for read in 0..3 {
            MEMBER_SCANS.set(0);
            let again = ql.tbox(&pending, None);
            assert!(Arc::ptr_eq(&first, &again), "{data:?}, read {read}");
            assert_eq!(MEMBER_SCANS.get(), 0, "{data:?}, read {read}");
        }
        assert_eq!(kept_entries(&ql), before, "{data:?}");
        MEMBER_SCANS.set(0);
        ql.tbox(&tx.pending_snapshot(), None);
        assert!(MEMBER_SCANS.get() > 0, "{data:?}: a new pending snapshot");
    }
}

/// Dictionary 3.0c's required guard: views of one version with other equality modes (the
/// canonical view of a pending snapshot) share its slot but never an entry. Each reads its
/// own schema once, and answers as a fresh rewriting does.
#[test]
fn views_of_one_version_in_other_equality_modes_keep_their_own_entries() {
    let engine = engine("");
    let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
    let options = sharing(&ql);
    let published = engine.snapshot();
    let member = membership(&published, "ann", restriction(&published));
    let mut tx = engine.transaction();
    tx.insert_encoded(member);
    let pending = tx.pending_snapshot();
    let canonical = pending.with_canonical_equality();
    assert_ne!(canonical.identity(), pending.identity());
    // The fresh rewriting reads equal views of a version of their own.
    let alike = tx.pending_snapshot();
    let alike_canonical = alike.with_canonical_equality();
    let expected = ["<http://example.org/ann>"];
    for (view, same) in [(&pending, &alike), (&canonical, &alike_canonical)] {
        let fresh = sharing(&Arc::new(QlRewriting::new(Closure { lists: true })));
        let own = check(same, &fresh, &expected);
        MEMBER_SCANS.set(0);
        assert_eq!(check(view, &options, &expected), own);
        assert!(MEMBER_SCANS.get() > 0, "the first read of each view");
    }
    for view in [&pending, &canonical, &pending] {
        MEMBER_SCANS.set(0);
        check(view, &options, &expected);
        assert_eq!(MEMBER_SCANS.get(), 0, "a view read again");
    }
}

/// A version's schema is read and compiled with none of QL's locks held (DICT2, 9 Nov): a
/// lock held across a membership build or a compile serialises the version's other views,
/// and deadlocks once that work reaches a pool that can run another read on this thread.
/// The version's entries and the store's are free whenever a pending snapshot's read
/// builds its memberships or compiles; looked at with `try_lock`, so the test can't hang.
#[test]
fn a_versions_schema_is_read_and_compiled_outside_qls_locks() {
    let engine = engine("");
    let published = engine.snapshot();
    let member = membership(&published, "ann", restriction(&published));
    let mut tx = engine.transaction();
    tx.insert_encoded(member);
    let pending = tx.pending_snapshot();
    let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (looked, view, store) = (std::rc::Rc::clone(&seen), pending.clone(), Arc::clone(&ql));
    BUILDING.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let nrese_engine::Admission::Own(own) = view.admission() else {
                panic!("a pending snapshot is unpublished");
            };
            let version = own
                .get::<QlOwn>()
                .is_none_or(|mine| mine.entries.try_lock().is_ok());
            let shared = store.cached.try_lock().is_ok();
            looked.borrow_mut().push((version, shared));
        }))
    });
    let tbox = ql.tbox(&pending, None);
    BUILDING.with(|hook| *hook.borrow_mut() = None);
    let seen = seen.borrow();
    assert!(!seen.is_empty(), "the read built its memberships");
    assert!(
        seen.iter().all(|&(version, shared)| version && shared),
        "locks held (version's, store's) at each build: {seen:?}"
    );
    assert!(Arc::ptr_eq(&tbox, &ql.tbox(&pending, None)));
}

/// What the TBox compiles to depends on the closure, so two rewritings with other closures
/// reading one pending snapshot never get each other's TBox from its version.
#[test]
fn rewritings_with_other_closures_keep_their_own_tboxes_of_a_version() {
    let engine = engine("");
    let published = engine.snapshot();
    let member = membership(&published, "ann", restriction(&published));
    let mut tx = engine.transaction();
    tx.insert_encoded(member);
    let pending = tx.pending_snapshot();
    let rl = QlRewriting::new(Closure { lists: true });
    let ql = QlRewriting::new(Closure { lists: false });
    let on_rl = rl.tbox(&pending, None);
    let on_ql = ql.tbox(&pending, None);
    assert!(!Arc::ptr_eq(&on_rl, &on_ql));
    assert!(Arc::ptr_eq(&on_rl, &rl.tbox(&pending, None)));
    assert!(Arc::ptr_eq(&on_ql, &ql.tbox(&pending, None)));
}

/// A probe asks the default graph the query reads, which the union mode decides:
/// a store's own snapshot and a pending one, read in one mode then the other, each
/// get their answers, whether the probes are the store's or the version's. Here the witness
/// is only in a named graph: in the union it is realised, outside it the rewriting answers.
#[test]
fn probes_are_kept_per_default_graph_mode() {
    let engine = engine("");
    let mut tx = engine.transaction();
    tx.insert(
        Quad::new(
            NamedNode::new_unchecked(format!("{EX}ann")),
            NamedNode::new_unchecked(format!("{EX}worksFor")),
            NamedNode::new_unchecked(format!("{EX}acme")),
            GraphName::NamedNode(NamedNode::new_unchecked(format!("{EX}g"))),
        )
        .as_ref(),
    );
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    tx.insert(quad("bob", &format!("{EX}knows"), "acme").as_ref());
    let pending = tx.pending_snapshot();
    let expected = ["<http://example.org/ann>"];
    for snapshot in [&engine.snapshot(), &pending] {
        let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
        for union in [true, false, true] {
            let options = QueryOptions {
                union_default_graph: union,
                ..sharing(&ql)
            };
            let report = check(snapshot, &options, &expected);
            assert_eq!(report.realised, usize::from(union), "union {union}");
        }
    }
}

/// A probe's answer depends on whether GeoSPARQL relations are computed from the geometries
/// or only read as stated: `ann` intersects `acme` by their points, and
/// states no relation. A published and a pending snapshot, read computing, stated only,
/// then computing again with one rewriting, each answer as a fresh rewriting does on a
/// snapshot of its own; stated only, the existential gives `ann` alone.
#[test]
fn probes_are_kept_per_geosparql_mode() {
    let engine = engine(
        "@prefix geo: <http://www.opengis.net/ont/geosparql#> .
        :Worker rdfs:subClassOf [ a owl:Restriction ; owl:onProperty geo:sfIntersects ;
            owl:someValuesFrom :Site ] .
        :ann a :Worker ; geo:hasGeometry :ga .
        :ga geo:asWKT \"POINT(1 1)\"^^geo:wktLiteral .
        :acme a :Site ; geo:hasGeometry :gb .
        :gb geo:asWKT \"POINT(1 1)\"^^geo:wktLiteral .",
    );
    let query = SparqlParser::new()
        .parse_query(
            "SELECT ?x WHERE { ?x <http://www.opengis.net/ont/geosparql#sfIntersects> ?y }",
        )
        .unwrap();
    let answers = |snapshot: &Snapshot, options: &QueryOptions| {
        let QueryResults::Solutions(rows) = evaluate_query(snapshot, &query, options).unwrap()
        else {
            panic!("solutions expected");
        };
        let mut got: Vec<String> = rows
            .map(|row| row.unwrap().get("x").unwrap().to_string())
            .collect();
        got.sort();
        got.dedup();
        got
    };
    let mut tx = engine.transaction();
    tx.insert(quad("bob", &format!("{EX}knows"), "acme").as_ref());
    let pending = tx.pending_snapshot();
    let published = engine.snapshot();
    for (name, snapshot) in [("published", &published), ("pending", &pending)] {
        let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
        for stated_only in [false, true, false] {
            let options = QueryOptions {
                geosparql_stated_only: stated_only,
                ..sharing(&ql)
            };
            // A fresh rewriting on a snapshot of its own: a pending one is a new version.
            let own = match name {
                "published" => published.clone(),
                _ => tx.pending_snapshot(),
            };
            let fresh = QueryOptions {
                geosparql_stated_only: stated_only,
                ..sharing(&Arc::new(QlRewriting::new(Closure { lists: true })))
            };
            let expected = answers(&own, &fresh);
            if stated_only {
                assert_eq!(expected, ["<http://example.org/ann>"], "{name}");
            }
            assert_eq!(
                answers(snapshot, &options),
                expected,
                "{name}, stated only {stated_only}"
            );
        }
    }
}

/// A mask of a published snapshot is published (dictionary 3.0): changing only its
/// inferred mask, the schema read reuses the kept TBox, and its answers and probes are what
/// a fresh rewriting gives it.
#[test]
fn a_published_mask_reuses_the_tbox_and_answers_as_a_fresh_read() {
    let engine = engine(":ann :worksFor :acme .");
    let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
    let options = sharing(&ql);
    let published = engine.snapshot();
    let expected = ["<http://example.org/ann>"];
    check(&published, &options, &expected);
    let original = ql.tbox(&published, None);
    let mask = published.with_inferred_subset(InferredSubset::Only(Vec::new()));
    assert!(mask.shared_state().is_some());
    assert_ne!(mask.identity(), published.identity());
    let fresh = sharing(&Arc::new(QlRewriting::new(Closure { lists: true })));
    assert_eq!(
        check(&mask, &options, &expected),
        check(&mask, &fresh, &expected)
    );
    assert!(Arc::ptr_eq(&original, &ql.tbox(&mask, None)));
}

/// The probe gate ("QL realised probes"): a reader of some graphs asks no
/// probe of the data, so the store's probes stay as they were.
#[test]
fn graph_restricted_readers_keep_no_probes() {
    let engine = engine(":ann :worksFor :acme .");
    let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
    let options = QueryOptions {
        access: Some(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                default_graph: true,
                ..GraphPatterns::default()
            },
            inferred: true,
            inferred_by_support: true,
            ..GraphAccess::default()
        })),
        ..sharing(&ql)
    };
    let report = check(&engine.snapshot(), &options, &["<http://example.org/ann>"]);
    assert_eq!(report.checks, 0);
    assert_eq!(kept_probes(&ql), (None, Vec::new()));
}

/// A view that adds inferred statements to a published snapshot, as the DL bounds derive
/// them, and its base: in either order of reading, each gets what a fresh
/// rewriting gives it.
/// - Their TBoxes may be one: what the TBox reads (the core, the memberships, the equality
///   probe) is asserted only (`read_core`, `member_of`, `has_equality`).
/// - Their probes ask the materialised data, which differs (here the witness is only in the
///   view), so they're kept apart by the view's identity (`realised`'s lookup).
#[test]
// The DL bounds' own constructor (dictionary 3.0b): only they and their tests may call it.
#[allow(clippy::disallowed_methods)]
fn an_added_view_and_its_base_keep_their_own_probes() {
    let engine = engine(":other :knows :acme .");
    let base = engine.snapshot();
    let id = |s: &str| {
        base.lookup(NamedNodeRef::new_unchecked(&format!("{EX}{s}")).into())
            .unwrap()
    };
    let witness = nrese_engine::EncodedTriple {
        subject: id("ann"),
        predicate: id("worksFor"),
        object: id("acme"),
    };
    // The view keeps its base's publication, so it may keep what it reads (3.0b).
    let added = base
        .with_inferred_derived_within(&[witness], &Arc::new(nrese_exec::Budget::unlimited()))
        .unwrap();
    assert!(added.shared_state().is_some());
    assert_ne!(added.identity(), base.identity());
    assert_eq!(added.asserted_identity(), base.asserted_identity());
    let expected = ["<http://example.org/ann>"];
    let fresh = |snapshot: &Snapshot| {
        let report = check(
            snapshot,
            &sharing(&Arc::new(QlRewriting::new(Closure { lists: true }))),
            &expected,
        );
        (report.patterns, report.realised, report.completeness)
    };
    let (on_base, on_added) = (fresh(&base), fresh(&added));
    // The case is one only where the two answer their probes differently.
    assert_ne!(on_base.1, on_added.1);
    for order in [[&base, &added, &base], [&added, &base, &added]] {
        let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
        let options = sharing(&ql);
        for snapshot in order {
            let report = check(snapshot, &options, &expected);
            let own = match snapshot.identity() == base.identity() {
                true => &on_base,
                false => &on_added,
            };
            assert_eq!(
                &(report.patterns, report.realised, report.completeness),
                own
            );
        }
        assert!(Arc::ptr_eq(&ql.tbox(&base, None), &ql.tbox(&added, None)));
    }
}

#[test]
fn equal_count_inferred_masks_do_not_share_realised_witnesses() {
    let engine = engine(":other :knows :acme .");
    let snapshot = engine.snapshot();
    let id = |s: &str| {
        snapshot
            .lookup(NamedNodeRef::new_unchecked(&format!("{EX}{s}")).into())
            .unwrap()
    };
    let edge = |p| EncodedQuad {
        subject: id("ann"),
        predicate: id(p),
        object: id("acme"),
        graph: TermId::DEFAULT_GRAPH,
    };
    let works = edge("worksFor");
    let knows = edge("knows");
    let all = snapshot.with_inferred_added(&[works, knows]);
    let visible = all.with_inferred_subset(InferredSubset::Only(vec![works]));
    let hidden = all.with_inferred_subset(InferredSubset::Only(vec![knows]));
    assert_eq!(
        (visible.revision(), visible.len()),
        (hidden.revision(), hidden.len())
    );
    let options = options();
    assert_eq!(
        check(&visible, &options, &["<http://example.org/ann>"]).realised,
        1
    );
    assert_eq!(
        check(&hidden, &options, &["<http://example.org/ann>"]).realised,
        0
    );
    assert_eq!(
        check(&visible, &options, &["<http://example.org/ann>"]).realised,
        1
    );
}

#[test]
fn unchanged_schema_reuses_the_compiled_tbox_across_views_and_commits() {
    let engine = engine("");
    let ql = QlRewriting::new(Closure { lists: true });
    let original = ql.tbox(&engine.snapshot(), None);
    let mut tx = engine.transaction();
    tx.insert(quad("ann", &format!("{EX}worksFor"), "acme").as_ref());
    assert!(Arc::ptr_eq(
        &original,
        &ql.tbox(&tx.pending_snapshot(), None)
    ));
    tx.commit().unwrap();
    assert!(Arc::ptr_eq(&original, &ql.tbox(&engine.snapshot(), None)));
}

/// What the schema reads of individuals in a class expression is whether it has one: more
/// members of a restriction keep the compiled TBox (P2-C1 timing, 7 Nov: every membership
/// read made each commit's first query 10 ms at 10,000 members).
#[test]
fn more_members_of_a_class_expression_keep_the_compiled_tbox() {
    let engine = engine(":m0 a _:restriction .");
    let ql = QlRewriting::new(Closure { lists: true });
    let original = ql.tbox(&engine.snapshot(), None);
    let snapshot = engine.snapshot();
    // The restriction's own blank node, as the store has it.
    let on = iri(&snapshot, OWL, "onProperty").unwrap();
    let restriction = snapshot
        .quads_for_pattern_in(
            nrese_engine::ReadModel::Asserted,
            &QuadPattern {
                subject: None,
                predicate: Some(on),
                object: None,
                graph: GraphSelector::Any,
            },
        )
        .next()
        .map(|q| snapshot.decode(q.subject).unwrap())
        .unwrap();
    let Term::BlankNode(restriction) = restriction else {
        panic!("{restriction:?}");
    };
    let mut tx = engine.transaction();
    for n in 1..50 {
        tx.insert(
            Quad::new(
                NamedNode::new_unchecked(format!("{EX}m{n}")),
                NamedNode::new_unchecked(format!("{RDF}type")),
                restriction.clone(),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    assert!(Arc::ptr_eq(&original, &ql.tbox(&engine.snapshot(), None)));
}

/// A commit's note keeps the other expressions' memberships for the next schema read
/// (P2-C1, the read loss of 8 Nov: each new snapshot scanned every expression's members).
/// With 20 restrictions, 3 members each:
/// - a noted commit adding a member to one walks that change and scans nothing; an
///   ordinary edge, nothing;
/// - deleting a member while others remain rescans its expression, which stays present,
///   so nothing is compiled; deleting the last ones too: none left, compiled again;
/// - a commit without a note, and a transaction's pending state, rescan every one.
///
/// Each read counts three things: memberships scanned, membership changes walked,
/// membership statements written into a schema. A noted commit walks only its changes,
/// scans an expression they touch only where a member is removed, and writes a schema,
/// every present expression's statement, only where an expression's presence changes
/// (P2-C1 probes, 8 Nov: 188 us a snapshot for the rebuild, 1 us for each touched
/// rescan). Each read's kept schema is compared with a fresh one, statement by statement.
#[test]
fn a_noted_commit_rescans_only_the_memberships_it_touched() {
    let restrictions = 20;
    let mut text = String::from(
        "@prefix : <http://example.org/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .\n",
    );
    for e in 0..restrictions {
        text.push_str(&format!(
            "_:e{e} a owl:Restriction ; owl:onProperty :S{e} ; owl:someValuesFrom :A .\n"
        ));
        for k in 0..3 {
            text.push_str(&format!(":m{e}_{k} a _:e{e} .\n"));
        }
    }
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
        tx.insert(q.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let ql = QlRewriting::new(Closure { lists: false });
    let scans = |snapshot: &Snapshot| {
        for cell in [&MEMBER_SCANS, &EXPRESSIONS_WALKED, &MEMBERS_WRITTEN] {
            cell.set(0);
        }
        ql.tbox(snapshot, None);
        [
            MEMBER_SCANS.get(),
            EXPRESSIONS_WALKED.get(),
            MEMBERS_WRITTEN.get(),
        ]
    };
    let fresh = |snapshot: &Snapshot| schema_statements(snapshot);
    let mut wrong = Vec::new();
    let all = scans(&engine.snapshot());
    if all != [restrictions; 3] {
        wrong.push(format!("first read: {all:?} (scanned, walked, written)"));
    }
    // One restriction's node and its members' statements, as the store has them.
    let snapshot = engine.snapshot();
    let rdf_type = iri(&snapshot, RDF, "type").unwrap();
    let on = iri(&snapshot, OWL, "onProperty").unwrap();
    let node = snapshot
        .quads_for_pattern_in(
            ReadModel::Asserted,
            &QuadPattern {
                subject: None,
                predicate: Some(on),
                object: None,
                graph: GraphSelector::Any,
            },
        )
        .next()
        .unwrap()
        .subject;
    let members: Vec<_> = snapshot
        .quads_for_pattern_in(
            ReadModel::Asserted,
            &QuadPattern {
                subject: None,
                predicate: Some(rdf_type),
                object: Some(node),
                graph: GraphSelector::Any,
            },
        )
        .collect();
    drop(snapshot);
    let decode = |id| engine.snapshot().decode(id).unwrap();
    let Term::BlankNode(blank) = decode(node) else {
        panic!("not a blank node");
    };
    let commit = |change: &dyn Fn(&mut nrese_engine::Transaction<'_>), noted: bool| {
        let mut tx = engine.transaction();
        change(&mut tx);
        let (from, touched) = (tx.base().asserted_identity(), touched_expressions(&tx));
        let summary = tx.commit().unwrap();
        if noted {
            ql.note_commit(from, summary.asserted, touched);
        }
    };
    let mut check = |name: &str, expected: [usize; 3]| {
        let snapshot = engine.snapshot();
        let n = scans(&snapshot);
        let cached = ql.cached.lock().unwrap();
        let read = cached[0].schema(&snapshot);
        drop(cached);
        if n != expected || read != fresh(&snapshot) {
            wrong.push(format!(
                "{name}: {n:?} (expected {expected:?}; scanned, walked, written), fresh: {}",
                read == fresh(&snapshot)
            ));
        }
    };
    let member = |n: &str| {
        Quad::new(
            NamedNode::new_unchecked(format!("{EX}{n}")),
            NamedNode::new_unchecked(format!("{RDF}type")),
            blank.clone(),
            GraphName::DefaultGraph,
        )
    };
    commit(
        &|tx| {
            tx.insert(member("new").as_ref());
        },
        true,
    );
    check("a member added", [0, 1, 0]);
    commit(
        &|tx| {
            tx.insert(quad("ann", &format!("{EX}knows"), "bob").as_ref());
        },
        true,
    );
    check("an edge", [0, 0, 0]);
    commit(
        &|tx| {
            tx.remove_encoded(members[0]);
        },
        true,
    );
    check("a member deleted", [1, 1, 0]);
    commit(
        &|tx| {
            for m in &members[1..] {
                tx.remove_encoded(*m);
            }
            tx.remove(member("new").as_ref());
        },
        true,
    );
    check("every member deleted", [1, 3, restrictions - 1]);
    commit(
        &|tx| {
            tx.insert(member("again").as_ref());
        },
        false,
    );
    check("a commit without a note", [restrictions; 3]);
    let tx = engine.transaction();
    let pending = scans(&tx.pending_snapshot());
    if pending[..2] != [restrictions; 2] {
        wrong.push(format!("pending: {pending:?}"));
    }
    drop(tx);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An engine with `n` restrictions, `_:e0` to `_:e{n-1}`, each with members `:m{e}_0` to
/// `:m{e}_2`.
fn restrictions(n: usize) -> Engine {
    let mut text = String::from(
        "@prefix : <http://example.org/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .\n",
    );
    for e in 0..n {
        text.push_str(&format!(
            "_:e{e} a owl:Restriction ; owl:onProperty :S{e} ; owl:someValuesFrom :A .\n"
        ));
        for k in 0..3 {
            text.push_str(&format!(":m{e}_{k} a _:e{e} .\n"));
        }
    }
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
        tx.insert(q.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// The `rdf:type` statement making `:{name}` a member of `_:e0` ([`restrictions`]), which
/// has members already.
fn member_of_e0(engine: &Engine, name: &str) -> EncodedQuad {
    let snapshot = engine.snapshot();
    let rdf_type = iri(&snapshot, RDF, "type").unwrap();
    let m0 = snapshot
        .lookup(NamedNodeRef::new_unchecked(&format!("{EX}m0_0")).into())
        .unwrap();
    let e0 = snapshot
        .quads_for_pattern_in(
            ReadModel::Asserted,
            &QuadPattern {
                subject: Some(m0),
                predicate: Some(rdf_type),
                object: None,
                graph: GraphSelector::Any,
            },
        )
        .next()
        .unwrap()
        .object;
    let tx = engine.transaction();
    let subject = tx.intern(NamedNodeRef::new_unchecked(&format!("{EX}{name}")).into());
    drop(tx);
    EncodedQuad::new(subject, rdf_type, e0, TermId::DEFAULT_GRAPH)
}

/// A commit that never published leaves the next commit from the same state noted (DUR's
/// condition 5 for `asserted_identity_after`, 8 Nov): a note to a state no snapshot has
/// (a transaction's pending one), then a commit through [`QlRewriting::commit`] adding a
/// member to `_:e0`, present already. Expected: the read after it walks that
/// change and scans nothing, `[0, 1, 0]` (scanned, walked, written), as after any noted
/// commit; without the note it would scan every expression.
#[test]
fn a_note_of_a_commit_that_never_published_leaves_the_next_noted() {
    let engine = restrictions(20);
    let ql = QlRewriting::new(Closure { lists: false });
    ql.tbox(&engine.snapshot(), None);
    let member = member_of_e0(&engine, "new");
    let tx = engine.transaction();
    let (from, never) = (
        tx.base().asserted_identity(),
        tx.pending_snapshot().asserted_identity(),
    );
    drop(tx);
    ql.note_commit(from, never, Some(Vec::new()));
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(member));
    ql.commit(tx).unwrap();
    for cell in [&MEMBER_SCANS, &EXPRESSIONS_WALKED, &MEMBERS_WRITTEN] {
        cell.set(0);
    }
    ql.tbox(&engine.snapshot(), None);
    let counted = [
        MEMBER_SCANS.get(),
        EXPRESSIONS_WALKED.get(),
        MEMBERS_WRITTEN.get(),
    ];
    assert_eq!(counted, [0, 1, 0], "(scanned, walked, written)");
}

/// A reserved name's membership makes its expression present as any member's does, through
/// noted commits as on a fresh read: the TBox reads that the expression has a member, not
/// which, so what the member's name would draw from the OWL reader isn't the TBox's (that
/// is the data read's). With the intersection `_:e` of `:C` and `:D` (outside OWL 2 QL as
/// a member's class) and no member, the schema is read; then, each a commit through
/// [`QlRewriting::commit`]: `rdf:List a _:e` added; `:m a _:e` added; `:m a _:e` removed;
/// `owl:Thing a _:e` added; `rdf:List a _:e` and `owl:Thing a _:e` removed. Expected after
/// each: the kept schema's global hazard is a fresh read's, there exactly where `_:e` has a
/// member, and never names a member.
#[test]
fn a_reserved_names_membership_makes_its_expression_present_as_any_member_does() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let text = "@prefix : <http://example.org/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
        :c a :C . [ owl:intersectionOf ( :C :D ) ] .";
    let mut tx = engine.transaction();
    for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
        tx.insert(q.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let ql = QlRewriting::new(Closure { lists: false });
    let global = |ql: &QlRewriting| {
        let snapshot = engine.snapshot();
        let name = |t: nrese_owl::Term| {
            (snapshot.decode(TermId::from_raw(t)))
                .map(|t| t.to_string())
                .unwrap_or_default()
        };
        let tbox = ql.tbox(&snapshot, None);
        tbox.global_hazard().map(|h| h.describe(&name))
    };
    assert_eq!(global(&ql), None, "memberless");
    let snapshot = engine.snapshot();
    let operator = iri(&snapshot, OWL, "intersectionOf").unwrap();
    let e = snapshot
        .quads_for_pattern_in(
            ReadModel::Asserted,
            &QuadPattern {
                subject: None,
                predicate: Some(operator),
                object: None,
                graph: GraphSelector::Any,
            },
        )
        .next()
        .unwrap()
        .subject;
    let rdf_type = iri(&snapshot, RDF, "type").unwrap();
    drop(snapshot);
    let member = |name: &str| {
        let tx = engine.transaction();
        let s = tx.intern(NamedNodeRef::new_unchecked(name).into());
        drop(tx);
        EncodedQuad::new(s, rdf_type, e, TermId::DEFAULT_GRAPH)
    };
    let list = member(&format!("{RDF}List"));
    let m = member(&format!("{EX}m"));
    let thing = member(&format!("{OWL}Thing"));
    let mut wrong = Vec::new();
    for (step, quad, added, present) in [
        ("rdf:List added", list, true, true),
        (":m added", m, true, true),
        (":m removed", m, false, true),
        ("owl:Thing added", thing, true, true),
        ("rdf:List removed", list, false, true),
        ("owl:Thing removed", thing, false, false),
    ] {
        let mut tx = engine.transaction();
        match added {
            true => assert!(tx.insert_encoded(quad), "{step}"),
            false => assert!(tx.remove_encoded(quad), "{step}"),
        }
        ql.commit(tx).unwrap();
        let (kept, fresh) = (
            global(&ql),
            global(&QlRewriting::new(Closure { lists: false })),
        );
        let names = kept.as_ref().is_some_and(|h| {
            [
                format!("{RDF}List"),
                format!("{EX}m"),
                format!("{OWL}Thing"),
            ]
            .iter()
            .any(|n| h.contains(n.as_str()))
        });
        if kept != fresh || kept.is_some() != present || names {
            wrong.push(format!("{step}: kept {kept:?}, fresh {fresh:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Two reserved names as the only members of an expression, added by commits through
/// [`QlRewriting::commit`] in either order, make it present: the kept schema's global
/// hazard is a fresh read's after each commit, and the same in both orders. With the
/// intersection `_:e` of `:C` and `:D`, the schema read memberless, then `rdf:List a _:e`
/// and `rdf:Property a _:e`, one commit each, both orders, each on a store of its own.
#[test]
fn two_reserved_names_make_their_expression_present_in_either_order() {
    let names = [format!("{RDF}List"), format!("{RDF}Property")];
    let mut wrong = Vec::new();
    let mut last = Vec::new();
    for order in [[0, 1], [1, 0]] {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let text = "@prefix owl: <http://www.w3.org/2002/07/owl#> .
            <http://example.org/c> a <http://example.org/C> .
            [ owl:intersectionOf ( <http://example.org/C> <http://example.org/D> ) ] .";
        let mut tx = engine.transaction();
        for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
            tx.insert(q.unwrap().as_ref());
        }
        // Both names interned in one order whichever is added first: the scan order is
        // the same in both runs.
        let ids = names
            .clone()
            .map(|name| tx.intern(NamedNodeRef::new_unchecked(&name).into()));
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let operator = iri(&snapshot, OWL, "intersectionOf").unwrap();
        let rdf_type = iri(&snapshot, RDF, "type").unwrap();
        let e = snapshot
            .quads_for_pattern_in(
                ReadModel::Asserted,
                &QuadPattern {
                    subject: None,
                    predicate: Some(operator),
                    object: None,
                    graph: GraphSelector::Any,
                },
            )
            .next()
            .unwrap()
            .subject;
        drop(snapshot);
        let ql = QlRewriting::new(Closure { lists: false });
        let global = |ql: &QlRewriting| {
            let snapshot = engine.snapshot();
            let name = |t: nrese_owl::Term| {
                (snapshot.decode(TermId::from_raw(t)))
                    .map(|t| t.to_string())
                    .unwrap_or_default()
            };
            ql.tbox(&snapshot, None)
                .global_hazard()
                .map(|h| h.describe(&name))
        };
        assert_eq!(global(&ql), None, "memberless");
        for (step, &i) in order.iter().enumerate() {
            let mut tx = engine.transaction();
            assert!(tx.insert_encoded(EncodedQuad::new(
                ids[i],
                rdf_type,
                e,
                TermId::DEFAULT_GRAPH
            )));
            ql.commit(tx).unwrap();
            let (kept, fresh) = (
                global(&ql),
                global(&QlRewriting::new(Closure { lists: false })),
            );
            if kept != fresh || fresh.is_none() {
                wrong.push(format!(
                    "added {:?}, step {step}: kept {kept:?}, fresh {fresh:?}",
                    order.map(|i| &names[i])
                ));
            }
            if step == 1 {
                last.push(kept);
            }
        }
    }
    if last[0] != last[1] {
        wrong.push(format!("the two orders: {last:?}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A read that fails while it compiles a schema brought forward (a panic, which a server
/// isolates per request) leaves the kept entry as the read found it: the next read of the
/// same snapshot answers as a fresh read. With the intersection `_:e` of `:C` and `:D` read
/// memberless, a commit through [`QlRewriting::commit`] adds `rdf:List a _:e`; the first
/// read after it panics in its compile. Expected: the next read's global hazard is a fresh
/// read's, which finds `_:e` present.
#[test]
fn a_read_failing_in_its_compile_leaves_the_next_read_of_its_snapshot_fresh() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let text = "@prefix owl: <http://www.w3.org/2002/07/owl#> .
        <http://example.org/c> a <http://example.org/C> .
        [ owl:intersectionOf ( <http://example.org/C> <http://example.org/D> ) ] .";
    let mut tx = engine.transaction();
    for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
        tx.insert(q.unwrap().as_ref());
    }
    let list = tx.intern(NamedNodeRef::new_unchecked(&format!("{RDF}List")).into());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let operator = iri(&snapshot, OWL, "intersectionOf").unwrap();
    let rdf_type = iri(&snapshot, RDF, "type").unwrap();
    let e = snapshot
        .quads_for_pattern_in(
            ReadModel::Asserted,
            &QuadPattern {
                subject: None,
                predicate: Some(operator),
                object: None,
                graph: GraphSelector::Any,
            },
        )
        .next()
        .unwrap()
        .subject;
    drop(snapshot);
    let ql = QlRewriting::new(Closure { lists: false });
    let global = |ql: &QlRewriting| {
        let snapshot = engine.snapshot();
        let name = |t: nrese_owl::Term| {
            (snapshot.decode(TermId::from_raw(t)))
                .map(|t| t.to_string())
                .unwrap_or_default()
        };
        ql.tbox(&snapshot, None)
            .global_hazard()
            .map(|h| h.describe(&name))
    };
    assert_eq!(global(&ql), None, "memberless");
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(EncodedQuad::new(list, rdf_type, e, TermId::DEFAULT_GRAPH)));
    ql.commit(tx).unwrap();
    COMPILING.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("the compile fails"))));
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| global(&ql)));
    COMPILING.with(|hook| *hook.borrow_mut() = None);
    assert!(failed.is_err(), "the read whose compile fails");
    let fresh = global(&QlRewriting::new(Closure { lists: false }));
    assert!(fresh.is_some(), "a fresh read finds _:e present");
    assert_eq!(
        global(&ql),
        fresh,
        "the next read of the snapshot, kept against fresh"
    );
}

/// A store with the intersection `_:e` of `:C` and `:D` and no member, and the IRIs `names`
/// interned: the store, `_:e`'s id, `rdf:type`'s and the names'.
fn intersection(names: &[String]) -> (Engine, TermId, TermId, Vec<TermId>) {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let text = "@prefix : <http://example.org/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
        :c a :C . [ owl:intersectionOf ( :C :D ) ] .";
    let mut tx = engine.transaction();
    for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
        tx.insert(q.unwrap().as_ref());
    }
    let ids = names
        .iter()
        .map(|name| tx.intern(NamedNodeRef::new_unchecked(name).into()))
        .collect();
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let operator = iri(&snapshot, OWL, "intersectionOf").unwrap();
    let e = snapshot
        .quads_for_pattern_in(
            ReadModel::Asserted,
            &QuadPattern {
                predicate: Some(operator),
                ..QuadPattern::all()
            },
        )
        .next()
        .unwrap()
        .subject;
    let rdf_type = iri(&snapshot, RDF, "type").unwrap();
    drop(snapshot);
    (engine, e, rdf_type, ids)
}

/// A reader of `graph` and the default graph who sees the inferences its graphs support.
fn reader_of(graph: &str) -> GraphAccess {
    GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            graphs: vec![format!("{EX}{graph}")],
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }
}

/// Whether `ql`'s kept schema for `access` holds `e` present, and whether a fresh read of
/// `snapshot` finds it so.
fn kept_and_fresh(
    ql: &QlRewriting,
    snapshot: &Snapshot,
    access: Option<&GraphAccess>,
    e: TermId,
) -> (bool, bool) {
    let cached = ql.cached.lock().unwrap();
    let kept = cached
        .iter()
        .find(|c| c.access.as_ref() == access)
        .unwrap()
        .members
        .of[&e.raw()];
    drop(cached);
    let own = access.map(|a| ReadableGraphs::new(snapshot, a, crate::Resources::default()));
    (kept, member_of(snapshot, e.raw(), own.as_ref()))
}

/// Spec (the schema is what a fresh read of a reader's graphs gives): the only member of an
/// expression, in a graph the reader is given by a prefix, is deleted, which leaves that graph
/// empty; the kept schema holds the expression present no longer. Beside 40 class axioms in
/// another graph, past which the reader's graphs are listed.
#[test]
fn a_member_deleted_with_its_graph_leaves_the_kept_schema() {
    let mut names: Vec<String> = (0..40).map(|i| format!("{EX}h{i}")).collect();
    names.extend(["m", "mine/g", "theirs"].map(|s| format!("{EX}{s}")));
    names.push("http://www.w3.org/2000/01/rdf-schema#subClassOf".to_owned());
    let (engine, e, rdf_type, ids) = intersection(&names);
    let [m, mine, theirs, below] = ids[40..] else {
        panic!("four names");
    };
    let member = EncodedQuad::new(m, rdf_type, e, mine);
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(member));
    for &class in &ids[..40] {
        assert!(tx.insert_encoded(EncodedQuad::new(class, below, m, theirs)));
    }
    tx.commit().unwrap();
    let mut reader = reader_of("");
    reader.patterns.graphs.clear();
    reader.patterns.prefixes = vec![format!("{EX}mine/")];
    let ql = QlRewriting::new(Closure { lists: false });
    let kept = |ql: &QlRewriting| {
        let snapshot = engine.snapshot();
        ql.tbox(&snapshot, Some(&reader));
        kept_and_fresh(ql, &snapshot, Some(&reader), e)
    };
    assert_eq!(kept(&ql), (true, true), "setup: (kept, fresh)");
    let mut tx = engine.transaction();
    assert!(tx.remove_encoded(member));
    ql.commit(tx).unwrap();
    assert_eq!(kept(&ql), (false, false), "(kept, fresh)");
}

/// A noted commit adding a member costs the next read no membership row, however many
/// members the expression has: one the reader's graphs leave out changes nothing, and one
/// it reads makes the expression present without a scan. The intersection `_:e` of `:C`
/// and `:D`, with N = 1, 16 and 64:
/// - members `:m0` to `:m{N-1}` in `:secret`, read by a reader of `:open` and the default
///   graph, who sees none of them; then `:hidden a _:e` in `:secret`, then `:seen a _:e` in
///   `:open`, the first member it sees;
/// - `rdf:List a _:e` in N graphs, read by a reader of every graph; then
///   `rdf:Property a _:e`, then `:seen a _:e`, both in the default graph.
///
/// Each step is one commit through [`QlRewriting::commit`]. Expected after each: the read
/// visits no membership row and opens no scan, and whether its kept schema holds `_:e`
/// present is a fresh read's.
#[test]
fn an_added_member_costs_the_next_read_no_rows_however_many_the_expression_has() {
    let mut wrong = Vec::new();
    let mut run = |case: String,
                   engine: &Engine,
                   e: TermId,
                   access: Option<&GraphAccess>,
                   steps: &[(&str, EncodedQuad)]| {
        let ql = QlRewriting::new(Closure { lists: false });
        ql.tbox(&engine.snapshot(), access);
        for (step, quad) in steps {
            let mut tx = engine.transaction();
            assert!(tx.insert_encoded(*quad), "{case}, {step}");
            ql.commit(tx).unwrap();
            let snapshot = engine.snapshot();
            MEMBER_ROWS.set(0);
            MEMBER_SCANS.set(0);
            ql.tbox(&snapshot, access);
            let work = [MEMBER_ROWS.get(), MEMBER_SCANS.get()];
            let (kept, fresh) = kept_and_fresh(&ql, &snapshot, access, e);
            if work != [0, 0] || kept != fresh {
                wrong.push(format!(
                    "{case}, {step}: {work:?} (rows, scans), kept {kept:?}, fresh {fresh:?}"
                ));
            }
        }
    };
    for n in [1, 16, 64] {
        let mut names: Vec<String> = (0..n).map(|i| format!("{EX}m{i}")).collect();
        names.extend(["hidden", "seen", "secret", "open"].map(|s| format!("{EX}{s}")));
        let (engine, e, rdf_type, ids) = intersection(&names);
        let [hidden, seen, secret, open] = ids[n..] else {
            panic!("four names");
        };
        let mut tx = engine.transaction();
        for &m in &ids[..n] {
            assert!(tx.insert_encoded(EncodedQuad::new(m, rdf_type, e, secret)));
        }
        tx.commit().unwrap();
        let reader = reader_of("open");
        let steps = [
            (
                "a hidden member added",
                EncodedQuad::new(hidden, rdf_type, e, secret),
            ),
            (
                "a member in :open added",
                EncodedQuad::new(seen, rdf_type, e, open),
            ),
        ];
        run(
            format!("{n} hidden members"),
            &engine,
            e,
            Some(&reader),
            &steps,
        );

        let mut names = vec![
            format!("{RDF}List"),
            format!("{RDF}Property"),
            format!("{EX}seen"),
        ];
        names.extend((0..n).map(|i| format!("{EX}g{i}")));
        let (engine, e, rdf_type, ids) = intersection(&names);
        let [list, property, seen] = ids[..3] else {
            panic!("three names");
        };
        let mut tx = engine.transaction();
        for &g in &ids[3..] {
            assert!(tx.insert_encoded(EncodedQuad::new(list, rdf_type, e, g)));
        }
        tx.commit().unwrap();
        let default = TermId::DEFAULT_GRAPH;
        let steps = [
            (
                "rdf:Property added",
                EncodedQuad::new(property, rdf_type, e, default),
            ),
            (":seen added", EncodedQuad::new(seen, rdf_type, e, default)),
        ];
        run(format!("rdf:List in {n} graphs"), &engine, e, None, &steps);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Every order of `0..n`.
fn orders(n: usize) -> Vec<Vec<usize>> {
    match n {
        0 => vec![Vec::new()],
        _ => orders(n - 1)
            .into_iter()
            .flat_map(|order| {
                (0..n).map(move |at| {
                    let mut order = order.clone();
                    order.insert(at, n - 1);
                    order
                })
            })
            .collect(),
    }
}

/// Whether a kept schema holds an expression present is a fresh read's, in every order its
/// members come and go, an individual's statements in two graphs and reserved names
/// included. The intersection `_:e` of `:C` and `:D`, with six memberships: `:m` in `:g0`
/// and in `:g1`, `:n` in the default graph, `rdf:List` in `:g0` and in `:g1`, and
/// `rdf:Property` in the default graph. In each of the 720 orders: each added, then each
/// removed in the same order, one commit each through [`QlRewriting::commit`]. After each
/// commit a reader of every graph and a reader of `:g0` and the default graph read the
/// schema. Expected: whether each one's kept schema holds `_:e` present is a fresh read's.
#[test]
fn a_kept_presence_is_a_fresh_reads_in_every_order_of_its_members() {
    let names = ["m", "n", "g0", "g1"]
        .map(|s| format!("{EX}{s}"))
        .into_iter()
        .chain([format!("{RDF}List"), format!("{RDF}Property")])
        .collect::<Vec<_>>();
    let (engine, e, rdf_type, ids) = intersection(&names);
    let [m, n, g0, g1, list, property] = ids[..] else {
        panic!("six names");
    };
    let default = TermId::DEFAULT_GRAPH;
    let members = [
        (m, g0),
        (m, g1),
        (n, default),
        (list, g0),
        (list, g1),
        (property, default),
    ]
    .map(|(s, g)| EncodedQuad::new(s, rdf_type, e, g));
    let reader = reader_of("g0");
    let readers = [None, Some(&reader)];
    let ql = QlRewriting::new(Closure { lists: false });
    let mut wrong = Vec::new();
    for order in orders(members.len()) {
        for added in [true, false] {
            for (step, &i) in order.iter().enumerate() {
                let mut tx = engine.transaction();
                match added {
                    true => assert!(tx.insert_encoded(members[i])),
                    false => assert!(tx.remove_encoded(members[i])),
                }
                ql.commit(tx).unwrap();
                let snapshot = engine.snapshot();
                for access in readers {
                    ql.tbox(&snapshot, access);
                    let (kept, fresh) = kept_and_fresh(&ql, &snapshot, access, e);
                    if kept != fresh {
                        wrong.push(format!(
                            "order {order:?}, {} step {step}, reader {access:?}: kept {kept:?}, fresh {fresh:?}",
                            if added { "adding" } else { "removing" }
                        ));
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} reads differ:\n{}",
        wrong.len(),
        wrong[..wrong.len().min(8)].join("\n")
    );
}

/// Random histories the differential below runs, each with its own seed (`seed + 1` to
/// `seed + HISTORIES`), of [`STEPS`] commits each.
const HISTORIES: u64 = 40;
const STEPS: usize = 30;

/// A rewriting kept across commits answers every read as a fresh one does (design §7: what
/// the TBox reads of a snapshot is that snapshot's alone). Random histories under owl2-ql
/// (no list rules) over three generating restrictions `:Bi ⊑ ∃:Si.:A` and the intersection
/// of `:C` and `:D`, each commit through [`QlRewriting::commit`] (one in ten without its
/// note), changing one to three statements at random:
/// - memberships of the four expressions, by `:m0` to `:m3`, `rdf:List` and `rdf:Property`
///   (two reserved names, added and removed in either order), in the default graph or
///   `:g0` or `:g1`;
/// - ordinary statements (`:mi :Sj :mk`, `:mi a :Bj`), and schema ones (`:Bj ⊑ :A`, and
///   `owl:sameAs` between individuals, which makes the equality flag).
///
/// About two commits in five publish a snapshot no read sees (a skipped publication).
/// After each other commit, three queries are read through the kept rewriting and through a
/// new one each, on: the published snapshot unrestricted; the same by two readers who see
/// the inferences their graphs support (`:g0` and `:g1` beside the default graph); a
/// snapshot held from an earlier commit; and a private overlay of the published one with
/// one more membership changed. The rows and the rewriting's report must be equal: its
/// completeness (the QL warning and its claim), limits and counts. Its `checks` aren't
/// compared: the fresh rewriting asks its probes again, which the kept one answers from
/// its cache; the fresh one asks fewer than the limit allows, so no probe is left unasked
/// on either side and warmth can't change the rewriting (probe warmth pinned).
///
/// One more history runs past the ring of notes ([`NOTES`]): `3 * NOTES` commits, each
/// noted, read only after its first commit, after commit `2 * NOTES` (the notes of the
/// first `NOTES` commits since gone, so no chain leads from the readers' entries) and after
/// its last (a chain within the ring), with the snapshot held from its start. Its first
/// `NOTES` commits change memberships and ordinary statements, those up to the read after
/// commit `2 * NOTES` ordinary ones alone, the rest any. So at that read the schema's core
/// and equality flag are those the readers read, and the notes the ring keeps touch no
/// expression: the memberships the evicted commits changed reach it only by its reading
/// every expression afresh.
#[test]
fn a_kept_rewriting_reads_as_a_fresh_one_over_random_histories() {
    let seed: u64 = std::env::var("NRESE_QL_HISTORY_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5eed_0002);
    let closure = Closure { lists: false };
    let queries: Vec<_> = [
        format!("SELECT ?x WHERE {{ ?x <{EX}S0> ?y }}"),
        format!("SELECT ?x ?y WHERE {{ ?x <{EX}S1> ?y . ?y a <{EX}A> }}"),
        format!("SELECT ?x WHERE {{ ?x a <{EX}C> }}"),
    ]
    .iter()
    .map(|q| SparqlParser::new().parse_query(q).unwrap())
    .collect();
    let supported = |graph: &str| GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            graphs: vec![format!("{EX}{graph}")],
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    };
    let readers = [None, Some(supported("g0")), Some(supported("g1"))].map(|a| a.map(Arc::new));
    let mut wrong = Vec::new();
    let mut reads = 0;
    for history in 1..=HISTORIES + 1 {
        let long = history > HISTORIES;
        let steps = if long { 3 * NOTES } else { STEPS };
        let mut state = (seed + history).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut below = |n: usize| {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            (state.wrapping_mul(0x2545_f491_4f6c_dd1d) % n as u64) as usize
        };
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut text = String::from(
            "@prefix : <http://example.org/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
             @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
             _:x owl:intersectionOf ( :C :D ) . :m0 a :B0 . :m1 :S1 :m2 .\n",
        );
        for i in 0..3 {
            text.push_str(&format!(
                "_:e{i} a owl:Restriction ; owl:onProperty :S{i} ; owl:someValuesFrom :A .
                 :B{i} rdfs:subClassOf _:e{i} .\n"
            ));
        }
        let mut tx = engine.transaction();
        for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
            tx.insert(q.unwrap().as_ref());
        }
        let id = |iri: &str| tx.intern(NamedNodeRef::new_unchecked(iri).into());
        let ids = |names: &[&str]| -> Vec<TermId> {
            names.iter().map(|n| id(&format!("{EX}{n}"))).collect()
        };
        let individuals = ids(&["m0", "m1", "m2", "m3"]);
        let reserved = vec![id(&format!("{RDF}List")), id(&format!("{RDF}Property"))];
        let mut graphs = vec![TermId::DEFAULT_GRAPH];
        graphs.extend(ids(&["g0", "g1"]));
        let classes = ids(&["B0", "B1", "B2"]);
        let roles = ids(&["S0", "S1", "S2"]);
        let a = id(&format!("{EX}A"));
        let (rdf_type, sub_class, same_as) = (
            id(&format!("{RDF}type")),
            id("http://www.w3.org/2000/01/rdf-schema#subClassOf"),
            id(&format!("{OWL}sameAs")),
        );
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let mut expressions: Vec<TermId> = ["onProperty", "intersectionOf"]
            .iter()
            .flat_map(|p| {
                let p = iri(&snapshot, OWL, p).unwrap();
                snapshot
                    .quads_for_pattern_in(
                        ReadModel::Asserted,
                        &QuadPattern {
                            predicate: Some(p),
                            ..QuadPattern::all()
                        },
                    )
                    .map(|q| q.subject)
                    .collect::<Vec<_>>()
            })
            .collect();
        expressions.sort_unstable();
        drop(snapshot);
        let members: Vec<TermId> = individuals.iter().chain(&reserved).copied().collect();
        // One random change of a kind in `kinds`: 0 to 5 a membership, 6 and 7 an ordinary
        // statement, 8 and 9 a schema one.
        let change = |below: &mut dyn FnMut(usize) -> usize, kinds: std::ops::Range<usize>| {
            let kind = kinds.start + below(kinds.len());
            let mut pick = |of: &[TermId]| of[below(of.len())];
            let graph = pick(&graphs);
            let (s, p, o) = match kind {
                0..=5 => (pick(&members), rdf_type, pick(&expressions)),
                6 => (pick(&individuals), pick(&roles), pick(&individuals)),
                7 => (pick(&individuals), rdf_type, pick(&classes)),
                8 => (pick(&classes), sub_class, a),
                _ => (pick(&individuals), same_as, pick(&individuals)),
            };
            EncodedQuad::new(s, p, o, graph)
        };
        let has = |snapshot: &Snapshot, q: EncodedQuad| {
            let pattern = QuadPattern {
                subject: Some(q.subject),
                predicate: Some(q.predicate),
                object: Some(q.object),
                graph: GraphSelector::Exact(q.graph),
            };
            snapshot
                .quads_for_pattern_in(ReadModel::Asserted, &pattern)
                .next()
                .is_some()
        };
        let kept = Arc::new(QlRewriting::new(closure));
        let mut held = engine.snapshot();
        for step in 0..steps {
            let kinds = match long {
                true if step < NOTES => 0..8,
                true if step <= 2 * NOTES => 6..8,
                _ => 0..10,
            };
            let mut tx = engine.transaction();
            for _ in 0..1 + below(3) {
                let quad = change(&mut below, kinds.clone());
                if !tx.insert_encoded(quad) {
                    tx.remove_encoded(quad);
                }
            }
            match below(10) {
                0 if !long => tx.commit().map(drop),
                _ => kept.commit(tx).map(drop),
            }
            .unwrap();
            let skipped = match long {
                true => ![0, 2 * NOTES, steps - 1].contains(&step),
                false => below(5) < 2,
            };
            if skipped {
                continue;
            }
            let published = engine.snapshot();
            let budget = Arc::new(nrese_exec::Budget::unlimited());
            let mut private = engine.speculative_over(&published, budget).unwrap();
            let quad = change(&mut below, 0..10);
            if has(&published, quad) {
                private.try_remove_encoded(quad).unwrap();
            } else {
                private.try_insert_encoded(quad).unwrap();
            }
            let mut views: Vec<(String, Snapshot, Option<Arc<GraphAccess>>)> = readers
                .iter()
                .enumerate()
                .map(|(i, r)| (format!("reader {i}"), published.clone(), r.clone()))
                .collect();
            views.push(("held".to_owned(), held.clone(), None));
            views.push((
                "private".to_owned(),
                private.pending_snapshot().unwrap(),
                None,
            ));
            for (view, snapshot, access) in &views {
                for (q, query) in queries.iter().enumerate() {
                    let read = |ql: Arc<QlRewriting>| {
                        let options = QueryOptions {
                            ql: Some(ql),
                            access: access.clone(),
                            ..QueryOptions::default()
                        };
                        let mut report = plan_query(snapshot, query, &options).unwrap().ql;
                        let QueryResults::Solutions(rows) =
                            evaluate_query(snapshot, query, &options).unwrap()
                        else {
                            panic!("solutions expected");
                        };
                        let mut rows: Vec<String> =
                            rows.map(|row| format!("{:?}", row.unwrap())).collect();
                        rows.sort();
                        let checks = report.as_mut().map_or(0, |r| std::mem::take(&mut r.checks));
                        (rows, report, checks)
                    };
                    let (rows, report, _) = read(Arc::clone(&kept));
                    let (fresh_rows, fresh_report, checks) =
                        read(Arc::new(QlRewriting::new(closure)));
                    reads += 1;
                    if checks >= kept.limits().checks {
                        wrong.push(format!("history {history}, step {step}, {view}, query {q}: the fresh read asked {checks} probes, warmth not pinned"));
                    } else if (&rows, &report) != (&fresh_rows, &fresh_report) {
                        wrong.push(format!(
                            "history {history}, step {step}, {view}, query {q}:\n kept  {rows:?} {report:?}\n fresh {fresh_rows:?} {fresh_report:?}"
                        ));
                    }
                }
            }
            if !long && below(3) == 0 {
                held = published;
            }
        }
    }
    assert!(reads > HISTORIES as usize * STEPS, "{reads} reads compared");
    assert!(
        wrong.is_empty(),
        "seed {seed:#x}: {} of {reads} reads differ:\n{}",
        wrong.len(),
        wrong.iter().take(8).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn introducing_owl_thing_without_changing_the_schema_matches_fresh_preparation() {
    let engine = engine("");
    let cached = options();
    check(&engine.snapshot(), &cached, &["<http://example.org/ann>"]);
    assert!(iri(&engine.snapshot(), OWL, "Thing").is_none());
    let mut tx = engine.transaction();
    tx.insert(
        Quad::new(
            NamedNode::new_unchecked(format!("{EX}note")),
            NamedNode::new_unchecked(format!("{EX}mentions")),
            NamedNode::new_unchecked(format!("{OWL}Thing")),
            GraphName::DefaultGraph,
        )
        .as_ref(),
    );
    let query = SparqlParser::new()
        .parse_query(&format!(
            "SELECT ?x WHERE {{ ?x <{EX}worksFor> ?y . ?y a <{OWL}Thing> }}"
        ))
        .unwrap();
    let answers = |snapshot: &Snapshot, options: &QueryOptions| {
        let QueryResults::Solutions(rows) = evaluate_query(snapshot, &query, options).unwrap()
        else {
            panic!("solutions expected");
        };
        let mut rows: Vec<_> = rows
            .map(|row| row.unwrap().get("x").unwrap().to_string())
            .collect();
        rows.sort();
        rows
    };
    let pending = tx.pending_snapshot();
    assert_eq!(
        schema_statements(&engine.snapshot()),
        schema_statements(&pending)
    );
    let expected = answers(&pending, &options());
    assert_eq!(expected, ["<http://example.org/ann>"]);
    assert_eq!(answers(&pending, &cached), expected);
    tx.commit().unwrap();
    assert_eq!(answers(&engine.snapshot(), &cached), expected);
}

#[test]
fn supported_graph_readers_keep_separate_schema_entries() {
    let engine = engine("");
    let ql = QlRewriting::new(Closure { lists: true });
    let visible = GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    };
    let hidden = GraphAccess {
        patterns: GraphPatterns {
            default_graph: false,
            ..visible.patterns.clone()
        },
        ..visible.clone()
    };
    let snapshot = engine.snapshot();
    let original = ql.tbox(&snapshot, Some(&visible));
    assert!(!original.is_empty());
    assert!(ql.tbox(&snapshot, Some(&hidden)).is_empty());
    assert!(Arc::ptr_eq(&original, &ql.tbox(&snapshot, Some(&visible))));
    let mut tx = engine.transaction();
    replace_role(&mut tx);
    let pending = tx.pending_snapshot();
    assert!(!Arc::ptr_eq(&original, &ql.tbox(&pending, Some(&visible))));
    assert!(ql.tbox(&pending, Some(&hidden)).is_empty());
}

/// Structural guard (I24c-2): every term of the mapping's vocabulary is either read as
/// schema or named in `NOT_READ` with its reason, never both, and `NOT_READ` names only
/// terms the vocabulary has. A term the mapping gains is read until someone classifies it
/// otherwise; a renamed one fails here.
#[test]
fn the_reader_reads_the_mapping_vocabulary() {
    let fields: Vec<&str> = nrese_owl::Vocabulary::iris()
        .into_iter()
        .map(|(f, _)| f)
        .collect();
    let stale: Vec<&&str> = NOT_READ.iter().filter(|n| !fields.contains(*n)).collect();
    assert!(stale.is_empty(), "not in the vocabulary: {stale:?}");
    let (properties, classes) = (&READ_PROPERTIES[..], &READ_CLASSES[..]);
    for (field, iri) in nrese_owl::Vocabulary::iris() {
        let read = properties
            .iter()
            .chain(classes)
            .filter(|r| **r == iri)
            .count();
        let skipped = NOT_READ.contains(&field);
        assert_eq!(
            (read, skipped),
            (usize::from(!skipped), skipped),
            "{field} ({iri}): read {read} times, listed as not read: {skipped}"
        );
    }
    let facet = format!("{}minInclusive", nrese_owl::vocab::XSD);
    assert!(properties.contains(&facet.as_str()), "the facets are read");
}

/// What the probe answers kept for one view may hold (docs/design/ql-rewriting.md, the
/// probes): 4 MiB, each answer counted as its key's length and 48 bytes.
const PROBE_CAP: usize = 4 << 20;

/// The bytes `answers` take as the cap counts them.
fn probe_bytes(answers: &ProbeAnswers) -> usize {
    answers.iter().map(|((_, key), _)| key.len() + 48).sum()
}

/// `ASK { :e{i} :worksFor ?y }`'s answer over `snapshot`.
fn works_for(snapshot: &Snapshot, options: &QueryOptions, i: usize) -> bool {
    asks(snapshot, options, &format!("{EX}e{i}"))
}

/// `ASK { <employee> :worksFor ?y }`'s answer over `snapshot`.
fn asks(snapshot: &Snapshot, options: &QueryOptions, employee: &str) -> bool {
    let query = SparqlParser::new()
        .parse_query(&format!("ASK {{ <{employee}> <{EX}worksFor> ?y }}"))
        .unwrap();
    let QueryResults::Boolean(answer) = evaluate_query(snapshot, &query, options).unwrap() else {
        panic!("a boolean expected");
    };
    answer
}

/// A reader asking about more distinct individuals than the cap holds answers keeps, on one
/// view, at most [`PROBE_CAP`] of probe answers: the store's published view and a version
/// no commit published alike (they keep their probes apart). A question whose answer was
/// dropped is asked again, and answered as before.
#[test]
fn the_probe_answers_kept_for_one_view_stay_within_their_cap() {
    // About 260 bytes a probe as counted: 20,000 pass the cap by about a quarter.
    const N: usize = 20_000;
    let mut employees = String::new();
    for i in 0..N {
        employees.push_str(&format!(":e{i} a :Employee . "));
    }
    let engine = engine(&employees);
    let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
    let options = sharing(&ql);
    let published = engine.snapshot();
    let mut tx = engine.transaction();
    tx.insert(quad("x", &format!("{EX}knows"), "y").as_ref());
    let pending = tx.pending_snapshot();
    for (name, snapshot) in [("published", &published), ("unpublished", &pending)] {
        let first = works_for(snapshot, &options, 0);
        for i in 1..N {
            works_for(snapshot, &options, i);
        }
        let kept = match snapshot.admission() {
            nrese_engine::Admission::Shared(_) => vec![kept_probes(&ql).1],
            nrese_engine::Admission::Own(own) => {
                let mine = own.get::<QlOwn>().expect("the version keeps its probes");
                let probes = mine.probes.lock().unwrap();
                probes.values().map(Probes::all).collect()
            }
        };
        for answers in &kept {
            assert!(
                probe_bytes(answers) <= PROBE_CAP,
                "{name}: {} probe answers kept, {} bytes as counted, over {PROBE_CAP}",
                answers.len(),
                probe_bytes(answers)
            );
        }
        let dropped = !kept
            .iter()
            .flatten()
            .any(|((_, key), _)| key.contains(&format!("{EX}e0>")));
        assert!(dropped, "{name}: the first question's answer is still kept");
        assert!(first, "{name}: every employee works for something");
        assert_eq!(
            works_for(snapshot, &options, 0),
            first,
            "{name}: asked again"
        );
    }
}

/// One probe answer counted at the cap is kept; one counted over it, which alone would pass
/// the cap, is not. The question is answered right both times, and asked again. Through a
/// query, the nearest size over the cap is one IRI byte's step (the probe names the IRI
/// more than once); one byte over is inserted directly.
#[test]
fn a_probe_answer_counted_over_the_cap_on_its_own_is_not_kept() {
    // The bytes kept on a fresh published view after asking about `employee` twice.
    let kept = |employee: &str| {
        let engine = engine(&format!("<{employee}> a :Employee . "));
        let ql = Arc::new(QlRewriting::new(Closure { lists: true }));
        let (options, snapshot) = (sharing(&ql), engine.snapshot());
        let answers = [0; 2].map(|_| asks(&snapshot, &options, employee));
        let iri = employee.len();
        assert_eq!(answers, [true; 2], "{iri}: every employee works for one");
        probe_bytes(&kept_probes(&ql).1)
    };
    let employee = |n: usize| format!("{EX}e{}", "a".repeat(n));
    let one = kept(&employee(1));
    // The probe names the employee more than once: the bytes counted per IRI byte.
    let step = kept(&employee(2)) - one;
    let whole = step > 0 && (PROBE_CAP - one).is_multiple_of(step);
    assert!(whole, "{one} bytes, {step} a byte: the cap in whole steps");
    let at_cap = 1 + (PROBE_CAP - one) / step;
    let (at, over) = (kept(&employee(at_cap)), kept(&employee(at_cap + 1)));
    assert_eq!((at, over), (PROBE_CAP, 0), "at the cap, {step} over");
    // One byte over, straight into a view's answers.
    let mut probes = Probes::default();
    let mode = ProbeMode::of(&QueryOptions::default());
    probes.insert(mode, &"a".repeat(PROBE_CAP + 1 - 48), true);
    assert!(probes.all().is_empty(), "one byte over the cap: not kept");
}

/// Spec (docs/design/ql-rewriting.md, a reader's schema is read from its own graphs): whether
/// a reader's graphs hold an equality takes no more of the index for 1,000 of them in a graph
/// they can't read: at most 16 statements and four for each of their two graphs, a listing of the
/// store's two graphs, and a seek in each of theirs. One in their own graph is seen.
#[cfg(debug_assertions)]
#[test]
fn a_readers_equality_is_asked_of_their_graphs() {
    use nrese_engine::witness::{Site, get};
    let engine = engine("");
    let mut tx = engine.transaction();
    let node = |name: &str| NamedNode::new_unchecked(format!("{EX}{name}"));
    let same = |tx: &mut nrese_engine::Transaction<'_>, i: usize, graph: &str| {
        let (a, b) = (node(&format!("a{i}")), node(&format!("b{i}")));
        let same_as = NamedNode::new_unchecked(format!("{OWL}sameAs"));
        tx.insert(Quad::new(a, same_as, b, node(graph)).as_ref());
    };
    for i in 0..1_000 {
        same(&mut tx, i, "theirs");
    }
    let link = NamedNode::new_unchecked(format!("{EX}knows"));
    tx.insert(Quad::new(node("x"), link, node("y"), node("mine")).as_ref());
    tx.commit().unwrap();
    for access in [
        GraphAccess {
            patterns: GraphPatterns {
                prefixes: vec![format!("{EX}mine")],
                default_graph: true,
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        },
        GraphAccess {
            patterns: GraphPatterns {
                graphs: vec![format!("{EX}mine")],
                default_graph: true,
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        },
    ] {
        let snapshot = engine.snapshot();
        let work = || [Site::ScanSteps, Site::RunProbes, Site::SearchWork].map(get);
        let before = work();
        let graphs = ReadableGraphs::new(&snapshot, &access, crate::Resources::default());
        assert!(!has_equality(&snapshot, Some(&graphs)), "{access:?}");
        let after = work();
        let [keys, runs, compared] = std::array::from_fn(|i| after[i] - before[i]);
        assert!(
            keys <= 26 && runs <= 12 && compared <= 160,
            "{access:?}: {keys} keys, {runs} runs, {compared} comparisons"
        );
        let mut tx = engine.transaction();
        same(&mut tx, 1_000, "mine");
        let own = tx.pending_snapshot();
        let graphs = ReadableGraphs::new(&own, &access, crate::Resources::default());
        assert!(has_equality(&own, Some(&graphs)), "{access:?}");
    }
}
