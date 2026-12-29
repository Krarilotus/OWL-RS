use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_engine::{
    EncodedQuad, EncodedTriple, Engine, EngineConfig, GraphSelector, QuadPattern, ReadModel,
    Snapshot, TermId, Transaction,
};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term, TermRef};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::{QueryEvaluationError, ReadView, Resources};

use super::equality_changes;
use crate::model::Shapes;
use crate::validate::Validator;
use crate::{Selection, ValidationReport, compile};

const DEFAULT: Selection = Selection::asserted(GraphSelector::Exact(TermId::DEFAULT_GRAPH));
const DEFAULT_DATA: Selection = Selection::of(GraphSelector::Exact(TermId::DEFAULT_GRAPH));
const SHARED_SHAPES: &str = include_str!("../../tests/it/fixtures/shared.ttl");
const CYCLIC_SHAPES: &str = include_str!("../../tests/it/fixtures/cyclic.ttl");

fn snapshot(turtle: &str) -> Snapshot {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_slice(turtle.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine.snapshot()
}

const SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";

fn quads(rdf: &str) -> Vec<Quad> {
    let text = format!(
        "@prefix : <urn:> . @prefix sh: <http://www.w3.org/ns/shacl#> .
         @prefix owl: <http://www.w3.org/2002/07/owl#> . {rdf}"
    );
    RdfParser::from_format(RdfFormat::TriG)
        .for_slice(text.as_bytes())
        .map(Result::unwrap)
        .collect()
}

fn insert(tx: &mut Transaction<'_>, rdf: &str) {
    for quad in quads(rdf) {
        tx.insert(quad.as_ref());
    }
}

fn compact(tx: &mut Transaction<'_>) {
    let same_as = tx.intern(NamedNode::new_unchecked(SAME_AS).as_ref().into());
    tx.read_equality_as(Some(same_as));
}

/// Both change entries refuse canonical equality before any counted quad scan on the
/// calling thread.
#[test]
fn change_entries_refuse_canonical_equality_before_counted_scans_on_the_calling_thread() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    compact(&mut tx);
    insert(
        &mut tx,
        ":a owl:sameAs :b ; :p :o . :S sh:targetNode :a ; sh:path :p ; sh:maxCount 0 .",
    );
    tx.commit().unwrap();
    let strict = engine.snapshot();
    let canonical = strict.with_canonical_equality();
    let shapes = compile(&strict, DEFAULT).unwrap();
    refuses_canonical(&canonical, &strict, &shapes);
}

fn refuses_canonical(canonical: &Snapshot, strict: &Snapshot, shapes: &Shapes) {
    let resources = Resources::default();
    let checks: [(&str, &dyn Fn() -> _); 4] = [
        ("validate_changes before", &|| {
            crate::validate_changes(canonical, strict, shapes, DEFAULT_DATA, &[], &resources)
        }),
        ("validate_changes after", &|| {
            crate::validate_changes(strict, canonical, shapes, DEFAULT_DATA, &[], &resources)
        }),
        ("validate_shapes_change before", &|| {
            crate::validate_shapes_change(
                canonical,
                Some(shapes),
                strict,
                shapes,
                DEFAULT_DATA,
                &resources,
            )
        }),
        ("validate_shapes_change after", &|| {
            crate::validate_shapes_change(
                strict,
                Some(shapes),
                canonical,
                shapes,
                DEFAULT_DATA,
                &resources,
            )
        }),
    ];
    #[cfg(debug_assertions)]
    let reads = || {
        use nrese_engine::witness::{Site, get};
        [
            Site::RunProbes,
            Site::ScanSteps,
            Site::PointReads,
            Site::ExpandCopies,
        ]
        .map(get)
    };
    for (entry, validate) in checks {
        #[cfg(debug_assertions)]
        let before = reads();
        let result = validate();
        assert!(
            matches!(result, Err(QueryEvaluationError::Unsupported(_))),
            "{entry}: {result:?}"
        );
        #[cfg(debug_assertions)]
        assert_eq!(reads(), before, "{entry} ran a counted quad scan");
    }
}

