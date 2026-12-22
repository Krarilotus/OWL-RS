use std::collections::BTreeMap;
use std::fmt::Write as _;

use nrese_shacl::Component;

use super::{Row, core_key, predicate};
use crate::change_differential::case::{Case, Step, ex, quads};
use crate::change_differential::gaps::EntryPoint;
use crate::change_differential::observe::ResultKey;
use crate::change_differential::stops::Stop;

// Explicitly targeted and pathless: no walk reads either revision, so the first read of the
// named one, and its stop, is inside that revision's validation.
const CLASS: &str = "ex:T sh:targetNode ex:n0 ; sh:class ex:C .";
const TYPED: &str = "ex:n0 a ex:C .";
const DATATYPE: &str = "ex:T sh:targetNode ex:n0 ; sh:property ex:Q .
    ex:Q sh:path ex:p0 ; sh:datatype xsd:integer .";
const FAILURE: &str =
    "a SPARQL constraint at focus node <http://example.com/n5>: the query reported ?failure";

pub(super) fn rows() -> impl Iterator<Item = Row> {
    stops()
        .into_iter()
        .chain(failures())
        .chain(parameters())
        .chain(routes())
        .chain(moved_routes())
}

/// The failure of a check that fails at every focus node, at ex:`node`.
fn failure_at(node: &str) -> String {
    format!(
        "a SPARQL constraint at focus node <http://example.com/{node}>: the query reported ?failure"
    )
}

// Spec (SHACL §6.2; design 9a §6.3): a component's constraint is its parameters with their
// values, by parameter, whatever order they are declared in: a value that moves to another
// optional parameter makes another constraint, whose failure is the change's; declarations
// that swap their predicates keep the constraint, whose failure is not.
fn parameters() -> [Row; 2] {
    let component = |declarations: &str| {
        format!(
            "ex:C a sh:ConstraintComponent ; {declarations} ;
                sh:nodeValidator [ a sh:SPARQLSelectValidator ;
                    sh:select '''SELECT $this ?failure WHERE {{ BIND(true AS ?failure) }}''' ] ."
        )
    };
    let optional = component(
        "sh:parameter [ sh:path ex:required ] ,
            [ sh:path ex:p ; sh:optional true ] , [ sh:path ex:q ; sh:optional true ]",
    );
    let switched = |value_for: &str| {
        format!(
            "{optional} ex:S a sh:NodeShape ; sh:targetNode ex:n5 ; \
             ex:required ex:v ; {value_for} ex:v ."
        )
    };
    let declared = |a: &str, b: &str| {
        format!(
            "{} ex:D1 sh:path {a} . ex:D2 sh:path {b} .
            ex:S a sh:NodeShape ; sh:targetNode ex:n5 ; ex:a ex:v1 ; ex:b ex:v2 .",
            component("sh:parameter ex:D1 , ex:D2")
        )
    };
    let shapes_step = |shapes: String| Step {
        shapes: Some(shapes),
        ..Step::default()
    };
    let once = BTreeMap::from([(FAILURE.to_owned(), 1)]);
    let row = |id, description, before: String, after: String, actual: BTreeMap<_, _>| {
        let mut row = Row::new(
            id,
            description,
            Case::new(&before, "", shapes_step(after)),
            [],
            [],
        );
        row.before_failures = once.clone();
        row.after_failures = once.clone();
        row.actual_failures = Some(actual);
        row.for_shapes()
    };
    [
        row(
            "failure-optional-parameter-switched",
            "A shapes change gives an optional parameter's value to another optional parameter.",
            switched("ex:p"),
            switched("ex:q"),
            once.clone(),
        ),
        row(
            "failure-parameters-redeclared",
            "A shapes change swaps the predicates of two parameter declarations.",
            declared("ex:a", "ex:b"),
            declared("ex:b", "ex:a"),
            BTreeMap::new(),
        ),
    ]
}

// Spec (design 9a §6.3): which earlier failures a change keeps doesn't depend on the order
// its walk takes the shapes that reach them: two targets that swap their routes to a check
// failing at each focus node leave a failure at ex:x and one at ex:y on each side.
fn routes() -> [Row; 2] {
    let shapes = |first: &str, second: &str| {
        format!(
            "ex:A sh:targetObjectsOf {first} ; sh:property ex:T .
            ex:B sh:targetObjectsOf {second} ; sh:property ex:T .
            ex:T sh:path ex:r ; sh:sparql ex:Check .
            ex:Check sh:select '''SELECT $this ?failure WHERE {{ BIND(true AS ?failure) }}''' ."
        )
    };
    let both = BTreeMap::from([(failure_at("x"), 1), (failure_at("y"), 1)]);
    let row = |id, shapes: String| {
        let mut swap = Step::insert("ex:s ex:p ex:y . ex:s ex:q ex:x .");
        swap.remove = quads("ex:s ex:p ex:x . ex:s ex:q ex:y .");
        let mut row = Row::new(
            id,
            "A data change swaps the objects through which two shapes reach a failing check.",
            Case::new(&shapes, "ex:s ex:p ex:x . ex:s ex:q ex:y .", swap),
            [],
            [],
        );
        row.before_failures = both.clone();
        row.after_failures = both.clone();
        row.actual_failures = Some(BTreeMap::new());
        row
    };
    [
        row("failure-routes-swapped", shapes("ex:p", "ex:q")),
        row("failure-routes-swapped-reversed", shapes("ex:q", "ex:p")),
    ]
}

