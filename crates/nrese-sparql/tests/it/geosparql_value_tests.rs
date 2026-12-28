//! What GeoSPARQL's functions answer, against a table worked out from the standard
//! (`geosparql_values.tsv`, whose head says how a line is read).

use geo::{CoordsIter, Geometry};
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::Term;
use wkt::TryFromWkt;

use super::geosparql_tests::select;
use super::same_shape::same_shape;

const VALUES: &str = include_str!("geosparql_values.tsv");
const CRS84: &str = "http://www.opengis.net/def/crs/OGC/1.3/CRS84";

struct Case {
    clause: &'static str,
    expression: &'static str,
    kind: &'static str,
    answer: &'static str,
    /// How far off a number may be, as a share of it.
    share: f64,
    /// The open fault that answers it otherwise, or nothing.
    fault: &'static str,
    /// What is answered today.
    today: Answer,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Right,
    /// A value of the right kind, but not the table's.
    Wrong,
    NoValue,
    /// A value of another kind, or one that can't be read: never a fault that is listed.
    Unreadable,
}

fn table_cases() -> impl Iterator<Item = Case> {
    let lines = VALUES.lines().filter(|l| !l.starts_with('#'));
    lines.map(|line| {
        let mut columns: Vec<&'static str> = line.split('\t').collect();
        let fault = if columns.len() == 7 {
            columns.pop().unwrap()
        } else {
            ""
        };
        let [clause, expression, kind, answer, share, why] = columns[..] else {
            panic!("not six or seven columns: {line}")
        };
        let share = match kind {
            "number" => share.parse().unwrap(),
            _ => 0.0,
        };
        assert!((0.0..=1e-3).contains(&share), "{line}");
        assert!(!clause.is_empty() && !why.is_empty(), "{line}");
        let (fault, today) = match fault.strip_suffix("/none") {
            Some(fault) => (fault, Answer::NoValue),
            None if fault.is_empty() => (fault, Answer::Right),
            None => (fault, Answer::Wrong),
        };
        assert!(fault.is_empty() || kind != "none", "{line}");
        Case {
            clause,
            expression,
            kind,
            answer,
            share,
            fault,
            today,
        }
    })
}

/// `text` with each `{...}` as the text of the literal it stands for, between `quote` and `end`.
/// Each has to be a shape, or empty: a slip of the pen isn't taken for a fault that gives no value.
fn written_out(text: &str, quote: &str, end: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('{') {
        let (shape, after) = after.split_once('}').expect("a closing brace");
        let shape = match shape.split_once(':') {
            Some((code, shape)) => {
                format!("<http://www.opengis.net/def/crs/EPSG/0/{code}> {shape}")
            }
            None => shape.to_owned(),
        };
        assert!(shape.is_empty() || read(&shape).is_some(), "{shape}");
        out += &format!("{before}{quote}{shape}{end}");
        rest = after;
    }
    out + rest
}

/// The reference system and the shape of a WKT literal; nothing where it isn't WKT of two dimensions
/// from end to end. The `wkt` crate reads on past a third number, an open ring and text after the
/// shape: these are refused here.
fn read(literal: &str) -> Option<(&str, Geometry<f64>)> {
    let (system, text) = match literal.strip_prefix('<') {
        Some(rest) => rest.split_once('>')?,
        None => (CRS84, literal),
    };
    let geometry = Geometry::try_from_wkt_str(text).ok()?;
    let mut open = 0;
    let end = text.find(|c: char| {
        open += i32::from(c == '(') - i32::from(c == ')');
        c == ')' && open == 0
    });
    let whole = match end {
        Some(end) => text[end + 1..].trim().is_empty(),
        None => text.split_whitespace().count() == 2, // its kind and EMPTY
    };
    let points: Vec<_> = text
        .split(['(', ')', ','])
        .filter(|piece| piece.contains(|c: char| c.is_ascii_digit()))
        .collect();
    let flat = points.iter().all(|p| p.split_whitespace().count() == 2);
    // An open ring has one point more once it is read: it is closed then.
    (whole && flat && points.len() == geometry.coords_count()).then_some((system, geometry))
}

/// The functions and units that an expression names.
fn names(expression: &str) -> impl Iterator<Item = &str> {
    expression
        .split(|c: char| c.is_whitespace() || "(),!".contains(c))
        .filter(|word| word.starts_with("geof:") || word.starts_with("uom:"))
}

/// How the case is answered, and with what.
fn asked(engine: &Engine, case: &Case) -> (Answer, String) {
    let expression = written_out(case.expression, "\"", "\"^^geo:wktLiteral");
    let rows = select(
        engine,
        &format!("SELECT ?v WHERE {{ BIND({expression} AS ?v) }}"),
    );
    let [row] = &rows[..] else {
        panic!("one row: {rows:?}")
    };
    let datatype = match case.kind {
        "none" => "",
        "number" => "http://www.w3.org/2001/XMLSchema#double",
        "boolean" => "http://www.w3.org/2001/XMLSchema#boolean",
        "integer" => "http://www.w3.org/2001/XMLSchema#integer",
        "system" => "http://www.w3.org/2001/XMLSchema#anyURI",
        "shape" => "http://www.opengis.net/ont/geosparql#wktLiteral",
        kind => panic!("no such kind of answer: {kind}"),
    };
    let literal = match &row[0] {
        None if case.kind == "none" => return (Answer::Right, String::new()),
        None => return (Answer::NoValue, "no value".to_owned()),
        Some(Term::Literal(literal)) => literal,
        Some(other) => panic!("a literal: {other:?}"),
    };
    let found = literal.value();
    let right = match case.kind {
        _ if literal.datatype().as_str() != datatype => None,
        "number" => {
            let answer: f64 = case.answer.parse().unwrap();
            let found = found.parse().ok().filter(|n: &f64| n.is_finite());
            found.map(|n| (n - answer).abs() <= case.share * answer.abs())
        }
        "shape" => {
            let answer = written_out(case.answer, "", "");
            let (system, answer) = read(&answer).unwrap();
            read(found).map(|(of, shape)| of == system && same_shape(&shape, &answer))
        }
        _ => Some(found == case.answer),
    };
    let how = match right {
        Some(true) => Answer::Right,
        Some(false) => Answer::Wrong,
        None => Answer::Unreadable,
    };
    (how, literal.to_string())
}