/// Two newly targeted roots sharing one property shape introduce one finding.
/// Its SPARQL message can come from a binding or from the shape's fallback.
#[test]
fn shared_sparql_finding_with_bound_and_fallback_message_is_reported_once() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    compact(&mut tx);
    insert(
        &mut tx,
        ":A sh:targetSubjectsOf :enterA ; sh:property :Q .
         :B sh:targetSubjectsOf :enterB ; sh:property :Q .
         :Q sh:path :p ; sh:message \"same\" ; sh:sparql :check .
         :check sh:select '''SELECT $this ?message WHERE {
             { BIND(\"same\" AS ?message) } UNION { {} }
         }''' .",
    );
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    insert(&mut tx, ":t :enterA :o ; :enterB :o . :u owl:sameAs :v .");
    let before = tx.base();
    let after = tx.pending_snapshot();
    let shapes = compile(before, DEFAULT).unwrap();
    let resources = Resources::default();
    let changed: Vec<_> = tx.inserted().collect();
    let report =
        crate::validate_changes(before, &after, &shapes, DEFAULT, &changed, &resources).unwrap();
    assert_eq!(report.results.len(), 1, "{report:?}");
    assert_eq!(
        report.results[0].focus_node,
        Term::from(NamedNode::new_unchecked("urn:t"))
    );
    assert_eq!(
        report.results[0].source_shape,
        Term::from(NamedNode::new_unchecked("urn:Q"))
    );
    assert_eq!(report.results[0].messages, [Literal::from("same")]);
    assert!(report.failures.is_empty());
}

/// A root that comes to target a node another root targets already, both with one property
/// shape, introduces no finding: the other route had it. That is asked of the pair alone, whose
/// query is a task of its thread as any other (`validate::tests::Query`).
#[test]
fn a_finding_another_root_had_before_is_not_reported() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    insert(
        &mut tx,
        ":A sh:targetSubjectsOf :enterA ; sh:property :Q .
         :B sh:targetSubjectsOf :enterB ; sh:property :Q .
         :Q sh:path :p ; sh:message \"same\" ; sh:sparql :check .
         :check sh:select 'SELECT $this WHERE {}' .
         :t :enterB :o .",
    );
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    insert(&mut tx, ":t :enterA :o .");
    let (before, after) = (tx.base(), tx.pending_snapshot());
    let shapes = compile(before, DEFAULT).unwrap();
    let resources = Resources::default();
    let changed: Vec<_> = tx.inserted().collect();
    let had = crate::validate(before, &shapes, DEFAULT, &resources).unwrap();
    assert_eq!(had.results.len(), 1, "{had:?}");
    let report =
        crate::validate_changes(before, &after, &shapes, DEFAULT, &changed, &resources).unwrap();
    assert!(report.results.is_empty(), "{report:?}");
}

fn equality_write(reading: bool, inferred: bool) -> (Snapshot, Snapshot) {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let iri = |name| NamedNode::new_unchecked(name);
    let same_as = tx.intern(iri(SAME_AS).as_ref().into());
    tx.read_equality_as(reading.then_some(same_as));
    tx.insert(
        Quad::new(
            iri("urn:a"),
            iri("urn:p"),
            iri("urn:o"),
            GraphName::DefaultGraph,
        )
        .as_ref(),
    );
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    let a = tx.lookup(iri("urn:a").as_ref().into()).unwrap();
    let b = tx.intern(iri("urn:b").as_ref().into());
    if inferred {
        tx.insert_inferred(EncodedTriple::new(a, same_as, b));
    } else {
        tx.insert(Quad::new(iri("urn:a"), iri(SAME_AS), iri("urn:b"), iri("urn:g")).as_ref());
    }
    (tx.base().clone(), tx.pending_snapshot())
}

/// Without an equality reading, an asserted equality write leaves reads as stored.
#[test]
fn asserted_same_as_without_a_reading_keeps_the_equality_expansion() {
    let (before, after) = equality_write(false, false);
    assert!(!equality_changes(Some(&before), Some(&after)));
}

