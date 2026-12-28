use std::fmt::Write as _;

use nrese_rdf::Quad;

use super::case::{Case, Evaluation, Step, quads};
use super::gaps::EntryPoint;
use super::observe::{Count, Deviation};
use crate::incremental_tests::Rng;

const SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";
const OBJECTS: [&str; 5] = ["\"a\"", "\"a\"@en", "\"a\"@de", "1", "\"1\"^^xsd:decimal"];
const TEMPLATES: [&str; 2] = [
    "SELECT $this ?value WHERE { $this <http://example.com/p0> ?value FILTER(isLiteral(?value)) }",
    "SELECT $this ?value ('unexpected'@en AS ?message) WHERE { $this <http://example.com/p1> ?value }",
];

fn seed(index: u64) -> u64 {
    let mut value =
        (nrese_seed::varied(0x312d_7368_6163_6c00) ^ index).wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// Every second case holds no `owl:sameAs`: only without equality are the two orders of names
/// compared with each other, and nearly every free draw has some.
pub(super) fn case(index: u64) -> Case {
    let (draw, equality) = (index / 2, index.is_multiple_of(2));
    if !equality {
        let rng = &mut Rng(seed(!draw));
        if draw.is_multiple_of(4) {
            return nested_case(rng);
        }
        return drawn_case(rng, false);
    }
    let rng = &mut Rng(seed(draw));
    if draw.is_multiple_of(4) {
        return equality_case(rng, draw / 4);
    }
    drawn_case(rng, true)
}

/// Random data, shapes and changes; `owl:sameAs` among the statements only with `equality`.
fn drawn_case(rng: &mut Rng, equality: bool) -> Case {
    let quad = |rng: &mut Rng, inferred| {
        loop {
            let quad = quad(rng, inferred);
            if equality || quad.predicate.as_str() != SAME_AS {
                return quad;
            }
        }
    };
    let initial = |rng: &mut Rng, max, inferred| {
        let mut quads = Vec::new();
        for _ in 0..rng.below(max) {
            add(&mut quads, quad(rng, inferred));
        }
        quads
    };
    let mut asserted = initial(rng, 14, false);
    let mut inferred = initial(rng, 8, true);
    let mut case = Case::new(shapes(rng), "", Step::default());
    case.asserted = asserted.clone();
    case.inferred = inferred.clone();
    case.steps.clear();
    for _ in 0..=rng.below(3) {
        let old_asserted = asserted.clone();
        let old_inferred = inferred.clone();
        for _ in 0..=rng.below(3) {
            match rng.below(4) {
                0 => add(&mut asserted, quad(rng, false)),
                1 => remove(&mut asserted, rng),
                2 => add(&mut inferred, quad(rng, true)),
                _ => remove(&mut inferred, rng),
            }
        }
        case.steps.push(Step {
            add: difference(&asserted, &old_asserted),
            remove: difference(&old_asserted, &asserted),
            infer: difference(&inferred, &old_inferred),
            retract: difference(&old_inferred, &inferred),
            shapes: (rng.below(3) == 0).then(|| shapes(rng)),
        });
    }
    case.equality = case
        .asserted
        .iter()
        .chain(&case.inferred)
        .chain(
            case.steps
                .iter()
                .flat_map(|step| step.add.iter().chain(&step.infer)),
        )
        .any(|quad| quad.predicate.as_str() == SAME_AS);
    case
}

/// Spec (docs/design/shacl.md, commit gate): a change that only a nested shape reads shows at
/// the focus nodes its parent's path leads from. A free draw all but never holds one: its shapes
/// mostly refer back, which compares both full reports, and its few statements seldom lie on both
/// paths. Here the nested shape reads a link that starts at the focus node, under any path of the
/// parent's, and the statement at the link's end goes and comes back.
fn nested_case(rng: &mut Rng) -> Case {
    let (first, second) = (rng.below(4), rng.below(4));
    let (nested, end) = if rng.below(2) == 0 {
        (
            format!("sh:path ex:p{first} ; sh:class ex:C0"),
            "ex:n1 a ex:C0 .".to_owned(),
        )
    } else {
        (
            format!("sh:path ( ex:p{first} ex:p{second} ) ; sh:minCount 1"),
            format!("ex:n1 ex:p{second} ex:n2 ."),
        )
    };
    // `sh:node` takes a node shape only (SHACL section 4.7.1).
    let node = "[ sh:property ex:S1 ]";
    let refers = match rng.below(7) {
        0 => format!("sh:node {node}"),
        1 => format!("sh:not {node}"),
        2 => format!("sh:and ( {node} )"),
        3 => format!("sh:or ( {node} )"),
        4 => format!("sh:xone ( {node} )"),
        5 => format!("sh:qualifiedValueShape {node} ; sh:qualifiedMinCount 1"),
        _ => "sh:property ex:S1".to_owned(),
    };
    let shapes = format!(
        "ex:S0 sh:targetNode ex:n0 ; sh:path {} ; {refers} .\nex:S1 {nested} .",
        path(rng, 2),
    );
    let mut data = format!("ex:n0 ex:p{first} ex:n1 . {end}");
    for _ in 0..rng.below(7) {
        let (subject, object) = (rng.below(4), rng.below(4));
        match rng.below(3) {
            0 => write!(data, " ex:n{subject} a ex:C{} .", rng.below(2)),
            _ => write!(data, " ex:n{subject} ex:p{} ex:n{object} .", rng.below(4)),
        }
        .unwrap();
    }
    let mut case = Case::new(shapes, &data, Step::delete(&end));
    case.steps.push(Step::insert(&end));
    case
}

/// Spec (docs/design/shacl.md, commit gate): equality changes and writes through
/// either identity agree with full validation's difference.
fn equality_case(rng: &mut Rng, index: u64) -> Case {
    let node = format!("ex:n{}", rng.below(12));
    let other = format!("ex:m{}", rng.below(12));
    let property = format!("ex:p{}", rng.below(4));
    let alias = "ex:q";
    let kind = index % 6;
    let subclass = "rdfs:subClassOf";
    let equality = match kind {
        0 | 1 | 5 => format!("{node} owl:sameAs {other} ."),
        2 => format!("{property} owl:sameAs {alias} ."),
        _ => format!("{alias} owl:sameAs {subclass} ."),
    };
    let data = match kind {
        0 | 5 => format!("{other} {property} ex:value ."),
        1 => String::new(),
        2 => format!("{node} {alias} ex:value ."),
        3 => format!("{alias} ex:label ex:Q . {node} a ex:C ."),
        _ => format!("{alias} ex:label ex:Q . {node} a ex:C . ex:C {alias} ex:D ."),
    };
    let shape = match kind {
        3 => "ex:S sh:targetClass ex:D ; sh:path ex:name ; sh:minCount 1 .".into(),
        4 => format!("ex:S sh:targetNode {node} ; sh:class ex:D ."),
        5 => format!("ex:S sh:targetNode {node} ; sh:path {property} ; sh:minCount 1 ."),
        _ => format!("ex:S sh:targetNode {node} ; sh:path {property} ; sh:maxCount 0 ."),
    };
    let mut case = Case::new(shape, &data, Step::default());
    case.equality = true;
    match kind {
        0 | 2 => {
            case.steps[0].infer = quads(&equality);
            case.steps.push(Step {
                retract: quads(&equality),
                ..Step::default()
            });
        }
        1 => {
            case.inferred = quads(&equality);
            let direct = format!("{node} {property} ex:v1 .");
            let indirect = format!("{other} {property} ex:v2 .");
            case.steps = vec![
                Step::insert(&direct),
                Step::delete(&direct),
                Step::insert(&indirect),
            ];
        }
        3 => {
            case.inferred = quads(&equality);
            case.steps[0] = Step::insert("ex:C ex:q ex:D .");
        }
        4 => {
            case.inferred = quads(&equality);
            case.steps[0].retract = quads(&equality);
        }
        _ => {
            case.asserted.extend(quads(&equality));
            case.steps[0] = Step::delete(&equality);
        }
    }
    case
}

/// The known gap `shapes-change-repeats-shared-result`, removed with it: a shapes change reports
/// a new result as often as full validation reaches it, not once. Takes exactly those counts
/// out of the `deviation` of `evaluation`'s change report, and nothing else; whether it took any.
pub(super) fn excuse_repeats(evaluation: &Evaluation, deviation: &mut Deviation) -> bool {
    if evaluation.entry != EntryPoint::Shapes {
        return false;
    }
    let deviating = deviation.results.len();
    for (key, &reached) in &evaluation.after.results {
        let key = format!("{key:?}");
        let repeated = Count {
            expected: 1,
            actual: reached,
        };
        if reached > 1 && deviation.results.get(&key) == Some(&repeated) {
            deviation.results.remove(&key);
        }
    }
    deviation.results.len() < deviating
}

fn difference(left: &[Quad], right: &[Quad]) -> Vec<Quad> {
    left.iter()
        .filter(|quad| !right.contains(quad))
        .cloned()
        .collect()
}

fn add(current: &mut Vec<Quad>, quad: Quad) {
    if !current.contains(&quad) {
        current.push(quad);
    }
}

fn remove(current: &mut Vec<Quad>, rng: &mut Rng) {
    if !current.is_empty() {
        current.swap_remove(rng.below(current.len() as u64) as usize);
    }
}

fn quad(rng: &mut Rng, inferred: bool) -> Quad {
    let subject = rng.below(12);
    let triple = match rng.below(12) {
        0 => {
            return quads(&format!("ex:n{subject} owl:sameAs ex:n{} .", rng.below(12)))
                .pop()
                .unwrap();
        }
        1..=3 => format!("ex:n{subject} a ex:C{} .", rng.below(3)),
        4 if inferred => format!("ex:p{} owl:sameAs ex:p{} .", rng.below(4), rng.below(4)),
        5 if inferred => format!("ex:p{} owl:sameAs rdfs:subClassOf .", rng.below(4)),
        4 => format!("ex:m{} ex:pad ex:spare .", rng.below(6)),
        5 => format!(
            "ex:C{} rdfs:subClassOf ex:C{} .",
            rng.below(3),
            rng.below(3)
        ),
        _ => {
            let predicate = rng.below(4);
            let object = if rng.below(3) == 0 {
                OBJECTS[rng.below(OBJECTS.len() as u64) as usize].to_owned()
            } else {
                format!("ex:n{}", rng.below(12))
            };
            format!("ex:n{subject} ex:p{predicate} {object} .")
        }
    };
    let text = if inferred {
        triple
    } else {
        match rng.below(4) {
            0 => triple,
            1 => format!("ex:g1 {{ {triple} }}"),
            2 => format!("ex:g2 {{ {triple} }}"),
            _ => format!("ex:shapes {{ {triple} }}"),
        }
    };
    quads(&text).pop().expect("one generated quad")
}

fn path(rng: &mut Rng, depth: u8) -> String {
    let kind = if depth == 0 { 0 } else { rng.below(7) };
    let step = |rng: &mut Rng| path(rng, depth - 1);
    match kind {
        0 => format!("ex:p{}", rng.below(4)),
        1 => format!("( {} {} )", step(rng), step(rng)),
        2 => format!("[ sh:alternativePath ( {} {} ) ]", step(rng), step(rng)),
        _ => {
            let parameter = [
                "inversePath",
                "zeroOrMorePath",
                "oneOrMorePath",
                "zeroOrOnePath",
            ];
            format!("[ sh:{} {} ]", parameter[kind as usize - 3], step(rng))
        }
    }
}

fn shapes(rng: &mut Rng) -> String {
    let names = (0..=rng.below(4))
        .map(|i| {
            if rng.below(2) == 0 {
                format!("ex:S{i}")
            } else {
                format!("_:S{i}")
            }
        })
        .collect::<Vec<_>>();
    let mut turtle = String::new();
    for (index, name) in names.iter().enumerate() {
        let target = match rng.below(5) {
            0 => "sh:targetNode ex:absent".to_owned(),
            1 => format!("sh:targetNode ex:n{}", rng.below(12)),
            2 => format!("sh:targetClass ex:C{}", rng.below(3)),
            3 => format!("sh:targetSubjectsOf ex:p{}", rng.below(4)),
            _ => format!("sh:targetObjectsOf ex:p{}", rng.below(4)),
        };
        write!(turtle, "{name} {target} ; sh:path {}", path(rng, 2)).unwrap();
        let mut options = (0..14).collect::<Vec<_>>();
        for _ in 0..=rng.below(3) {
            let kind = options.swap_remove(rng.below(options.len() as u64) as usize);
            write!(turtle, " ; {}", constraint(rng, &names, kind)).unwrap();
        }
        if rng.below(4) == 0 {
            turtle.push_str(" ; sh:deactivated true");
        }
        if rng.below(3) == 0 {
            turtle.push_str(" ; sh:severity sh:Warning");
        }
        if rng.below(3) == 0 {
            let message = OBJECTS[1 + rng.below(2) as usize];
            write!(turtle, " ; sh:message {message}").unwrap();
        }
        if rng.below(5) == 0 {
            let query = TEMPLATES[rng.below(TEMPLATES.len() as u64) as usize];
            writeln!(turtle, " ; sh:sparql ex:Check{index} .").unwrap();
            writeln!(turtle, "ex:Check{index} sh:select '''{query}''' .").unwrap();
        } else {
            turtle.push_str(" .\n");
        }
    }
    turtle
}

fn constraint(rng: &mut Rng, shapes: &[String], kind: usize) -> String {
    let child = |rng: &mut Rng| &shapes[rng.below(shapes.len() as u64) as usize];
    match kind {
        0 => "sh:minCount 1".into(),
        1 => "sh:maxCount 2".into(),
        2 => format!("sh:class ex:C{}", rng.below(3)),
        3 => "sh:nodeKind sh:IRI".into(),
        4 => "sh:datatype xsd:integer".into(),
        5 => "sh:hasValue \"a\"@en".into(),
        6 => "sh:uniqueLang true".into(),
        7 => format!("sh:node {}", child(rng)),
        8 => format!("sh:not {}", child(rng)),
        9..=11 => format!(
            "sh:{} ( {} {} )",
            ["and", "or", "xone"][kind - 9],
            child(rng),
            child(rng)
        ),
        12 => format!(
            "sh:qualifiedValueShape {} ; sh:qualifiedMinCount 1",
            child(rng)
        ),
        _ => format!("sh:property {}", child(rng)),
    }
}
