//! What a store answers follows its data, never which of two terms it named first (the one with
//! the lower id). Random datasets made for the rules: cycles of equivalent classes and
//! properties, inclusions and restrictions over them, and statements in named graphs whose
//! inferences fall in the default graph. Each is held by stores given two orders of its fresh
//! names, and compared by value: a blank node keeps its label in every store.
//!
//! Every edit is committed past the pipeline and the store closed anew, so neither a writer's
//! verdict nor its maintenance of the closure is part of a comparison.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use nrese_engine::{EncodedQuad, GraphSelector, QuadPattern, ReadModel, Snapshot};
use nrese_rdf::{GraphName, NamedNode, Quad, Term};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_reasoner::rulesets::Ruleset;
use nrese_shacl::{Selection, ValidationReport, validate, validate_changes};
use nrese_sparql::{GraphAccess, GraphPatterns, Resources};

use crate::ontology_generator::{SchemaIn, random_dataset, rng};
use crate::{ReadContext, ReadScope, StatementPattern, StoreConfig, StoreService};

const PREFIXES: &str = "PREFIX ex: <http://example.org/> \
                        PREFIX owl: <http://www.w3.org/2002/07/owl#> \
                        PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
                        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
                        PREFIX sh: <http://www.w3.org/ns/shacl#> ";

/// A second order of the fresh names in `quads`: the terms, each once, the last to occur first.
/// A store given them first ([`name`]) numbers most pairs of them the other way round. Not every
/// pair: a term the store names on its own keeps its place, and so may one that a later change
/// brings in.
pub(crate) fn in_reverse<'a>(quads: impl IntoIterator<Item = &'a Quad>) -> Vec<Term> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for quad in quads {
        let graph = match &quad.graph_name {
            GraphName::NamedNode(node) => Some(node.clone().into()),
            GraphName::BlankNode(node) => Some(node.clone().into()),
            GraphName::DefaultGraph => None,
        };
        let triple = [
            quad.subject.clone().into(),
            quad.predicate.clone().into(),
            quad.object.clone(),
        ];
        terms.extend(
            (triple.into_iter().chain(graph)).filter(|term: &Term| seen.insert(term.clone())),
        );
    }
    terms.reverse();
    terms
}

/// Gives `terms` their ids in `store`, in this order; no statement holds them yet.
pub(crate) fn name(store: &StoreService, terms: &[Term]) {
    let tx = store.engine().transaction();
    for term in terms {
        tx.intern(term.as_ref());
    }
}

/// How many cases a test draws, whatever the seed: 24, or 200 in the nightly tier. While they
/// lack the coverage its last assertion asks for, it draws on (up to ten times as many), so
/// that coverage never depends on the seed.
fn cases() -> usize {
    match std::env::var("NRESE_CHECK_TIER").as_deref() == Ok("nightly") {
        true => 200,
        false => 24,
    }
}

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.org/{local}"))
}

fn parse(trig: &str) -> Vec<Quad> {
    RdfParser::from_format(RdfFormat::TriG)
        .for_slice(format!("{PREFIXES}\n{trig}").as_bytes())
        .map(|quad| quad.expect("a drawn dataset"))
        .collect()
}

fn drawn(next: &mut dyn FnMut(usize) -> usize) -> Vec<Quad> {
    let dataset = random_dataset(next, SchemaIn::AnyGraph);
    let lines: Vec<String> = dataset.iter().map(ToString::to_string).collect();
    parse(&lines.join("\n"))
}

fn written(quads: &[Quad]) -> String {
    quads.iter().map(|quad| format!("{quad} .\n")).collect()
}

#[derive(Default)]
struct Edit {
    insert: Vec<Quad>,
    remove: Vec<Quad>,
}