/// With materialised equality, changed inferred statements are read as stored.
#[test]
fn materialised_equality_keeps_the_equality_expansion() {
    let (before, after) = equality_write(false, true);
    assert!(!equality_changes(Some(&before), Some(&after)));
}

/// Compact reads can change after a named-graph assertion or an inference of equality.
#[test]
fn compact_same_as_changes_the_equality_expansion() {
    for inferred in [false, true] {
        let (before, after) = equality_write(true, inferred);
        assert!(
            equality_changes(Some(&before), Some(&after)),
            "inferred={inferred}"
        );
    }
}

/// An incremental seed counts each identity once, with whole-root validation above
/// the affected-node limit.
#[test]
fn seeds_count_distinct_class_members_against_the_affected_limit() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let iri = |name: &str| NamedNode::new_unchecked(format!("urn:{name}"));
    let root = iri("root");
    let predicate = iri("p");
    let value = iri("value");
    let same_as = NamedNode::new_unchecked(SAME_AS);
    let same_as_id = tx.intern(same_as.as_ref().into());
    tx.read_equality_as(Some(same_as_id));
    for i in 0..super::MAX_AFFECTED - 2 {
        tx.insert(
            Quad::new(
                root.clone(),
                same_as.clone(),
                iri(&format!("alias{i}")),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    insert(
        &mut tx,
        ":S sh:targetNode :root ; sh:path :p ; sh:maxCount 0 .
         :T sh:targetNode :small ; sh:path ( :p2 :end ) ; sh:maxCount 0 .",
    );
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    let shapes = compile(tx.base(), DEFAULT).unwrap();
    let classes = tx.base().equality_classes();
    let shape = shapes.targeted().next().unwrap();
    let resources = Resources::default();
    let budget = resources.memory.part();
    for (subject, object, expected) in [
        (root.clone(), root.clone(), Some(super::MAX_AFFECTED - 1)),
        (root, value.clone(), Some(super::MAX_AFFECTED)),
        (iri("alias0"), value.clone(), Some(super::MAX_AFFECTED)),
        (iri("extra"), value, None),
    ] {
        tx.insert(Quad::new(subject, predicate.clone(), object, GraphName::DefaultGraph).as_ref());
        let changed: Vec<_> = tx.inserted().collect();
        let seeds = super::seeds(
            &shapes,
            shape,
            &changed,
            None,
            classes.as_deref(),
            &resources,
            &budget,
        )
        .unwrap();
        assert_eq!(seeds.map(|seeds| seeds.len()), expected);
    }

    // Past the cutoff the next root is validated whole too: the before view
    // can serve its forward path, and the backward walk never reads :p2.
    insert(&mut tx, ":small :p2 :other .");
    let before = WalkProbe {
        view: tx.base(),
        predicate: tx.lookup(iri("p2").as_ref().into()).unwrap(),
        forward: false,
        walked: AtomicBool::new(false),
    };
    let pending = tx.pending_snapshot();
    let after = WalkProbe {
        view: &pending,
        predicate: before.predicate,
        forward: false,
        walked: AtomicBool::new(false),
    };
    let changed: Vec<_> = tx.inserted().collect();
    let report = super::validate_changes_with_probe(
        [&before, &after],
        &shapes,
        DEFAULT,
        &changed,
        &resources,
        super::MAX_AFFECTED,
    )
    .unwrap();
    let expected: BTreeSet<_> = full(&pending, &shapes, &resources)
        .difference(&full(tx.base(), &shapes, &resources))
        .cloned()
        .collect();
    assert_eq!(keys(&report), expected);
    assert!(!before.walked.load(Ordering::Relaxed));
}

/// A class above the seed limit must leave enough of the envelope for whole validation.
#[test]
fn a_class_above_the_seed_limit_falls_back_within_the_full_validation_envelope() {
    assert_seed_fallback_within_the_full_validation_envelope(100_001);
}

/// Two other distinct endpoints can take a class below the limit past it in one batch.
#[test]
fn a_class_and_two_other_endpoints_fall_back_within_the_full_validation_envelope() {
    assert_seed_fallback_within_the_full_validation_envelope(99_999);
}

/// A named assertion can hide a default copy seen by a SPARQL constraint.
#[test]
fn named_assertion_hides_an_expanded_default_copy_from_a_sparql_constraint() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    compact(&mut tx);
    insert(
        &mut tx,
        ":a :p :o . :b owl:sameAs :a . :h { :other :unrelated :other . }
         :S sh:targetNode :b ; sh:sparql [ sh:select '''
             SELECT $this WHERE { FILTER NOT EXISTS { <urn:b> <urn:p> <urn:o> } }
         ''' ] .",
    );
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    insert(&mut tx, ":h { :b :p :o . }");
    assert_matches_full(
        &tx,
        DEFAULT_DATA,
        &Resources::default(),
        crate::Component::Sparql,
    );
}

/// Disjoint classes that fit together must fit regardless of representative order.
#[test]
fn disjoint_seed_classes_fit_within_the_full_validation_envelope() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    compact(&mut tx);
    let iri = |name: &str| NamedNode::new_unchecked(format!("urn:{name}"));
    let large = iri("largeRep");
    let small = iri("smallRep");
    let alias = iri("largeAlias");
    let [large_id, small_id, alias_id] =
        [&large, &small, &alias].map(|node| tx.intern(node.as_ref().into()));
    assert!(large_id < small_id && small_id < alias_id);
    insert(
        &mut tx,
        ":largeRep owl:sameAs :largeAlias . :S sh:targetNode :largeAlias ; sh:closed true .",
    );
    let same_as = NamedNode::new_unchecked(SAME_AS);
    for (root, prefix, count) in [(large, "large", 47_998), (small, "small", 6_999)] {
        for i in 0..count {
            tx.insert(
                Quad::new(
                    root.clone(),
                    same_as.clone(),
                    iri(&format!("{prefix}{i}")),
                    GraphName::DefaultGraph,
                )
                .as_ref(),
            );
        }
    }
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    let classes = tx.base().equality_classes().unwrap();
    assert_eq!(classes.representative(alias_id), large_id);
    assert_eq!(classes.members_of(&large_id.raw()).len(), 48_000);
    assert_eq!(classes.members_of(&small_id.raw()).len(), 7_000);
    insert(&mut tx, ":g { :largeAlias :p :smallRep . }");
    let graph = tx.lookup(iri("g").as_ref().into()).unwrap();
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(512 * 1024), None),
        ..Resources::default()
    };
    assert_matches_full(
        &tx,
        Selection::of(GraphSelector::Exact(graph)),
        &resources,
        crate::Component::Closed,
    );
}

