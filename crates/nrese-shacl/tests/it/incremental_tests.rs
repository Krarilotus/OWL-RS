//! Incremental validation (C2) against full validation: on random data and random changes,
//! the results `validate_changes` reports are exactly those full validation finds after
//! the change and not before, each once, in two orders of the fresh names.

use nrese_engine::{Engine, EngineConfig, GraphSelector, Snapshot, TermId};
use nrese_rdf::vocab::xsd;
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_shacl::{Selection, Shapes, ValidationReport, compile, validate, validate_changes};
use nrese_sparql::{QueryEvaluationError, Resources};

use super::change_differential::case::{in_reverse, name};
use super::change_differential::observe::{
    Deviation, Observation, Observer, ResultTerm, clean_deviation, compare, difference,
};

const EX: &str = "http://example.com/";
const SHAPES_GRAPH: &str = "http://example.com/shapes";
const DATA: Selection = Selection::of(GraphSelector::Exact(TermId::DEFAULT_GRAPH));

const SHAPES: &str = r#"
@prefix ex: <http://example.com/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
ex:S1 a sh:NodeShape ; sh:targetClass ex:C0 ;
  sh:property [ sh:path ex:p0 ; sh:minCount 1 ; sh:maxCount 2 ] ;
  sh:property [ sh:path ( ex:p1 ex:p2 ) ; sh:class ex:C1 ] .
ex:S2 a sh:NodeShape ; sh:targetSubjectsOf ex:p3 ;
  sh:property [ sh:path [ sh:inversePath ex:p0 ] ; sh:maxCount 1 ] ;
  sh:node ex:S3 .
ex:S3 a sh:NodeShape ;
  sh:property [ sh:path [ sh:zeroOrMorePath ex:p1 ] ; sh:nodeKind sh:IRI ] ;
  sh:property [ sh:path ex:p2 ; sh:lessThan ex:p3 ] .
ex:S4 a sh:NodeShape ; sh:targetObjectsOf ex:p2 ;
  sh:or ( [ sh:class ex:C2 ] [ sh:path ex:p0 ; sh:minCount 1 ] ) .