fn commit(store: &StoreService, edit: &Edit) {
    let mut tx = store.engine().transaction();
    for quad in &edit.remove {
        tx.remove(quad.as_ref());
    }
    for quad in &edit.insert {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    store.rematerialise(Ruleset::Owl2Rl).unwrap();
    store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
}

/// A store of `data` under OWL 2 RL that names the terms `first` before any other.
fn closed(config: StoreConfig, first: &[Term], data: &[Quad]) -> StoreService {
    let store = StoreService::new(config).unwrap();
    name(&store, first);
    let edit = Edit {
        insert: data.to_vec(),
        ..Edit::default()
    };
    commit(&store, &edit);
    store
}

/// Every statement a reader of `scope` reads.
fn read(store: &StoreService, scope: ReadScope) -> BTreeSet<String> {
    store
        .statements(&ReadContext::new(scope), &StatementPattern::default())
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// Spec (docs/design/reasoner-provenance.md; `crate::support`): a reader by support of the
/// graphs `R` sees an inferred statement exactly when the statements in `R` derive it. So it
/// reads what a reader of every graph reads of a store that holds only `R`, in two orders of
/// the fresh names.
#[test]
fn seeded_a_restricted_reader_reads_the_closure_of_its_own_graphs_in_either_order() {
    let mut next = rng(0x0dde_7ead_2026_1222);
    let hidden = GraphName::NamedNode(iri("g2"));
    let reader = ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            graphs: vec![iri("g1").into_string()],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }));
    let (cases, mut hides, mut wrong) = (cases(), 0, Vec::new());
    for case in 0..10 * cases {
        if case >= cases && hides > cases {
            break;
        }
        let data = drawn(&mut next);
        let own: Vec<Quad> = (data.iter())
            .filter(|quad| quad.graph_name != hidden)
            .cloned()
            .collect();
        let reference = closed(StoreConfig::in_memory(), &in_reverse(&own), &own);
        let expected = read(&reference, ReadScope::All);
        for (order, first) in [
            ("as they occur", Vec::new()),
            ("in a second order", in_reverse(&data)),
        ] {
            let store = closed(StoreConfig::in_memory(), &first, &data);
            let told = read(&store, reader.clone());
            hides += usize::from(read(&store, ReadScope::All) != told);
            if told != expected {
                wrong.push(format!(
                    "case {case}, terms named {order}: missing {:#?}, not derived {:#?}\n{}",
                    expected.difference(&told).collect::<Vec<_>>(),
                    told.difference(&expected).collect::<Vec<_>>(),
                    written(&data)
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} stores answer otherwise:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    assert!(hides > cases, "only {hides} stores hold more than is read");
}

/// Shapes over the generator's classes and properties, which its cycles make equivalent: class
/// targets, `sh:class`, and `sh:node` over a property's values.
fn drawn_shapes(next: &mut dyn FnMut(usize) -> usize) -> Vec<Quad> {
    let mut class = || format!("ex:C{}", next(5));
    let [a, b, c, d, e] = [(); 5].map(|()| class());
    let mut property = || format!("ex:p{}", next(4));
    let [p, q, r, s, t] = [(); 5].map(|()| property());
    parse(&format!(
        "ex:shapes {{
            ex:S0 sh:targetClass {a} ; sh:property ex:P0 . ex:P0 sh:path {p} ; sh:minCount 1 .
            ex:S1 sh:targetClass {b} ; sh:class {c} .
            ex:S2 sh:targetSubjectsOf {q} ; sh:property ex:P1 . ex:P1 sh:path {r} ; sh:node ex:N .
            ex:N sh:class {d} ; sh:property ex:P2 . ex:P2 sh:path {s} ; sh:maxCount 1 .
            ex:S3 sh:targetObjectsOf {t} ; sh:not ex:M . ex:M sh:class {e} .
        }}"
    ))
}

fn stored(snapshot: &Snapshot, model: ReadModel) -> BTreeSet<EncodedQuad> {
    snapshot
        .stored()
        .quads_for_pattern_in(model, &QuadPattern::all())
        .collect()
}

/// Results and how many copies of each.
type Findings = BTreeMap<String, usize>;

/// The results of `report`, which has no failure: nothing in these shapes can fail.
fn findings(report: &ValidationReport) -> Findings {
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let mut findings = Findings::new();
    for result in &report.results {
        *findings.entry(format!("{result:?}")).or_default() += 1;
    }
    findings
}

/// Each result that `found` holds in another number of copies than `expected`.
fn differing(expected: &Findings, found: &Findings) -> Vec<String> {
    let keys: BTreeSet<&String> = expected.keys().chain(found.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let copies = |findings: &Findings| findings.get(key).copied().unwrap_or_default();
            let (expected, found) = (copies(expected), copies(found));
            (expected != found).then(|| format!("{key}: expected {expected}, found {found}"))
        })
        .collect()
}

/// The full reports before and after an edit, and the change's own.
struct Reports {
    before: Findings,
    after: Findings,
    change: Findings,
}