/// A first batch of singleton endpoints fits in the full validation envelope.
#[test]
fn singleton_seed_batch_fits_within_the_full_validation_envelope() {
    assert_closed_seed_batches_fit(nrese_exec::POLL_UNITS, |i| {
        (format!("urn:s{i}"), "urn:p".into(), format!("urn:o{i}"))
    });
}

/// Under the same envelope, repeated endpoints in the first batch still leave room
/// for the next batch and the gate finds the same new closed-shape violation as Full.
#[test]
fn repeated_seed_endpoints_fit_within_the_full_validation_envelope() {
    assert_closed_seed_batches_fit(8_192, |i| {
        let subject = if i == 0 { "urn:s0" } else { "urn:x" };
        (subject.into(), format!("urn:p{i}"), "urn:y".into())
    });
}

fn assert_closed_seed_batches_fit(rows: u32, terms: impl Fn(u32) -> (String, String, String)) {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    compact(&mut tx);
    insert(
        &mut tx,
        ":a owl:sameAs :b . :S sh:targetNode :s0 ; sh:closed true .",
    );
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    let graph = NamedNode::new_unchecked("urn:g");
    for i in 0..rows {
        let (subject, predicate, object) = terms(i);
        tx.insert(
            Quad::new(
                NamedNode::new_unchecked(subject),
                NamedNode::new_unchecked(predicate),
                NamedNode::new_unchecked(object),
                graph.clone(),
            )
            .as_ref(),
        );
    }
    let graph = tx.lookup(graph.as_ref().into()).unwrap();
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(112 * 1024), None),
        ..Resources::default()
    };
    assert_matches_full(
        &tx,
        Selection::of(GraphSelector::Exact(graph)),
        &resources,
        crate::Component::Closed,
    );
}