ex:S5 a sh:NodeShape ; sh:targetNode ex:n0 , ex:n1 ;
  sh:property [ sh:path ( [ sh:inversePath ex:p1 ] ex:p0 ) ; sh:datatype <http://www.w3.org/2001/XMLSchema#integer> ] ;
  sh:not [ sh:class ex:C1 ] .
"#;

pub(super) struct Rng(pub(super) u64);

impl Rng {
    pub(super) fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

fn type_quad(subject: NamedNode, class: NamedNode) -> Quad {
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    Quad::new(subject, rdf_type, class, GraphName::DefaultGraph)
}

fn random_quad(rng: &mut Rng) -> Quad {
    let node = |rng: &mut Rng| ex(&format!("n{}", rng.below(12)));
    let class = |rng: &mut Rng| ex(&format!("C{}", rng.below(3)));
    let subject = node(rng);
    match rng.below(16) {
        0 | 4 | 8 | 12 => return type_quad(subject, class(rng)),
        1 => {
            let subclass =
                NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#subClassOf");
            return Quad::new(class(rng), subclass, class(rng), GraphName::DefaultGraph);
        }
        _ => {}
    }
    let predicate = ex(&format!("p{}", rng.below(4)));
    let object: Term = if rng.below(3) == 0 {
        Literal::new_typed_literal(rng.below(5).to_string(), xsd::INTEGER).into()
    } else {
        node(rng).into()
    };
    Quad::new(subject, predicate, object, GraphName::DefaultGraph)
}

const CYCLIC_SHAPES: &str = include_str!("fixtures/cyclic.ttl");
const SHARED_SHAPES: &str = include_str!("fixtures/shared.ttl");

#[test]
fn seeded_incremental_validation_equals_the_difference_of_full_validations() {
    differences_agree(SHAPES, 20_261_002);
}

#[test]
fn seeded_incremental_validation_equals_the_difference_under_shapes_that_refer_back() {
    differences_agree(CYCLIC_SHAPES, 20_261_122);
}

#[test]
fn seeded_incremental_validation_equals_the_difference_under_shapes_reached_from_several_targets() {
    differences_agree(SHARED_SHAPES, 20_261_152);
}

/// SHACL §2.1.6. A deactivated parent reports no result, even if the same
/// property shape later reports a result through an active parent.
#[test]
fn a_deactivated_parent_does_not_hide_a_new_result() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let (before, shapes) = load(&engine, SHARED_SHAPES, [type_quad(ex("n2"), ex("C1"))]);
    let mut tx = engine.transaction();
    tx.insert(type_quad(ex("n2"), ex("C2")).as_ref());
    let changed: Vec<_> = tx.inserted().collect();
    let after = tx.pending_snapshot();
    let report = validate_changes(
        &before,
        &after,
        &shapes,
        DATA,
        &changed,
        &Resources::default(),
    )
    .unwrap();
    assert_eq!(report.results.len(), 1);
    let result = &report.results[0];
    assert_eq!(result.focus_node, Term::from(ex("n2")));
    assert_eq!(result.source_shape, Term::from(ex("P11")));
    assert_eq!(
        result.component.as_str(),
        nrese_shacl::Component::MinCount.iri()
    );
}

/// Spec (SHACL section 2.3.1: a path selects what the SPARQL path does, and `*` and `?` match the
/// zero-length path): a node is its own value node under a path that may be empty, so a change
/// that alters whether it conforms to a nested shape gives it a result, however far from it the
/// changed statement is. The change's report holds it, as full validation does.
#[test]
fn a_change_reaches_the_node_a_path_of_length_zero_starts_from() {
    // Paths, and whether `ex:n` is its own value node. Else its value node is `ex:v`.
    const PATHS: [(&str, Option<&str>); 8] = [
        ("[ sh:zeroOrMorePath ex:p ]", None),
        ("[ sh:zeroOrOnePath ex:p ]", None),
        (
            "( [ sh:zeroOrMorePath ex:p ] [ sh:zeroOrOnePath ex:s ] )",
            None,
        ),
        (
            "[ sh:alternativePath ( ex:s [ sh:zeroOrOnePath ex:p ] ) ]",
            None,
        ),
        ("[ sh:oneOrMorePath [ sh:zeroOrOnePath ex:p ] ]", None),
        ("[ sh:oneOrMorePath ex:p ]", Some("p")),
        ("( [ sh:zeroOrMorePath ex:p ] ex:s )", Some("s")),
        ("( ex:s [ sh:zeroOrMorePath ex:p ] )", Some("s")),
    ];
    // How `ex:S` refers to `ex:N`; what `ex:N` asks of the values of `ex:q`, which the deleted
    // type decides, and of those of `( ex:q ex:r )`, which the deleted statement does; and the
    // component of the result that either deletion introduces at `ex:n`.
    const NESTINGS: [(&str, &str, &str, &str); 3] = [
        (
            "sh:node ex:N",
            "sh:class ex:C",
            "sh:minCount 1",
            "NodeConstraintComponent",
        ),
        (
            "sh:not ex:N",
            "sh:not [ sh:class ex:C ]",
            "sh:maxCount 0",
            "NotConstraintComponent",
        ),
        (
            "sh:qualifiedValueShape ex:N ; sh:qualifiedMinCount 1",
            "sh:class ex:C",
            "sh:minCount 1",
            "QualifiedMinCountConstraintComponent",
        ),
    ];
    let link = |s, p, o| Quad::new(ex(s), ex(p), ex(o), GraphName::DefaultGraph);
    let mut wrong = Vec::new();
    for (path, step) in PATHS {
        for (nesting, of_type, of_statement, component) in NESTINGS {
            for (inner, asks, deleted) in [
                ("ex:q", of_type, type_quad(ex("o"), ex("C"))),
                ("( ex:q ex:r )", of_statement, link("o", "r", "x")),
            ] {
                let mut start = shape_quads(&format!(
                    "@prefix ex: <{EX}> . @prefix sh: <http://www.w3.org/ns/shacl#> .
                     ex:S sh:targetNode ex:n ; sh:path {path} ; {nesting} .
                     ex:N sh:property [ sh:path {inner} ; {asks} ] ."
                ));
                start.extend([type_quad(ex("o"), ex("C")), link("o", "r", "x")]);
                start.extend(step.map(|step| link("n", step, "v")));
                start.push(link(if step.is_some() { "v" } else { "n" }, "q", "o"));
                let reports = reports(&start, &[Change::Remove(deleted)], &[]);
                let row = format!("{path}, {nesting}, {inner}");
                let new: Vec<_> = (reports.after.results.keys())
                    .filter(|key| !reports.before.results.contains_key(key))
                    .map(|key| (key.focus.clone(), key.component.as_str()))
                    .collect();
                let component = format!("http://www.w3.org/ns/shacl#{component}");
                assert_eq!(
                    new,
                    [(ResultTerm::Rdf(ex("n").into()), component.as_str())],
                    "{row}: full validation"
                );
                let deviation = compare(&reports.before, &reports.after, &reports.change);
                if deviation != Deviation::default() {
                    wrong.push(format!("{row}: {deviation:?}"));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} rows deviate:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Spec (docs/design/shacl.md, SHACL-SPARQL: a constraint's query reads the selected graphs as
/// its default graph and any graph by its name): a change in a graph outside the selection can
/// bring a result, or a failure, where a constraint names that graph. The change's report holds
/// it, as full validation does.
#[test]
fn a_change_in_a_graph_that_a_constraint_names_is_checked() {
    let quad = |s, p, o| Quad::new(ex(s), ex(p), ex(o), ex("g"));
    let result = ("$this", [1, 0]);
    for (case, shapes, (select, brings)) in [
        (
            "a target of its own",
            "ex:N sh:targetNode ex:n ; sh:sparql ex:Check .",
            result,
        ),
        (
            "a failure",
            "ex:N sh:targetNode ex:n ; sh:sparql ex:Check .",
            ("$this (true AS ?failure)", [0, 1]),
        ),
        (
            "nested, under a path that may be empty",
            "ex:S sh:targetNode ex:n ; sh:path [ sh:zeroOrOnePath ex:p ] ; sh:node ex:N .
             ex:N sh:sparql ex:Check .",
            result,
        ),
    ] {
        let mut start = shape_quads(&format!(
            r#"@prefix ex: <{EX}> . @prefix sh: <http://www.w3.org/ns/shacl#> .
               {shapes}
               ex:Check sh:select "SELECT {select} WHERE {{ GRAPH <{EX}g> {{ $this <{EX}flag> <{EX}on> }} }}" ."#
        ));
        start.push(quad("a", "b", "c"));
        let reports = reports(&start, &[Change::Insert(quad("n", "flag", "on"))], &[]);
        let found = [&reports.before, &reports.after]
            .map(|report| [report.results.len(), report.failures.len()]);
        assert_eq!(found, [[0, 0], brings], "{case}: full validation");
        assert_eq!(
            compare(&reports.before, &reports.after, &reports.change),
            Deviation::default(),
            "{case}"
        );
    }
}

/// SHACL design §7: if a whole validation or a reverse route search runs out
/// of request memory, the change has no partial report.
#[test]
fn change_validation_returns_the_stop_instead_of_partial_results() {
    let recursive = "
        @prefix ex: <http://example.com/> .
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        ex:T sh:targetClass ex:C ; sh:property ex:Q .
        ex:Q sh:path ex:age ; sh:minCount 1 ; sh:property ex:Q .
    ";
    let hub = "
        @prefix ex: <http://example.com/> .
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        ex:T1 sh:targetClass ex:C ; sh:property ex:Q .
        ex:T2 sh:targetClass ex:D ; sh:property ex:R .
        ex:R sh:path ex:likes ; sh:property ex:Q .
        ex:Q sh:path ex:age ; sh:minCount 1 .
    ";
    for (case, turtle, data) in [
        (
            "cyclic full validation",
            recursive,
            (0..1024)
                .map(|i| type_quad(ex(&format!("y{i}")), ex("C")))
                .collect::<Vec<_>>(),
        ),
        (
            "reverse route search",
            hub,
            (0..1024)
                .map(|i| {
                    Quad::new(
                        ex(&format!("y{i}")),
                        ex("likes"),
                        ex("v"),
                        GraphName::DefaultGraph,
                    )
                })
                .collect(),
        ),
    ] {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let (before, shapes) = load(&engine, turtle, data);
        let mut tx = engine.transaction();
        tx.insert(type_quad(ex("v"), ex("C")).as_ref());
        let changed: Vec<_> = tx.inserted().collect();
        let after = tx.pending_snapshot();
        let resources = Resources {
            memory: nrese_exec::Envelope::new(Some(16 * 1024), None),
            ..Resources::default()
        };
        let outcome = validate_changes(&before, &after, &shapes, DATA, &changed, &resources);
        assert!(
            matches!(outcome, Err(QueryEvaluationError::MemoryLimit(_))),
            "{case}"
        );
    }
}

fn load(
    engine: &Engine,
    shapes_turtle: &str,
    data: impl IntoIterator<Item = Quad>,
) -> (Snapshot, Shapes) {
    let quads: Vec<Quad> = shape_quads(shapes_turtle).into_iter().chain(data).collect();
    load_quads(engine, &quads)
}

/// The shapes of `turtle`, in the shapes graph.
fn shape_quads(turtle: &str) -> Vec<Quad> {
    RdfParser::from_format(RdfFormat::Turtle)
        .for_slice(turtle.as_bytes())
        .map(|quad| {
            let quad = quad.unwrap();
            Quad::new(quad.subject, quad.predicate, quad.object, ex("shapes"))
        })
        .collect()
}

/// Commits `quads`, the shapes among them, and compiles these.
fn load_quads(engine: &Engine, quads: &[Quad]) -> (Snapshot, Shapes) {
    let mut tx = engine.transaction();
    for quad in quads {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let before = engine.snapshot();
    let shapes_id = before
        .lookup(NamedNode::new_unchecked(SHAPES_GRAPH).as_ref().into())
        .unwrap();
    let shapes = compile(
        &before,
        Selection::asserted(GraphSelector::Exact(shapes_id)),
    )
    .unwrap_or_else(|errors| panic!("{errors:?}"));
    (before, shapes)
}

/// On random data and random changes, under `shapes`, the results `validate_changes`
/// reports are exactly those full validation finds after the change and not before, each once,
/// and its failures those of the later validation; and it says of the state after what the later
/// validation does, where the earlier one found nothing. Each round runs in two stores, the second
/// given a second order of the fresh names: every report is the same in both, copy for copy
/// (SHACL section 3.4: a report is a function of the data graph and the shapes graph).
fn differences_agree(shapes_turtle: &str, seed: u64) {
    let mut rng = Rng(nrese_seed::varied(seed));
    let shapes = shape_quads(shapes_turtle);
    // Rounds that introduce results, and among those from a state that conforms.
    let (mut checked, mut from_clean) = (0, 0);
    let covered = |checked: usize, from_clean: usize| checked > 20 && from_clean > 2;
    // Draw on (up to ten times as many cases) until the run covers what the assertion
    // below asks for, so that coverage never depends on the seed (the NI fuzz test's
    // fix, a901e34; seed 66810 of the SPARQL differential tests, 12 October 2026).
    for round in 0..200 * 10 {
        if round >= 200 && covered(checked, from_clean) {
            break;
        }
        let mut data: Vec<Quad> = Vec::new();
        for _ in 0..rng.below(60) {
            let quad = random_quad(&mut rng);
            if !data.contains(&quad) {
                data.push(quad);
            }
        }
        let changes: Vec<Change> = (0..1 + rng.below(6))
            .map(|_| {
                let quad = random_quad(&mut rng);
                if rng.below(2) == 0 || data.is_empty() {
                    Change::Insert(quad)
                } else {
                    // Remove something that is there, mostly.
                    Change::Remove(data[rng.below(data.len() as u64) as usize].clone())
                }
            })
            .collect();
        let start: Vec<Quad> = shapes.iter().chain(&data).cloned().collect();
        let changed = changes.iter().map(|change| match change {
            Change::Insert(quad) | Change::Remove(quad) => quad,
        });
        let reversed = in_reverse(start.iter().chain(changed));
        let one = reports(&start, &changes, &[]);
        let other = reports(&start, &changes, &reversed);
        assert_eq!(
            compare(&one.before, &one.after, &one.change),
            Deviation::default(),
            "round {round}: the change's report differs from the full difference"
        );
        for said in [&one, &other] {
            assert_eq!(
                clean_deviation(&said.before, &said.after, &said.change, false),
                None,
                "round {round}"
            );
        }
        for (what, one, other) in [
            ("full before", &one.before, &other.before),
            ("full after", &one.after, &other.after),
            ("the change's report", &one.change, &other.change),
        ] {
            assert_eq!(
                difference(one, other),
                Deviation::default(),
                "round {round}, {what}: the second order of names reports otherwise"
            );
        }
        let new = |key| !one.before.results.contains_key(key);
        let introduced = one.after.results.keys().any(new);
        checked += usize::from(introduced);
        from_clean += usize::from(introduced && one.before.conforms());
    }
    assert!(
        covered(checked, from_clean),
        "only {checked} rounds introduced results, {from_clean} from a state that conforms"
    );
}

enum Change {
    Insert(Quad),
    Remove(Quad),
}

/// The full reports before and after a change, and the change's own.
struct Reports {
    before: Observation,
    after: Observation,
    change: Observation,
}

/// The reports of `changes` to a store of `start` that names the terms `first` before any other.
fn reports(start: &[Quad], changes: &[Change], first: &[Term]) -> Reports {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    name(&engine, first);
    let (before, shapes) = load_quads(&engine, start);
    let mut tx = engine.transaction();
    for change in changes {
        match change {
            Change::Insert(quad) => tx.insert(quad.as_ref()),
            Change::Remove(quad) => tx.remove(quad.as_ref()),
        };
    }
    let changed: Vec<_> = tx.inserted().chain(tx.deleted()).collect();
    let after = tx.pending_snapshot();
    let resources = Resources::default();
    let observer = Observer::new(&before, &after, false);
    let observe = |report: ValidationReport| observer.observe(&report).unwrap();
    let full = |snapshot: &Snapshot| {
        observe(validate(snapshot, &shapes, DATA, &resources).expect("validated"))
    };
    let change = validate_changes(&before, &after, &shapes, DATA, &changed, &resources)
        .expect("nothing stops it");
    Reports {
        before: full(&before),
        after: full(&after),
        change: observe(change),
    }
}