/// The reports of each edit, in a store that names the terms `first` before any other. A
/// `compact` store keeps the closure over one term of each equality class, the one it named
/// first.
fn reports(compact: bool, first: &[Term], start: &[Quad], edits: &[Edit]) -> Vec<Reports> {
    let config = StoreConfig {
        equality_compact: compact,
        ..StoreConfig::in_memory()
    };
    let store = closed(config, first, start);
    let snapshot = || store.read_snapshot(None).unwrap();
    let mut before = snapshot();
    let shapes_graph = before.lookup(iri("shapes").as_ref().into()).unwrap();
    let shapes = nrese_shacl::compile(
        &before,
        Selection::asserted(GraphSelector::Exact(shapes_graph)),
    )
    .unwrap_or_else(|errors| panic!("{errors:?}"));
    let data = Selection::of(GraphSelector::Any).excluding(shapes_graph);
    let resources = Resources::default();
    let full = |snapshot: &Snapshot| {
        findings(&validate(snapshot, &shapes, data, &resources).expect("nothing stops it"))
    };
    (edits.iter())
        .map(|edit| {
            commit(&store, edit);
            let after = snapshot();
            let changed: Vec<EncodedQuad> = [ReadModel::Asserted, ReadModel::Inferred]
                .into_iter()
                .flat_map(|model| {
                    let (old, new) = (stored(&before, model), stored(&after, model));
                    old.symmetric_difference(&new).copied().collect::<Vec<_>>()
                })
                .collect();
            let report = validate_changes(&before, &after, &shapes, data, &changed, &resources)
                .expect("nothing stops it");
            let reports = Reports {
                before: full(&before),
                after: full(&after),
                change: findings(&report),
            };
            before = after;
            reports
        })
        .collect()
}

/// Spec (docs/design/shacl.md, commit gate): validation of a change reports exactly what full
/// validation finds after it and not before, each once, over the inferred statements too. SHACL
/// section 3.4: a report is a function of the data graph and the shapes graph, so every report
/// is the same in a second order of the fresh names, copy for copy.
#[test]
fn seeded_changes_under_the_rules_validate_alike_in_either_order() {
    let mut next = rng(0x5ac1_0dde_2026_1222);
    let (cases, mut introducing, mut wrong) = (cases(), 0, Vec::new());
    for case in 0..10 * cases {
        if case >= cases && introducing > cases / 4 {
            break;
        }
        let mut data = drawn(&mut next);
        let shapes = drawn_shapes(&mut next);
        let start: Vec<Quad> = shapes.into_iter().chain(data.clone()).collect();
        let spare = drawn(&mut next);
        let edits: Vec<Edit> = (0..3)
            .map(|_| {
                let remove: Vec<Quad> = (0..next(3))
                    .map(|_| data.swap_remove(next(data.len())))
                    .collect();
                let insert: Vec<Quad> = (0..1 + next(2))
                    .map(|_| spare[next(spare.len())].clone())
                    .collect();
                Edit { insert, remove }
            })
            .collect();
        let edited = edits
            .iter()
            .flat_map(|edit| edit.insert.iter().chain(&edit.remove));
        let reversed = in_reverse(start.iter().chain(edited));
        let compact = case % 2 == 1;
        let first_order = reports(compact, &[], &start, &edits);
        let second_order = reports(compact, &reversed, &start, &edits);
        for (step, (one, other)) in first_order.iter().zip(&second_order).enumerate() {
            let expected: Findings = (one.after.keys())
                .filter(|key| !one.before.contains_key(*key))
                .map(|key| (key.clone(), 1))
                .collect();
            introducing += usize::from(!expected.is_empty());
            for (what, expected, found) in [
                ("the change's report", &expected, &one.change),
                ("the second order's change report", &expected, &other.change),
                ("the second order's full before", &one.before, &other.before),
                ("the second order's full after", &one.after, &other.after),
            ] {
                let differing = differing(expected, found);
                if !differing.is_empty() {
                    let edits: Vec<String> = (edits[..=step].iter())
                        .map(|edit| {
                            format!(
                                "insert\n{}remove\n{}",
                                written(&edit.insert),
                                written(&edit.remove)
                            )
                        })
                        .collect();
                    wrong.push(format!(
                        "case {case}, compact {compact}, step {step}, {what}: {differing:#?}\n{}{}",
                        written(&start),
                        edits.concat()
                    ));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} reports differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    assert!(
        introducing > cases / 4,
        "only {introducing} edits introduced a result"
    );
}