fn assert_matches_full(
    tx: &Transaction<'_>,
    data: Selection,
    resources: &Resources,
    component: crate::Component,
) {
    let before = tx.base();
    let after = tx.pending_snapshot();
    assert!(before.shares_equality(&after));
    let shapes = compile(before, DEFAULT).unwrap();
    let full = |view| crate::validate(view, &shapes, data, resources).unwrap();
    let earlier = full(before);
    let later = full(&after);
    assert!(earlier.results.is_empty(), "{earlier:?}");
    assert_eq!(later.results.len(), 1, "{later:?}");
    assert_eq!(later.results[0].component.as_str(), component.iri());
    let changed: Vec<_> = tx.inserted().collect();
    let report =
        crate::validate_changes(before, &after, &shapes, data, &changed, resources).unwrap();
    assert_eq!(keys(&report), keys(&later));
    assert!(report.failures.is_empty());
}

fn assert_seed_fallback_within_the_full_validation_envelope(class_size: usize) {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    compact(&mut tx);
    let root = NamedNode::new_unchecked("urn:root");
    let same_as = NamedNode::new_unchecked(SAME_AS);
    for i in 1..class_size {
        tx.insert(
            Quad::new(
                root.clone(),
                same_as.clone(),
                NamedNode::new_unchecked(format!("urn:alias{i}")),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    insert(
        &mut tx,
        ":S sh:targetNode :focus ; sh:path :p ; sh:maxCount 0 .",
    );
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    insert(&mut tx, ":root :p :o . :focus :p :o .");
    let before = tx.base();
    let after = tx.pending_snapshot();
    assert!(before.shares_equality(&after));
    let classes = before.equality_classes().unwrap();
    let root = before.lookup(root.as_ref().into()).unwrap();
    assert_eq!(classes.class_of(root).unwrap().len(), class_size);
    let shapes = compile(before, DEFAULT).unwrap();
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(512 * 1024), None),
        ..Resources::default()
    };
    let expected: BTreeSet<_> = full(&after, &shapes, &resources)
        .difference(&full(before, &shapes, &resources))
        .cloned()
        .collect();
    assert_eq!(expected.len(), 1);
    let changed: Vec<_> = tx.inserted().collect();
    let report =
        crate::validate_changes(before, &after, &shapes, DEFAULT, &changed, &resources).unwrap();
    assert_eq!(keys(&report), expected);
    assert!(report.failures.is_empty());
}

/// A view that notes whether `predicate` was followed: from a subject (`forward`), or from an
/// object back.
struct WalkProbe<'a> {
    view: &'a Snapshot,
    predicate: TermId,
    forward: bool,
    walked: AtomicBool,
}

impl<'v> ReadView for WalkProbe<'v> {
    fn quads_for_pattern_in<'a>(
        &'a self,
        model: ReadModel,
        pattern: &QuadPattern,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a, 'v> {
        if pattern.predicate == Some(self.predicate)
            && pattern.subject.is_some() == self.forward
            && pattern.object.is_none() == self.forward
        {
            self.walked.store(true, Ordering::Relaxed);
        }
        self.view.quads_for_pattern_in(model, pattern)
    }

    fn named_graphs<'a>(&'a self) -> impl Iterator<Item = TermId> + use<'a, 'v> {
        ReadView::named_graphs(self.view)
    }

    fn contains_named_graph(&self, graph: TermId) -> bool {
        ReadView::contains_named_graph(self.view, graph)
    }

    fn lookup(&self, term: TermRef<'_>) -> Option<TermId> {
        self.view.lookup(term)
    }

    fn decode(&self, id: TermId) -> Option<Term> {
        self.view.decode(id)
    }

    fn decode_quad(&self, quad: EncodedQuad) -> Option<Quad> {
        self.view.decode_quad(quad)
    }

    fn snapshot(&self) -> Option<&Snapshot> {
        Some(self.view)
    }

    fn evaluation_snapshot(&self) -> Result<Cow<'_, Snapshot>, QueryEvaluationError> {
        Ok(Cow::Borrowed(self.view))
    }
}