// Spec (design 9a §6.2, §6.3): a failure's count on each side is its count, whichever routes
// reach it: a change that moves ex:x from ex:p to ex:q moves its route from ex:A to ex:B
// and keeps the count, beside ex:C's route to it and alone; one that adds ex:B's route
// beside ex:A's brings one more copy.
fn moved_routes() -> [Row; 3] {
    let shapes = |more: &str| {
        format!(
            "ex:A sh:targetObjectsOf ex:p ; sh:property ex:T .
            ex:B sh:targetObjectsOf ex:q ; sh:property ex:T .
            ex:T sh:path ex:r ; sh:sparql ex:Check .
            ex:Check sh:select '''SELECT $this ?failure WHERE {{ BIND(true AS ?failure) }}''' .
            {more}"
        )
    };
    let copies = |n| BTreeMap::from([(failure_at("x"), n)]);
    let row = |id, description, shapes: String, step: Step, counts: [usize; 3]| {
        let mut row = Row::new(
            id,
            description,
            Case::new(&shapes, "ex:s ex:p ex:x .", step),
            [],
            [],
        );
        row.before_failures = copies(counts[0]);
        row.after_failures = copies(counts[1]);
        row.actual_failures = Some(match counts[2] {
            0 => BTreeMap::new(),
            n => copies(n),
        });
        row
    };
    let mut moved = Step::insert("ex:s ex:q ex:x .");
    moved.remove = quads("ex:s ex:p ex:x .");
    [
        row(
            "failure-route-moved-beside-a-target",
            "A data change moves a failure's route to another target, beside a third route.",
            shapes("ex:C sh:targetNode ex:x ; sh:property ex:T ."),
            moved.clone(),
            [2, 2, 0],
        ),
        row(
            "failure-route-moved",
            "A data change moves a failure's only route to another target.",
            shapes(""),
            moved,
            [1, 1, 0],
        ),
        row(
            "failure-route-added",
            "A data change adds a second route to a failure.",
            shapes(""),
            Step::insert("ex:s ex:q ex:x ."),
            [1, 2, 1],
        ),
    ]
}

// Spec: a stop while evaluating either revision is the whole outcome.
fn stops() -> Vec<Row> {
    let mut rows = Vec::new();
    for (entry, label) in [(EntryPoint::Data, "data"), (EntryPoint::Shapes, "shapes")] {
        for (side, prefix) in [(Stop::Before, "before"), (Stop::After, "after")] {
            // Removing the only type assertion makes the target violate.
            let mut case = Case::new(CLASS, TYPED, Step::delete(TYPED));
            if entry == EntryPoint::Shapes {
                case.steps[0].shapes = Some(CLASS.to_owned());
            }
            case.stop = Some((entry, side));
            let violation = ResultKey {
                path: None,
                ..core_key(
                    "n0",
                    predicate("p0"),
                    Some(ex("n0").into()),
                    "T",
                    Component::Class,
                )
            };
            let mut row = Row::new(
                format!("cancel-{prefix}-{label}"),
                "Cancellation on the named revision returns a stop.",
                case,
                [],
                [violation],
            );
            row.entry = entry;
            rows.push(row);
        }

        let mut add = String::new();
        let values = (0..256).map(|i| format!("v{i}")).collect::<Vec<_>>();
        for value in &values {
            writeln!(add, "ex:n0 ex:p0 ex:{value} .").unwrap();
        }
        let mut step = Step::insert(&add);
        let initial = if entry == EntryPoint::Shapes {
            step.shapes = Some(DATATYPE.to_owned());
            ""
        } else {
            DATATYPE
        };
        let mut case = Case::new(initial, "", step);
        case.stop = Some((entry, Stop::Envelope(16 * 1024)));
        let mut row = Row::new(
            format!("envelope-{label}"),
            "The report's retained results exceed the request envelope.",
            case,
            [],
            values.iter().map(|value| {
                core_key(
                    "n0",
                    predicate("p0"),
                    Some(ex(value).into()),
                    "Q",
                    Component::Datatype,
                )
            }),
        );
        row.entry = entry;
        rows.push(row);
    }
    rows
}