fn told(case: &Case, found: &str) -> String {
    let Case {
        clause,
        expression,
        kind,
        answer,
        ..
    } = case;
    format!("{clause} {expression}: {found}, not {kind} {answer}")
}

/// Every line with this fault is answered as it says.
fn check(fault: &str) {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut wrong = Vec::new();
    for case in table_cases().filter(|case| case.fault == fault) {
        let (how, found) = asked(&engine, &case);
        if how != Answer::Right {
            wrong.push(told(&case, &found));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (OGC 22-047r1, the clause each line names): every line of the table is answered as it says,
/// but for those that name an open fault. Each of these still has a wrong value, or none, as it says:
/// once that changes, so does the line. Where no value is wanted, whatever the line names has a right
/// answer on another line, so a slip of the pen isn't taken for it.
#[test]
fn geosparql_functions_answer_what_the_standard_says() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let silent = |case: &Case| case.kind == "none" || case.today == Answer::NoValue;
    let answered: Vec<_> = table_cases()
        .filter(|case| case.today == Answer::Right && !silent(case))
        .flat_map(|case| names(case.expression))
        .collect();
    let mut wrong = Vec::new();
    for case in table_cases() {
        let fault = case.fault;
        assert!(
            fault.is_empty() || FAULTS.contains(&fault),
            "{fault} has no test"
        );
        for name in names(case.expression).filter(|_| silent(&case)) {
            assert!(answered.contains(&name), "{name} is answered nowhere");
        }
        let (how, found) = asked(&engine, &case);
        if how != case.today {
            wrong.push(format!(
                "{how:?}, listed {:?}: {}",
                case.today,
                told(&case, &found)
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The table's test tells shapes apart by their points, and refuses what isn't a whole shape of two
/// dimensions.
#[test]
fn geosparql_values_compares_shapes_by_their_points() {
    let line = "LINESTRING(0 1, 4 1)";
    let ring = "POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))";
    for (a, b, same) in [
        (line, "MULTILINESTRING((4 1, 2 1), (0 1, 2 1))", true),
        (line, "MULTILINESTRING((0 1, 4 1), (7 7, 7 7))", false),
        (line, "MULTILINESTRING((0 1, 1 1), (2 1, 4 1))", false),
        (ring, "POLYGON((4 4, 4 0, 4 0, 2 0, 0 0, 0 4, 4 4))", true),
        (ring, "LINESTRING(0 0, 4 0, 4 4, 0 4, 0 0)", false),
        (
            "MULTIPOINT((0 0), (0 0), (2 0))",
            "MULTIPOINT((2 0), (0 0))",
            true,
        ),
        ("POINT EMPTY", "MULTIPOLYGON EMPTY", true),
        ("POINT EMPTY", "POINT(0 0)", false),
    ] {
        let [(_, a_shape), (_, b_shape)] = [a, b].map(|text| read(text).expect(text));
        assert_eq!(same_shape(&a_shape, &b_shape), same, "{a} and {b}");
    }
    for text in [
        "LINESTRNG(0 1, 4 1)",
        "JUNK EMPTY",
        "GEOMETRYCOLLECTION(JUNK EMPTY, POINT(1 1))",
        "POINT(1 2) and more",
        "POINT(1 2) POINT(3 4)",
        "POINT(1 2",
        "POINT(1 2 3)",
        "POINT Z (1 2 3)",
        "POINT Z EMPTY",
        "POLYGON((0 0, 4 0, 4 4, 0 4))",
    ] {
        assert!(read(text).is_none(), "{text}");
    }
}

/// The faults a line may name, each with the test that runs its lines alone.
macro_rules! open_faults {
    ($($(#[doc = $spec:literal])* $test:ident: $fault:literal;)*) => {
        const FAULTS: &[&str] = &[$($fault),*];
        $(
            $(#[doc = $spec])*
            #[test]
            #[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
            fn $test() {
                check($fault);
            }
        )*
    };
}

open_faults! {
    /// Spec (OGC 22-047r1, 10.9.15): the shortest distance between any two points of the shapes.
    a_distance_in_metres_is_the_shortest_between_any_two_points: "distance";
    /// Spec (OGC 22-047r1, 10.9.24 and 10.9.25): an area's length is its boundary's, all rings.
    the_length_of_an_area_is_that_of_all_its_rings: "length";
    /// Spec (OGC 22-047r1, 10.9.19, 10.9.38, Annex B): the points of both, or of either, whatever
    /// the shapes' kinds.
    set_operations_take_and_give_points_and_lines: "set operations";
    /// Spec (OGC 22-047r1, 10.8.1.3, 10.9.1, 10.9.39): a shape keeps the reference system its
    /// literal names.
    a_shape_keeps_the_reference_system_it_names: "reference system";
}