/// Spec (docs/design/shacl.md, commit gate): where a focus node fails after a change, the state
/// before is validated for the failures that were there, and only a SPARQL constraint fails. So a
/// closed shape without one is not validated again.
#[test]
fn a_closed_shape_without_sparql_is_not_validated_for_the_failures_before() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    insert(
        &mut tx,
        ":A sh:targetSubjectsOf :mark ; sh:closed true ; sh:ignoredProperties ( :mark :q ) ;
             sh:property [ sh:path :p ; sh:lessThan :q ] .
         :B sh:targetNode :x ; sh:sparql :check .
         :check sh:select '''SELECT $this ?failure WHERE { BIND(true AS ?failure) }''' .
         :s :mark :yes ; :p 2 ; :q 1 .",
    );
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    for quad in quads(":s :mark :yes .") {
        assert!(tx.remove(quad.as_ref()));
    }
    let changed: Vec<_> = tx.deleted().collect();
    let shapes = compile(tx.base(), DEFAULT).unwrap();
    let q = NamedNode::new_unchecked("urn:q");
    let pending = tx.pending_snapshot();
    let [before, after] = [tx.base(), &pending].map(|view| WalkProbe {
        view,
        predicate: tx.lookup(q.as_ref().into()).unwrap(),
        forward: true,
        walked: AtomicBool::new(false),
    });
    let report = super::validate_changes_with_probe(
        [&before, &after],
        &shapes,
        DEFAULT,
        &changed,
        &Resources::default(),
        super::MAX_AFFECTED,
    )
    .unwrap();
    assert!(
        report.results.is_empty() && report.failures.is_empty(),
        "{report:?}"
    );
    assert!(
        !before.walked.load(Ordering::Relaxed),
        "the closed shape was validated before"
    );
}

/// SHACL design §7: full validation for a cycle only when an active target can
/// reach it through active shapes.
#[test]
fn checkout_only_cycles_reachable_from_an_active_target_need_full_validation() {
    const LUBM: &str = include_str!("../../../../benches/fast/shapes/lubm.ttl");
    let detached_cycle = "
        <urn:loop> a sh:NodeShape ; sh:node <urn:loop> .
    ";
    let through_deactivated = "
        <urn:target> sh:targetNode <urn:x> ; sh:node <urn:disabled> .
        <urn:disabled> sh:deactivated true ; sh:node <urn:loop> .
        <urn:loop> a sh:NodeShape ; sh:node <urn:loop> .
    ";
    for (case, turtle, expected) in [
        ("shared", SHARED_SHAPES.to_owned(), false),
        ("LUBM", LUBM.to_owned(), false),
        ("targeted cycle", CYCLIC_SHAPES.to_owned(), true),
        ("untargeted cycle", format!("{LUBM}{detached_cycle}"), false),
        (
            "deactivated route",
            format!("@prefix sh: <http://www.w3.org/ns/shacl#> . {through_deactivated}"),
            false,
        ),
    ] {
        let shapes = compile(&snapshot(&turtle), DEFAULT).unwrap();
        assert_eq!(shapes.has_cycles, expected, "{case}");
    }
}

fn keys(report: &ValidationReport) -> BTreeSet<String> {
    report.results.iter().map(|r| format!("{r:?}")).collect()
}

fn full(view: &Snapshot, shapes: &Shapes, resources: &Resources) -> BTreeSet<String> {
    keys(&crate::validate(view, shapes, DEFAULT, resources).unwrap())
}