// Spec: both change APIs report every failure the change brings, one per solution
// (SHACL §3.6.2), however alike their text; a data change reports those at the focus
// nodes it reaches.
fn failures() -> [Row; 7] {
    let shapes = "ex:T sh:targetNode ex:n5 ; sh:sparql ex:Check .
        ex:Check sh:select '''SELECT $this ?v ?failure WHERE {
            $this <http://example.com/p0> ?v .
            BIND(true AS ?failure)
        }''' .";
    let trigger = "ex:n5 ex:p0 ex:v1 . ex:n5 ex:p0 ex:v2 .";
    let mut step = Step::insert(trigger);
    step.shapes = Some(format!("{shapes} ex:T sh:name \"conditional check\" ."));
    let row = |id, step| {
        let mut row = Row::new(
            id,
            "The selected edit triggers two new SPARQL failures with the same text.",
            Case::new(shapes, "", step),
            [],
            [],
        );
        row.after_failures = BTreeMap::from([(FAILURE.into(), 2)]);
        row
    };
    let unconditional = "ex:T sh:targetNode ex:n5 ; sh:sparql ex:Check .
        ex:Check sh:select '''SELECT $this ?failure WHERE { BIND(true AS ?failure) }''' .";
    let mut persistent = Row::new(
        "failure-excluded-edit",
        "An edit only in the excluded shapes graph keeps the failure of both validations \
         and reaches no focus node, so the change reports none.",
        Case::new(
            unconditional,
            "",
            Step::insert("ex:shapes { ex:n5 ex:p0 ex:v1 . }"),
        ),
        [],
        [],
    );
    persistent.before_failures = BTreeMap::from([(FAILURE.into(), 1)]);
    persistent.after_failures = persistent.before_failures.clone();
    persistent.actual_failures = Some(BTreeMap::new());
    let [moved_shapes, moved_data, beside, alone] = kept_failures(unconditional);
    [
        row("failure-trigger-data", Step::insert(trigger)),
        row("failure-trigger-shapes", step).for_shapes(),
        persistent,
        moved_shapes,
        moved_data,
        beside,
        alone,
    ]
}

// Spec (design 9a §6.3): a focus-node failure is the same on both sides when its shape,
// focus node and source constraint are, whatever its text: one the change moves to another
// source is the change's, one at an evaluated node it leaves as it was is not.
fn kept_failures(unconditional: &str) -> [Row; 4] {
    let once = BTreeMap::from([(FAILURE.to_owned(), 1)]);
    let row = |id, description, case, kept: &[ResultKey], actual: &BTreeMap<String, usize>| {
        let mut row = Row::new(id, description, case, kept.to_vec(), kept.to_vec());
        row.before_failures = once.clone();
        row.after_failures = once.clone();
        row.actual_failures = Some(actual.clone());
        row
    };
    let other = "ex:T sh:targetNode ex:n5 ; sh:sparql ex:Other .
        ex:Other sh:select '''SELECT $this ?failure WHERE { BIND(true AS ?failure) }''' .";
    let moved_shapes = Step {
        shapes: Some(other.to_owned()),
        ..Step::default()
    };
    let check = |name: &str, predicate: &str| {
        format!(
            "{name} sh:select '''SELECT $this ?failure WHERE {{ \
             $this <http://example.com/{predicate}> ?v BIND(true AS ?failure) }}''' ."
        )
    };
    let cycle = format!(
        "ex:T sh:targetNode ex:n5 ; sh:sparql ex:CheckA , ex:CheckB ; sh:property ex:Loop .
        ex:Loop sh:path ex:q ; sh:node ex:T . {} {}",
        check("ex:CheckA", "pa"),
        check("ex:CheckB", "pb")
    );
    let mut moved_data = Step::insert("ex:n5 ex:pb ex:x .");
    moved_data.remove = quads("ex:n5 ex:pa ex:x .");
    let class = ResultKey {
        path: None,
        ..core_key(
            "n5",
            predicate("p0"),
            Some(ex("n5").into()),
            "T",
            Component::Class,
        )
    };
    let at_n5 = Step::insert("ex:n5 ex:p7 ex:v1 .");
    [
        row(
            "failure-moved-by-shapes",
            "A shapes change moves the failing check to another source with the same text.",
            Case::new(unconditional, "", moved_shapes),
            &[],
            &once,
        )
        .for_shapes(),
        row(
            "failure-moved-by-data",
            "A data change moves the failure to another check; a shape cycle makes it whole.",
            Case::new(cycle, "ex:n5 ex:pa ex:x .", moved_data),
            &[],
            &once,
        ),
        row(
            "failure-kept-beside-a-result",
            "A data change at the failing node keeps its failure, beside an old result.",
            Case::new(
                format!("{unconditional} ex:T sh:class ex:Missing ."),
                "",
                at_n5.clone(),
            ),
            &[class],
            &BTreeMap::new(),
        ),
        row(
            "failure-kept-alone",
            "A data change at the failing node keeps its failure, with no result.",
            Case::new(unconditional, "", at_n5),
            &[],
            &BTreeMap::new(),
        ),
    ]
}