/// The change's results are full validation's after less its before (SHACL design §7),
/// also past the reverse route search's limit, where the change validation compares
/// with whole validations of the candidate's targeted ancestors instead. `ex:Q`'s result
/// at `ex:v` is reached from `ex:A` once `ex:v` is a `ex:C`; it was there before only if
/// `ex:y1`, one of `ex:v`'s likers, is a `ex:D` (a route through `ex:B` and `ex:R`).
#[test]
fn past_the_route_limit_the_change_validation_answers_as_full_validation() {
    let shapes = "
        @prefix ex: <http://example.com/> .
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
        ex:A sh:targetClass ex:C ; sh:property ex:Q .
        ex:B sh:targetClass ex:D ; sh:property ex:R .
        ex:R sh:path ex:likes ; sh:property ex:Q .
        ex:Q sh:path ex:age ; sh:datatype xsd:integer .
        ex:v ex:age \"x\" .
        ex:y1 ex:likes ex:v . ex:y2 ex:likes ex:v . ex:y3 ex:likes ex:v .
        ex:y4 ex:likes ex:v . ex:y5 ex:likes ex:v .
    ";
    for (case, extra, introduced) in [
        ("there before through ex:B", "ex:y1 a ex:D .", 0),
        ("new", "", 1),
    ] {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let turtle = format!("{shapes} @prefix ex: <http://example.com/> . {extra}");
        for quad in RdfParser::from_format(RdfFormat::Turtle).for_slice(turtle.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        tx.commit().unwrap();
        let before = engine.snapshot();
        let shapes = compile(&before, DEFAULT).unwrap();
        let mut tx = engine.transaction();
        let change = "@prefix ex: <http://example.com/> . ex:v a ex:C .";
        for quad in RdfParser::from_format(RdfFormat::Turtle).for_slice(change.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        let changed: Vec<_> = tx.inserted().collect();
        let after = tx.pending_snapshot();
        let resources = Resources::default();
        let expected: BTreeSet<String> = full(&after, &shapes, &resources)
            .difference(&full(&before, &shapes, &resources))
            .cloned()
            .collect();
        assert_eq!(expected.len(), introduced, "{case}: the full difference");
        // 2 visits: the walk from (ex:Q, ex:v) stops at ex:R's likers.
        for limit in [super::MAX_AFFECTED, 2] {
            let report = super::validate_changes_with_probe(
                [&before, &after],
                &shapes,
                DEFAULT,
                &changed,
                &resources,
                limit,
            )
            .unwrap();
            assert_eq!(keys(&report), expected, "{case}, route limit {limit}");
        }
    }
}

/// SHACL Core targets designate the same foci in a point lookup as in a full
/// enumeration, including class targets inherited through rdfs:subClassOf.
#[test]
fn a_target_point_lookup_agrees_with_full_enumeration() {
    let view = snapshot(
        "
        @prefix ex: <http://example.com/> .
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        ex:Node sh:targetNode ex:explicit .
        ex:Class sh:targetClass ex:Super .
        ex:Subject sh:targetSubjectsOf ex:p .
        ex:Object sh:targetObjectsOf ex:p .
        ex:sub a ex:Sub .
        ex:direct a ex:Super .
        ex:Sub rdfs:subClassOf ex:Super .
        ex:subject ex:p ex:object .
        ",
    );
    let shapes = compile(&view, DEFAULT).unwrap();
    let resources = Resources::default();
    let validator = Validator::new(&view, &shapes, DEFAULT, &resources);
    let nodes = ["explicit", "sub", "direct", "subject", "object"].map(|name| {
        let node = NamedNode::new_unchecked(format!("http://example.com/{name}"));
        view.lookup(node.as_ref().into()).unwrap()
    });
    for shape in shapes.targeted() {
        let shape = &shapes.shapes[shape];
        let listed = validator.focus_nodes(shape);
        for node in nodes {
            assert_eq!(
                validator.is_focus(shape, node),
                listed.contains(&node),
                "shape {:?}, focus {node:?}",
                shape.node,
            );
        }
    }
}
