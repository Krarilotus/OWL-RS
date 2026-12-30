//! What the W3C suite doesn't cover: ill-formed shapes, which statements are validated,
//! recursion, severities and messages, and the report's RDF form.

use nrese_engine::{EncodedTriple, Engine, GraphSelector, ReadModel, Snapshot};
use nrese_rdf::{Graph, GraphNameRef, NamedNode, NamedNodeRef, QuadRef, TermRef};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_shacl::{self, Component, PropertyPath, Selection, Shapes, ValidationReport, compile};
use nrese_sparql::{CancellationToken, QueryEvaluationError, Resources};

mod clean;
mod cut_short;
#[path = "../support/validation_fixture.rs"]
mod fixture;
use fixture::{
    DEFAULT, PREFIXES, SHAPES_GRAPH, compiled, engine, failing_component, id, insert,
    shapes_selection,
};

const SH: &str = "http://www.w3.org/ns/shacl#";

/// Validation on resources that never stop it.
fn validate(view: &Snapshot, shapes: &Shapes, data: Selection) -> ValidationReport {
    nrese_shacl::validate(view, shapes, data, &Resources::default()).expect("nothing stops it")
}

// Spec: SHACL node kinds containing Literal do not accept an RDF 1.2 triple term.
#[test]
fn d066_f1_triple_term_is_not_a_literal_node_kind() {
    for kind in ["Literal", "BlankNodeOrLiteral", "IRIOrLiteral"] {
        let store = engine(
            "ex:s ex:p <<( ex:a ex:b ex:c )>> .",
            &format!("ex:S a sh:NodeShape ; sh:targetObjectsOf ex:p ; sh:nodeKind sh:{kind} ."),
        );
        let snapshot = store.snapshot();
        let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
        assert!(!report.conforms(), "a triple term is not sh:{kind}");
        assert_eq!(report.results.len(), 1);
        assert_eq!(
            report.results[0].component.as_str(),
            Component::NodeKind.iri()
        );
    }
}

fn ex(local: &str) -> String {
    format!("<http://example.com/{local}>")
}

#[test]
fn ill_formed_shapes_are_errors_that_name_the_shape() {
    for (shape, expected) in [
        (
            "ex:S sh:targetNode ex:a ; sh:minCount \"many\" .",
            "sh:minCount",
        ),
        ("ex:S sh:targetNode ex:a ; sh:path \"name\" .", "sh:path"),
        (
            "ex:S sh:targetNode ex:a ; sh:path [ sh:inversePath \"x\" ] .",
            "sh:path",
        ),
        (
            "ex:S sh:targetNode ex:a ; sh:path ( ex:p ) .",
            "two members",
        ),
        ("ex:S sh:targetNode ex:a ; sh:and ex:notAList .", "sh:and"),
        ("ex:S sh:targetNode ex:a ; sh:in [ rdf:first 1 ] .", "sh:in"),
        (
            "ex:S sh:targetNode ex:a ; sh:nodeKind ex:Thing .",
            "sh:nodeKind",
        ),
        ("ex:S sh:targetNode ex:a ; sh:pattern \"(\" .", "sh:pattern"),
        // SHACL 1.0 §4.4.3: both are literals with datatype xsd:string.
        (
            "ex:S sh:targetNode ex:a ; sh:pattern \"a\"@en .",
            "sh:pattern isn't an xsd:string literal",
        ),
        (
            "ex:S sh:targetNode ex:a ; sh:pattern 1 .",
            "sh:pattern isn't an xsd:string literal",
        ),
        (
            "ex:S sh:targetNode ex:a ; sh:pattern \"a\" ; sh:flags ex:i .",
            "sh:flags isn't an xsd:string literal",
        ),
        (
            "ex:S sh:targetNode ex:a ; sh:pattern \"a\" ; sh:flags \"i\"@en .",
            "sh:flags isn't an xsd:string literal",
        ),
        ("ex:S sh:targetNode ex:a ; sh:class \"C\" .", "sh:class"),
        (
            "ex:S sh:targetNode ex:a ; sh:path ex:p, ex:q .",
            "more than one sh:path",
        ),
        // A nested shape's error is reported too.
        (
            "ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:maxCount -1 ] .",
            "sh:maxCount",
        ),
    ] {
        let engine = engine("ex:a ex:p ex:b .", shape);
        let snapshot = engine.snapshot();
        let errors = compile(&snapshot, shapes_selection(&snapshot)).expect_err(shape);
        assert!(
            errors.iter().any(|error| error.message.contains(expected)),
            "{shape}: {errors:?}"
        );
        assert!(!errors[0].shape.is_empty());
    }
}

/// SHACL 1.0 §4.4.3: `sh:flags` says how `sh:pattern` is read. Where the flags are no string, that is
/// the one problem: "(" is a valid pattern under the flag `q`. What isn't a string is told of each.
#[test]
fn a_pattern_is_not_judged_without_its_flags() {
    let tagged = "sh:flags isn't an xsd:string literal";
    for (pattern, flags, expected) in [
        ("\"(\"", "\"q\"", vec![]),
        ("\"(\"", "\"q\"@en", vec![tagged]),
        (
            "\"(\"@en",
            "\"q\"@en",
            vec![tagged, "sh:pattern isn't an xsd:string literal"],
        ),
    ] {
        let shape = format!("ex:S sh:targetNode ex:a ; sh:pattern {pattern} ; sh:flags {flags} .");
        let engine = engine("ex:a ex:p ex:b .", &shape);
        let snapshot = engine.snapshot();
        let errors = compile(&snapshot, shapes_selection(&snapshot))
            .err()
            .unwrap_or_default();
        let told = Vec::from_iter(errors.iter().map(|error| error.message.as_str()));
        assert_eq!(told, expected, "{shape}");
    }
}

/// Spec ([`nrese_shacl::ShapeError`]): a problem in a shape without an IRI says where the shape stands: its
/// path, if that is a property, and the nearest shape above it that has an IRI, whatever stands between.
#[test]
fn a_problem_in_a_shape_without_an_iri_says_where_it_stands() {
    let (p, in_s) = (
        format!("sh:path {}", ex("p")),
        format!("in shape {}", ex("S")),
    );
    let both = format!("{p}, {in_s}");
    let long = "n".repeat(300);
    let bad = "sh:path ex:p ; sh:class \"C\"";
    for (shapes, place) in [
        ("ex:S sh:targetNode ex:a ; sh:class \"C\" .".to_owned(), None),
        (format!("ex:S sh:targetNode ex:a ; sh:property [ {bad} ] ."), Some(&both)),
        (
            "ex:S sh:targetNode ex:a ; sh:property [ sh:path [ sh:inversePath ex:p ] ; sh:class \"C\" ] .".to_owned(),
            Some(&in_s),
        ),
        // Below others without an IRI, and in a list.
        (
            format!("ex:S sh:targetNode ex:a ; sh:node [ sh:not [ sh:property [ {bad} ] ] ] ."),
            Some(&both),
        ),
        (
            "ex:S sh:targetNode ex:a ; sh:or ( ex:T [ sh:class \"C\" ] ) . ex:T sh:class ex:D .".to_owned(),
            Some(&in_s),
        ),
        // Below none, also in a ring of shapes.
        (format!("[] a sh:PropertyShape ; {bad} ."), Some(&p)),
        ("_:a sh:targetNode ex:a ; sh:node _:b . _:b sh:node _:a ; sh:class \"C\" .".to_owned(), None),
        // The nearest of two, whichever is read first.
        (
            format!("ex:R sh:targetNode ex:a ; sh:node [ sh:property _:b ] . ex:S sh:targetNode ex:a ; sh:property _:b . _:b {bad} ."),
            Some(&both),
        ),
        (
            format!("ex:S sh:targetNode ex:a ; sh:property _:b . ex:Z sh:targetNode ex:a ; sh:node [ sh:property _:b ] . _:b {bad} ."),
            Some(&both),
        ),
        // A qualified shape stands below its own property shape, not below that one's neighbour.
        (
            "ex:S sh:targetNode ex:a ; sh:property ex:N , [ sh:path ex:p ; sh:qualifiedMinCount 1 ;
                sh:qualifiedValueShape [ sh:class \"C\" ] ] .
             ex:N sh:path ex:p ; sh:qualifiedValueShape [ sh:class ex:D ] ; sh:qualifiedMinCount 1 ;
                sh:qualifiedValueShapesDisjoint true .".to_owned(),
            Some(&in_s),
        ),
        // A name as long as this one floods whatever tells it.
        (format!("ex:{long} sh:targetNode ex:a ; sh:property [ {bad} ] ."), Some(&p)),
    ] {
        let engine = engine("ex:a ex:p ex:b .", &shapes);
        let snapshot = engine.snapshot();
        let errors = compile(&snapshot, shapes_selection(&snapshot)).expect_err(&shapes);
        let [error] = &errors[..] else {
            panic!("one problem: {errors:?}")
        };
        assert_eq!(error.place.as_ref(), place, "{shapes}");
        let told = error.to_string();
        assert!(place.is_none_or(|place| told.ends_with(&format!(" ({place})"))), "{told}");
    }
    // Below two as near: always the same.
    let shapes = format!(
        "ex:S sh:targetNode ex:a ; sh:property _:b . ex:T sh:targetNode ex:a ; sh:property _:b . _:b {bad} ."
    );
    let engine = engine("ex:a ex:p ex:b .", &shapes);
    let snapshot = engine.snapshot();
    let places = [(); 3].map(|()| {
        let errors = compile(&snapshot, shapes_selection(&snapshot)).expect_err(&shapes);
        errors[0].place.clone().expect("a place")
    });
    let one = ["S", "T"].map(|shape| format!("{p}, in shape {}", ex(shape)));
    assert!(one.contains(&places[0]), "{places:?}");
    assert!(places.iter().all(|place| *place == places[0]), "{places:?}");
}

/// SHACL 1.0 §4.4.3: a value conforms to `sh:pattern` if SPARQL's REGEX with `sh:flags`
/// matches it, so a flag also holds for the fixed text a pattern ends in.
#[test]
fn sh_pattern_matches_under_its_flags() {
    for (value, flags, conforms) in [
        ("ABCXYZ", "; sh:flags \"i\"", true),
        (
            "ABCXYZ",
            "; sh:flags \"i\"^^<http://www.w3.org/2001/XMLSchema#string>",
            true,
        ),
        ("ABCXY", "; sh:flags \"i\"", false),
        ("ABCXYZ", "", false),
        ("ABCxyz", "", true),
        ("xyz", "", false),
    ] {
        let store = engine(
            &format!("ex:a ex:p \"{value}\" ."),
            &format!(
                "ex:S a sh:NodeShape ; sh:targetNode ex:a ;
                 sh:property [ sh:path ex:p ; sh:pattern \"\\\\w+xyz\" {flags} ] ."
            ),
        );
        let snapshot = store.snapshot();
        let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
        assert_eq!(report.conforms(), conforms, "{value} {flags}");
    }
}

/// SHACL 1.0 §4.1.2: a literal matches `sh:datatype` only if it isn't ill-typed. Which
/// lexical forms a datatype has is the engine's one datatype map (nrese-xsd's), as OWL
/// reads it: the same literal isn't ill-typed to one and well-typed to the other. Each row:
/// ex:a's one value of ex:v against `sh:datatype`, and whether it is a result. Controls: a
/// valid binary; a valid form past what the engine represents (a 200-digit integer; a
/// dateTimeStamp with 30 fractional digits), which is well-typed, only not represented; a
/// language-tagged literal against rdf:langString. xsd:string takes XML 1.0's characters, as
/// the map does (XSD 1.1 leaves XML 1.0 or 1.1 to the implementation): a string holding
/// U+0001 is ill-typed; a plain string is the control.
///
/// Dates, times and durations by XML Schema 1.1 Part 2's productions, whatever the size of
/// their numbers: a year has any number of digits, but no leading zero past four (`yearFrag`,
/// 56), 29 February needs a leap year (the day-of-month constraint, §3.3.7.2), 24:00:00 takes
/// only zeros after its point (`endOfDayFrag`, 62), an offset ends at 14:00 (`timezoneFrag`,
/// 63); a duration's numbers are any digits (6 to 11), its seconds need one (11), they stand
/// after a `T` (13), and a yearMonthDuration has no days (42). The seconds' digits may stand on
/// one side of the point only (49): where the productions and the regular expressions printed
/// beside them differ, the productions decide. The year 10^11 is the largest represented.
#[test]
fn sh_datatype_rejects_what_the_datatype_map_calls_ill_typed() {
    let huge = "9".repeat(200);
    let mut rows: Vec<(&str, String, &str, bool)> = vec![
        (
            "string holding U+0001",
            "\"a\\u0001b\"^^xsd:string".into(),
            "xsd:string",
            true,
        ),
        (
            "control: a plain string",
            "\"plain\"".into(),
            "xsd:string",
            false,
        ),
        (
            "hexBinary GG",
            "\"GG\"^^xsd:hexBinary".into(),
            "xsd:hexBinary",
            true,
        ),
        (
            "base64Binary !!!!",
            "\"!!!!\"^^xsd:base64Binary".into(),
            "xsd:base64Binary",
            true,
        ),
        (
            "dateTimeStamp without a timezone",
            "\"2026-11-09T00:00:00\"^^xsd:dateTimeStamp".into(),
            "xsd:dateTimeStamp",
            true,
        ),
        (
            "token with a double space",
            "\"a  b\"^^xsd:token".into(),
            "xsd:token",
            true,
        ),
        (
            "control: hexBinary 0FA1",
            "\"0FA1\"^^xsd:hexBinary".into(),
            "xsd:hexBinary",
            false,
        ),
        (
            "control: a 200-digit integer",
            format!("\"{huge}\"^^xsd:integer"),
            "xsd:integer",
            false,
        ),
        (
            "control: a 200-digit nonNegativeInteger",
            format!("\"{huge}\"^^xsd:nonNegativeInteger"),
            "xsd:nonNegativeInteger",
            false,
        ),
        (
            "control: dateTimeStamp past the represented precision",
            "\"2026-11-09T00:00:00.123456789012345678901234567890Z\"^^xsd:dateTimeStamp".into(),
            "xsd:dateTimeStamp",
            false,
        ),
        (
            "control: a language-tagged literal",
            "\"a\"@en".into(),
            "rdf:langString",
            false,
        ),
        // RDF 1.1 Concepts §3.3: a language-tagged string is any lexical form with a tag; the
        // XML character restriction is xsd:string's (the U+0001 row above), not rdf:langString's.
        (
            "language-tagged string holding U+0001",
            "\"a\\u0001b\"@en".into(),
            "rdf:langString",
            false,
        ),
    ];
    for (datatype, lexical, result) in [
        ("xsd:dateTime", "100000000001-01-01T00:00:00Z", false),
        ("xsd:dateTime", "100000000001-01-01T00:00:00", false),
        ("xsd:date", "100000000001-01-01", false),
        ("xsd:gYear", "100000000001", false),
        ("xsd:gYearMonth", "100000000001-01", false),
        ("xsd:dateTimeStamp", "100000000001-01-01T00:00:00Z", false),
        ("xsd:dateTime", "100000000000-01-01T00:00:00Z", false),
        ("xsd:date", "100000000000-01-01", false),
        ("xsd:gYear", "100000000000", false),
        ("xsd:gYearMonth", "100000000000-01", false),
        ("xsd:dateTime", "100000000001-13-01T00:00:00Z", true),
        ("xsd:date", "100000000001-13-01", true),
        ("xsd:gYearMonth", "100000000001-13", true),
        ("xsd:gYear", "0100000000001", true),
        ("xsd:dateTime", "-100000000001-01-01T00:00:00Z", false),
        ("xsd:date", "-100000000001-01-01", false),
        ("xsd:gYear", "-100000000001", false),
        ("xsd:gYearMonth", "-100000000001-01", false),
        ("xsd:dateTime", "100000000400-02-29T00:00:00Z", false),
        ("xsd:date", "100000000400-02-29", false),
        ("xsd:date", "-100000000400-02-29+14:00", false),
        ("xsd:dateTime", "100000000100-02-29T00:00:00Z", true),
        ("xsd:dateTime", "2001-02-29T00:00:00", true),
        ("xsd:date", "100000000100-02-29", true),
        ("xsd:dateTime", "100000000000-12-31T24:00:00Z", false),
        ("xsd:dateTime", "2026-01-01T24:00:00", false),
        ("xsd:dateTime", "2026-01-01T24:00:00.000", false),
        (
            "xsd:dateTime",
            "2026-01-01T24:00:00.0000000000000000001",
            true,
        ),
        ("xsd:time", "24:00:00", false),
        ("xsd:time", "24:00:00.000", false),
        ("xsd:time", "24:00:00.0000000000000000001", true),
        ("xsd:dateTime", "2026-01-01T00:00:00+14:01", true),
        ("xsd:date", "2026-01-01+14:01", true),
        ("xsd:gDay", "---31+14:01", true),
        ("xsd:duration", "P9223372036854775808M", false),
        ("xsd:yearMonthDuration", "P9223372036854775808M", false),
        ("xsd:duration", "PT200000000000000000000S", false),
        ("xsd:dayTimeDuration", "PT200000000000000000000S", false),
        ("xsd:duration", "PT.5S", false),
        ("xsd:duration", "PT1.S", false),
        ("xsd:duration", "PT.S", true),
        ("xsd:duration", "P1S", true),
        ("xsd:yearMonthDuration", "P1M1D", true),
        ("xsd:yearMonthDuration", "P9223372036854775808M1D", true),
    ] {
        rows.push((
            lexical,
            format!("\"{lexical}\"^^{datatype}"),
            datatype,
            result,
        ));
    }
    let mut wrong = Vec::new();
    for (row, value, datatype, result) in rows {
        let engine = engine(
            &format!("ex:a ex:v {value} ."),
            &format!(
                "ex:S a sh:NodeShape ; sh:targetNode ex:a ;
                   sh:property [ sh:path ex:v ; sh:datatype {datatype} ] ."
            ),
        );
        let snapshot = engine.snapshot();
        let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
        assert!(report.failures.is_empty(), "{row}: {:?}", report.failures);
        if report.results.len() != usize::from(result) {
            wrong.push(format!("{row} ({datatype}): {:?}", report.results));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The selection decides what is validated: one graph or all, with or without the shapes
/// graph, asserted statements or also inferred ones.
#[test]
fn the_selection_decides_which_statements_are_validated() {
    let engine = engine(
        "ex:a a ex:Person ; ex:name \"A\" .",
        "ex:Typed a sh:NodeShape ; sh:targetSubjectsOf rdf:type ;
           sh:property [ sh:path ex:name ; sh:minCount 1 ] .",
    );
    insert(&engine, "ex:b a ex:Person .", Some("http://example.com/g1"));
    // An inferred type, as the reasoner would store it.
    let mut tx = engine.transaction();
    let term = |iri: &str| tx.intern(NamedNodeRef::new_unchecked(iri).into());
    let inferred = EncodedTriple::new(
        term("http://example.com/c"),
        term("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        term("http://example.com/Agent"),
    );
    tx.insert_inferred(inferred);
    tx.commit().expect("commit");

    let snapshot = engine.snapshot();
    let shapes = compiled(&snapshot);
    let focus_nodes = |selection: Selection| -> Vec<String> {
        let mut nodes: Vec<String> = validate(&snapshot, &shapes, selection)
            .results
            .iter()
            .map(|result| result.focus_node.to_string())
            .collect();
        nodes.sort();
        nodes
    };
    // The default graph: ex:a has a name, the inferred ex:c doesn't.
    assert_eq!(focus_nodes(DEFAULT), [ex("c")]);
    // Asserted statements only: no ex:c.
    let asserted = Selection {
        model: ReadModel::Asserted,
        ..DEFAULT
    };
    assert!(focus_nodes(asserted).is_empty());
    // Every graph: ex:b in g1, and the shape itself, which is typed in the shapes graph.
    let all = Selection::of(GraphSelector::Any);
    assert_eq!(focus_nodes(all), [ex("Typed"), ex("b"), ex("c")]);
    // Every graph except the shapes graph.
    let data = all.excluding(id(&snapshot, SHAPES_GRAPH));
    assert_eq!(focus_nodes(data), [ex("b"), ex("c")]);
}

/// Shapes that refer to themselves terminate, and still find a violation down the chain.
#[test]
fn recursive_shapes_terminate() {
    let shapes = "ex:Person a sh:NodeShape ; sh:targetNode ex:a ;
        sh:property [ sh:path ex:name ; sh:minCount 1 ] ;
        sh:property [ sh:path ex:knows ; sh:node ex:Person ] .";
    let cycle = "ex:a ex:name \"A\" ; ex:knows ex:b . ex:b ex:name \"B\" ; ex:knows ex:a .";
    let engine_ok = engine(cycle, shapes);
    let snapshot = engine_ok.snapshot();
    assert!(validate(&snapshot, &compiled(&snapshot), DEFAULT).conforms());

    let broken = "ex:a ex:name \"A\" ; ex:knows ex:b . ex:b ex:knows ex:a .";
    let engine_broken = engine(broken, shapes);
    let snapshot = engine_broken.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(report.results.len(), 1, "{report:#?}");
    assert_eq!(report.results[0].component.as_str(), Component::Node.iri());
    assert_eq!(
        report.results[0].value.as_ref().map(ToString::to_string),
        Some(ex("b"))
    );
}

#[test]
fn severities_messages_and_deactivation() {
    let engine = engine(
        "ex:a ex:age 200 .",
        "ex:Age sh:targetNode ex:a ; sh:severity sh:Warning ; sh:message \"too old\"@en ;
           sh:path ex:age ; sh:maxInclusive 150 .
         ex:Custom sh:targetNode ex:a ; sh:severity ex:Blocker ; sh:path ex:age ; sh:minCount 2 .
         ex:Off sh:targetNode ex:a ; sh:deactivated true ; sh:path ex:age ; sh:maxCount 0 .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert!(!report.conforms(), "a warning is a result too");
    let mut found: Vec<(String, String, Vec<String>)> = report
        .results
        .iter()
        .map(|result| {
            (
                result.source_shape.to_string(),
                result.severity.to_string(),
                result.messages.iter().map(ToString::to_string).collect(),
            )
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            (
                ex("Age"),
                format!("<{SH}Warning>"),
                vec!["\"too old\"@en".to_owned()]
            ),
            (ex("Custom"), ex("Blocker"), vec![]),
        ]
    );
}

/// The report as RDF: `sh:conforms`, one node per result, and paths written as SHACL
/// writes them.
#[test]
fn the_report_is_an_rdf_graph() {
    let sh = |local: &str| NamedNode::new_unchecked(format!("{SH}{local}"));
    let engine = engine(
        "ex:a ex:parent ex:b . ex:c ex:parent ex:b . ex:b ex:name 1 .",
        "ex:Siblings sh:targetNode ex:a ;
           sh:path ( ex:parent [ sh:inversePath ex:parent ] ) ; sh:maxCount 1 .
         ex:Fine sh:targetNode ex:b ; sh:path ex:name ; sh:minCount 1 .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(report.results.len(), 1);
    let path = report.results[0].path.clone().expect("path");
    assert_eq!(
        path.to_string(),
        "(<http://example.com/parent>/^<http://example.com/parent>)"
    );
    assert!(matches!(path, PropertyPath::Sequence(_)));

    let graph: Graph = report.to_triples().into_iter().collect();
    let conforms: Vec<String> = graph
        .triples_for_predicate(&sh("conforms"))
        .map(|triple| triple.object.to_string())
        .collect();
    assert_eq!(
        conforms,
        ["\"false\"^^<http://www.w3.org/2001/XMLSchema#boolean>"]
    );
    let result = graph
        .triples_for_predicate(&sh("result"))
        .next()
        .expect("a result")
        .object;
    let TermRef::BlankNode(result) = result else {
        panic!("a result is a blank node");
    };
    let field = |local: &str| {
        graph
            .object_for_subject_predicate(result, &sh(local))
            .map(|term| term.to_string())
    };
    assert_eq!(field("focusNode"), Some(ex("a")));
    assert_eq!(field("sourceShape"), Some(ex("Siblings")));
    assert_eq!(
        field("sourceConstraintComponent"),
        Some(format!("<{SH}MaxCountConstraintComponent>"))
    );
    assert_eq!(field("resultSeverity"), Some(format!("<{SH}Violation>")));
    assert_eq!(field("value"), None);
    // The path is a two-member list whose second member is an inverse path.
    assert_eq!(graph.triples_for_predicate(&sh("inversePath")).count(), 1);
    let first = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#first");
    assert_eq!(graph.triples_for_predicate(&first).count(), 2);

    // A conforming report says so and has no results.
    let empty = nrese_shacl::ValidationReport::default();
    let graph: Graph = empty.to_triples().into_iter().collect();
    assert_eq!(graph.len(), 2);
    assert!(empty.conforms());
}

/// `$PATH` is the property shape's path where it is a triple pattern's predicate, and only
/// there (SHACL §5.2): a literal and a longer name keep their text, and any other use is
/// ill-formed. A sequence path joins through its middle nodes as the path written there
/// would: each solution is one result, so two ways to the same value are two results.
#[test]
fn path_is_substituted_only_as_a_predicate() {
    let literal = "ex:a ex:p \"$PATH\" .";
    let two_ways = "ex:a ex:p ex:m1, ex:m2 . ex:m1 ex:q ex:z . ex:m2 ex:q ex:z .";
    for (data, path, query, expected) in [
        (
            literal,
            "ex:p",
            r#"SELECT $this ?value WHERE { $this $PATH ?value FILTER(STR(?value) != "$PATH") }"#,
            Ok(0),
        ),
        (
            literal,
            "ex:p",
            "SELECT $this ?value WHERE { $this $PATH ?value
               OPTIONAL { ?value <http://example.com/q> ?PATHX } FILTER(!BOUND(?PATHX)) }",
            Ok(1),
        ),
        (
            literal,
            "ex:p",
            "SELECT $this ?value WHERE { $this $PATH ?value . ?value <http://example.com/q> $PATH }",
            Err("other than as a predicate"),
        ),
        (
            two_ways,
            "( ex:p ex:q )",
            "SELECT $this ?value WHERE { $this $PATH ?value }",
            Ok(2),
        ),
    ] {
        let engine = engine(
            data,
            &format!(
                "ex:S sh:targetNode ex:a ; sh:property [ sh:path {path} ; sh:sparql [ sh:select '''{query}''' ] ] ."
            ),
        );
        let snapshot = engine.snapshot();
        match (compile(&snapshot, shapes_selection(&snapshot)), expected) {
            (Ok(shapes), Ok(results)) => {
                let report = validate(&snapshot, &shapes, DEFAULT);
                assert!(report.failures.is_empty(), "{query}: {:?}", report.failures);
                assert_eq!(report.results.len(), results, "{query}");
            }
            (Err(errors), Err(problem)) => assert!(
                errors.iter().any(|error| error.message.contains(problem)),
                "{query}: {errors:?}"
            ),
            (outcome, _) => panic!("{query}: {:?}", outcome.map(|shapes| shapes.len())),
        }
    }
}

/// What makes the shapes graph of `shapes` ill-formed; nothing if it compiles.
fn problems(shapes: &str) -> Vec<String> {
    let engine = engine("ex:a ex:p ex:b .", shapes);
    let snapshot = engine.snapshot();
    let errors = compile(&snapshot, shapes_selection(&snapshot)).err();
    let errors = errors.into_iter().flatten();
    errors.map(|error| error.message).collect()
}

/// `MINUS`, `VALUES`, `SERVICE` and `AS` of a pre-bound variable make a query ill-formed
/// wherever they stand (SHACL Appendix A): here in an `EXISTS`, in each place that takes an
/// expression and under the patterns that hold others. So does a subquery of a subquery there
/// that leaves out `$this`. The same places take an `EXISTS` without them, whose outermost
/// subqueries project `$this` or, unlike SHACL 1.0, not.
#[test]
fn forbidden_forms_are_ill_formed_in_every_place_of_a_query() {
    let places = [
        "SELECT $this { $this ex:p ?o FILTER(EXPR) }",
        "SELECT $this { $this ex:p ?o BIND(EXPR AS ?b) }",
        "SELECT $this { $this ex:p ?o OPTIONAL { ?o ex:p ?z FILTER(EXPR) } }",
        "SELECT $this (EXPR AS ?b) { $this ex:p ?o }",
        "SELECT $this { $this ex:p ?o } GROUP BY $this (EXPR AS ?b)",
        "SELECT $this { $this ex:p ?o } GROUP BY $this HAVING(EXPR)",
        "SELECT $this { $this ex:p ?o } GROUP BY $this HAVING(MAX(EXPR))",
        "SELECT $this (MAX(EXPR) AS ?b) { $this ex:p ?o } GROUP BY $this",
        "SELECT $this { $this ex:p ?o } ORDER BY (EXPR)",
        "SELECT $this { $this ex:p ?o } ORDER BY ?o DESC(EXPR)",
        "SELECT $this { { SELECT $this { $this ex:p ?o } ORDER BY (EXPR) } }",
        "SELECT $this { $this ex:p ?o FILTER((EXPR) IN (true)) }",
        "SELECT $this { $this ex:p ?o FILTER(true IN (false, EXPR)) }",
        "SELECT $this { $this ex:p ?o FILTER(STR(EXPR) = \"true\") }",
        "SELECT $this { $this ex:p ?o FILTER(IF(true, EXPR, false)) }",
        "SELECT $this { $this ex:p ?o FILTER(COALESCE(?z, EXPR)) }",
        "SELECT $this { $this ex:p ?o FILTER(false || !(EXPR)) }",
        "SELECT $this { $this ex:p ?o FILTER NOT EXISTS { $this ex:p ?z FILTER(EXPR) } }",
        "SELECT $this { { $this ex:p ?o } UNION { $this ex:p ?o FILTER(EXPR) } }",
        "SELECT $this { GRAPH ?g { $this ex:p ?o FILTER(EXPR) } }",
        "SELECT $this { $this ex:p ?o LATERAL { ?o ex:p ?z FILTER(EXPR) } }",
    ];
    let forms = [
        ("$this ex:p ?x MINUS { ?x ex:p ?y }", Some("uses MINUS")),
        ("VALUES ?x { 1 }", Some("uses VALUES")),
        ("SERVICE ex:s { ?x ex:p ?y }", Some("uses SERVICE")),
        (
            "BIND(1 AS $this)",
            Some("binds the pre-bound variable ?this"),
        ),
        ("$this ex:p ?x", None),
        ("{ SELECT $this { $this ex:p ?y } }", None),
        ("{ SELECT ?x { $this ex:p ?x } }", None),
        (
            "{ SELECT ?x { { SELECT ?x { $this ex:p ?x } } } }",
            Some("project ?this "),
        ),
    ];
    let mut wrong = Vec::new();
    for place in places {
        for (form, problem) in forms {
            let query = place.replace("EXPR", &format!("EXISTS {{ {form} }}"));
            let found = problems(&format!(
                "ex:S sh:targetNode ex:a ; sh:sparql [ sh:select
                   '''PREFIX ex: <http://example.com/> {query}''' ] ."
            ));
            let right = match problem {
                Some(problem) => found.iter().any(|message| message.contains(problem)),
                None => found.is_empty(),
            };
            if !right {
                wrong.push(format!("{query}\n  expected {problem:?}, found {found:?}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Every subquery of an `ASK` validator projects `$this`, `$value` and the component's
/// parameters (SHACL Appendix A), its first and one that is all of its pattern included, but
/// for the outermost in an `EXISTS`; the `ASK` itself projects nothing and needn't name them.
#[test]
fn an_ask_validators_subqueries_project_what_is_pre_bound() {
    for (query, problem) in [
        ("ASK { $this ex:p $value }", None),
        ("ASK { FILTER($value = $p1) }", None),
        (
            "ASK { { SELECT $this $p1 $value { $this ex:p $value } } }",
            None,
        ),
        ("ASK { { SELECT ?x { ?x ex:p ?y } } }", Some("?this")),
        ("ASK { SELECT ?x { ?x ex:p ?y } }", Some("?this")),
        (
            "ASK { { SELECT $this $value { $this ex:p $value } } }",
            Some("?p1"),
        ),
        (
            "ASK { { SELECT $this $p1 { $this ex:p ?y } } }",
            Some("?value"),
        ),
        (
            "ASK { $this ex:p ?o LATERAL { SELECT ?x { ?o ex:p ?x } } }",
            Some("?this"),
        ),
        (
            "ASK { FILTER EXISTS { SELECT ?y { $this ex:p ?y } } }",
            None,
        ),
        (
            "ASK { FILTER EXISTS { SELECT ?y { { SELECT ?y { $this ex:p ?y } } } } }",
            Some("?this"),
        ),
    ] {
        let found = problems(&format!(
            "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:p1 ] ;
               sh:validator [ a sh:SPARQLAskValidator ; sh:ask
                 '''PREFIX ex: <http://example.com/> {query}''' ] .
             ex:S a sh:NodeShape ; sh:targetNode ex:a ; ex:p1 1 ."
        ));
        let right = match problem {
            Some(missing) => {
                matches!(&found[..], [one] if one.contains(&format!("project {missing} ")))
            }
            None => found.is_empty(),
        };
        assert!(right, "{query}: {found:?}");
    }
}

/// A subquery of a `SELECT` constraint's own pattern projects `$this` (SHACL Appendix A),
/// under whatever pattern it stands.
#[test]
fn a_subquery_of_the_querys_own_pattern_projects_this() {
    for place in [
        "{ SUBQUERY }",
        "$this ex:p ?o OPTIONAL { SUBQUERY }",
        "{ $this ex:p ?o } UNION { SUBQUERY }",
        "GRAPH ?g { SUBQUERY }",
        "$this ex:p ?o LATERAL { SUBQUERY }",
        "$this ex:p ?o LATERAL { OPTIONAL { SUBQUERY } }",
        "{ SELECT $this { { SUBQUERY } } }",
    ] {
        for (subquery, problem) in [
            ("SELECT $this ?x { $this ex:p ?x }", None),
            ("SELECT ?x { $this ex:p ?x }", Some("?this")),
        ] {
            let query = place.replace("SUBQUERY", subquery);
            let found = problems(&format!(
                "ex:S sh:targetNode ex:a ; sh:sparql [ sh:select
                   '''PREFIX ex: <http://example.com/> SELECT $this {{ {query} }}''' ] ."
            ));
            let right = match problem {
                Some(missing) => {
                    matches!(&found[..], [one] if one.contains(&format!("project {missing} ")))
                }
                None => found.is_empty(),
            };
            assert!(right, "{query}: {found:?}");
        }
    }
}

/// In an `EXISTS`, a subquery below another projects `$this`, whether that one does or not;
/// the outermost ones needn't, side by side, nor those of an `EXISTS` inside, which starts anew.
#[test]
fn a_subquery_below_another_in_an_exists_projects_this() {
    for (exists, problem) in [
        ("SELECT ?x { $this ex:p ?x }", None),
        ("{ SELECT ?x { $this ex:p ?x } } { SELECT ?y { $this ex:p ?y } }", None),
        ("{ SELECT ?x { $this ex:p ?x } } UNION { SELECT ?y { $this ex:p ?y } }", None),
        ("SELECT ?x { { SELECT $this ?x { $this ex:p ?x } } }", None),
        ("SELECT ?x { $this ex:p ?x FILTER EXISTS { SELECT ?y { $this ex:p ?y } } }", None),
        ("SELECT ?x { { SELECT ?x { $this ex:p ?x } } }", Some("?this")),
        ("SELECT $this ?x { { SELECT ?x { $this ex:p ?x } } }", Some("?this")),
        ("SELECT ?x { { SELECT ?x { ?s ex:p ?x FILTER(?s = $this) } } }", Some("?this")),
        ("SELECT ?x { ?x ex:p ?z LATERAL { SELECT ?y { $this ex:p ?y } } }", Some("?this")),
        ("SELECT ?x { ?x ex:p ?z FILTER EXISTS { SELECT ?y { { SELECT ?y { $this ex:p ?y } } } } }", Some("?this")),
        ("SELECT ?value { { SELECT DISTINCT ?value ?score { $this ex:item ?value . ?value ex:score ?score }
            ORDER BY DESC(?score) LIMIT 2 } } GROUP BY ?value HAVING(COUNT(?score) = 2 && MIN(?score) >= 5)", Some("?this")),
    ] {
        let found = problems(&format!(
            "ex:S sh:targetNode ex:a ; sh:sparql [ sh:select '''PREFIX ex: <http://example.com/>
               SELECT $this ?value {{ $this ex:item ?value FILTER NOT EXISTS {{ {exists} }} }}''' ] ."
        ));
        let right = match problem {
            Some(missing) => matches!(&found[..], [one] if one.contains(&format!("project {missing} "))),
            None => found.is_empty(),
        };
        assert!(right, "{exists}: {found:?}");
    }
}

/// A refused query's message says where the standard restricts it.
#[test]
fn a_refused_query_cites_the_restrictions() {
    let shapes =
        "ex:S sh:targetNode ex:a ; sh:sparql [ sh:select 'SELECT $this { VALUES ?x { 1 } }' ] .";
    let expected = "a SPARQL query uses VALUES (SHACL Appendix A)";
    assert_eq!(problems(shapes), [expected]);
}

/// The value of `$this` is put into a subquery of an `EXISTS` that doesn't project it too: of
/// ex:a, which has an ex:p, and ex:c, which has none, exactly ex:c is reported. Were `$this` a
/// variable of the subquery's own, ex:a's ex:p would answer for ex:c too.
#[test]
fn this_is_put_into_a_subquery_of_an_exists_that_does_not_project_it() {
    for pattern in [
        "FILTER NOT EXISTS { SELECT ?x { $this ex:p ?x } }",
        "FILTER NOT EXISTS { { SELECT ?x { $this ex:p ?x } LIMIT 1 } }",
        "FILTER NOT EXISTS { SELECT ?x { ?s ex:p ?x FILTER(?s = $this) } }",
        "FILTER NOT EXISTS { { SELECT ?x { $this ex:p ?x } } { SELECT ?y { $this ex:p ?y } } }",
        "FILTER NOT EXISTS { SELECT ?x { { SELECT $this ?x { $this ex:p ?x } } } }",
        "FILTER NOT EXISTS { SELECT ?x { ?s ex:p ?x FILTER EXISTS { SELECT ?y { $this ex:p ?y } } } }",
        "FILTER NOT EXISTS { { SELECT (COUNT(?x) AS ?n) { $this ex:p ?x } HAVING(COUNT(?x) > 0) } }",
        "FILTER NOT EXISTS { ?s ex:p ?o FILTER EXISTS { SELECT ?x { $this ex:p ?x } } }",
        "$this ex:q ?value FILTER NOT EXISTS { SELECT ?x { $this ex:p ?x } }",
    ] {
        let engine = engine(
            "ex:a ex:p ex:b ; ex:q 1 . ex:c ex:q 1 .",
            &format!(
                "ex:S sh:targetNode ex:a , ex:c ; sh:sparql [ sh:select
                   '''PREFIX ex: <http://example.com/> SELECT $this {{ {pattern} }}''' ] ."
            ),
        );
        let snapshot = engine.snapshot();
        let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
        assert!(
            report.failures.is_empty(),
            "{pattern}: {:?}",
            report.failures
        );
        let nodes: Vec<String> = report
            .results
            .iter()
            .map(|result| result.focus_node.to_string())
            .collect();
        assert_eq!(nodes, [ex("c")], "{pattern}");
    }
}

/// SHACL-SPARQL reads the statements Core reads: a shapes graph left out of the data is
/// left out of the queries' default graph too, so the two agree on a data-like statement in
/// it, and `GRAPH $shapesGraph` still reads the shapes (RSH-06).
#[test]
fn sparql_constraints_read_the_data_core_reads() {
    let engine = engine(
        "ex:a ex:p ex:b .",
        r#"ex:a ex:q ex:c .
        ex:Core sh:targetNode ex:a ; sh:property [ sh:path ex:q ; sh:maxCount 0 ] .
        ex:Sparql sh:targetNode ex:a ;
            sh:sparql [ sh:select "SELECT $this WHERE { $this <http://example.com/q> ?o }" ] .
        ex:Shapes sh:targetNode ex:a ; sh:sparql [ sh:select
            "SELECT $this WHERE { GRAPH $shapesGraph { $this <http://example.com/q> ?o } }" ] ."#,
    );
    let snapshot = engine.snapshot();
    let shapes = compiled(&snapshot);
    let data = Selection::of(GraphSelector::Any).excluding(id(&snapshot, SHAPES_GRAPH));
    let report = validate(&snapshot, &shapes, data);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let sources: Vec<String> = report
        .results
        .iter()
        .map(|result| result.source_shape.to_string())
        .collect();
    assert_eq!(
        sources,
        [ex("Shapes")],
        "only the query that reads the shapes graph"
    );
}

/// A selection's form doesn't change what a SPARQL constraint reads: its own `FROM` or
/// `FROM NAMED` is replaced by the selected data whatever the selection's form, so leaving
/// out a graph that holds nothing changes nothing, and the default graph alone is pinned as
/// every other selection is.
#[test]
fn a_constraints_dataset_is_the_selection_whatever_its_form() {
    for clause in [
        "FROM <http://example.com/shapes>",
        "FROM NAMED <http://example.com/shapes>",
    ] {
        let engine = engine(
            "ex:a ex:p ex:b .",
            &format!(
                "ex:Sparql sh:targetNode ex:a ; sh:sparql [ sh:select
                  \"SELECT $this {clause} WHERE {{ $this <http://example.com/p> ?o }}\" ] ."
            ),
        );
        let snapshot = engine.snapshot();
        let shapes = compiled(&snapshot);
        let results = |selection: Selection| {
            let report = validate(&snapshot, &shapes, selection);
            assert!(
                report.failures.is_empty(),
                "{clause}: {:?}",
                report.failures
            );
            report.results.len()
        };
        // ex:p is a term, but no graph is named so: leaving it out leaves the data as it is.
        let any = Selection::of(GraphSelector::Any);
        let p = id(&snapshot, "http://example.com/p");
        for selection in [any, any.excluding(p), DEFAULT] {
            assert_eq!(results(selection), 1, "{clause}, {selection:?}");
        }
    }
}

/// Pre-binding puts `$currentShape` and `$shapesGraph` in throughout the query (SHACL
/// Appendix A: every basic graph pattern is joined with the pre-bound values), subqueries
/// included, though a subquery needn't project them: unprojected, they are still
/// bound inside it (research round 12).
#[test]
fn current_shape_and_shapes_graph_are_bound_in_subqueries() {
    for query in [
        "SELECT $this WHERE { { SELECT $this WHERE {
           $this <http://example.com/p> ?v FILTER(sameTerm($currentShape, <http://example.com/S>)) } } }",
        "SELECT $this WHERE { { SELECT $this WHERE {
           $this <http://example.com/p> ?v GRAPH $shapesGraph { $currentShape a <http://www.w3.org/ns/shacl#NodeShape> } } } }",
    ] {
        let engine = engine(
            "ex:a ex:p ex:b .",
            &format!("ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''{query}''' ] ."),
        );
        let snapshot = engine.snapshot();
        let shapes = compiled(&snapshot);
        let report = validate(&snapshot, &shapes, DEFAULT);
        assert!(report.failures.is_empty(), "{query}: {:?}", report.failures);
        assert_eq!(report.results.len(), 1, "{query}");
    }
}

/// SHACL §6.2: a SPARQL-based constraint component constrains a shape once per combination of
/// the shape's values for its parameters. Two values of ex:p1 and three of ex:p2 are six
/// constraints; the ASK fails where p1 < p2: (1 2), (1 3) and (2 3), so the focus node has
/// three results. Pairing values by position, or stopping at the shorter list, finds fewer.
#[test]
fn a_component_constrains_once_per_combination_of_its_parameter_values() {
    let engine = engine(
        "ex:a ex:q ex:b .",
        "ex:C a sh:ConstraintComponent ;
           sh:parameter [ sh:path ex:p1 ] , [ sh:path ex:p2 ] ;
           sh:validator [ a sh:SPARQLAskValidator ; sh:ask '''ASK { FILTER ($p1 >= $p2) }''' ] .
         ex:S a sh:NodeShape ; sh:targetNode ex:a ; ex:p1 1 , 2 ; ex:p2 1 , 2 , 3 .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(report.results.len(), 3, "{:?}", report.results);
}

/// `Shapes::uses_sparql` (Q07): a store confines a restricted reader's validation to its
/// graphs through the view's quad reads, which SHACL-SPARQL's queries bypass. Each form,
/// nested and deactivated shapes say so; SHACL Core alone doesn't.
#[test]
fn shapes_tell_whether_any_constraint_is_a_sparql_query() {
    let component = "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:p1 ] ;
        sh:validator [ a sh:SPARQLAskValidator ; sh:ask '''ASK { FILTER (true) }''' ] .";
    let select = "sh:sparql [ sh:select 'SELECT $this WHERE { FILTER (false) }' ]";
    let cases = [
        (
            "core only",
            "ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:minCount 1 ] .".to_owned(),
            false,
        ),
        (
            "sh:sparql",
            format!("ex:S sh:targetNode ex:a ; {select} ."),
            true,
        ),
        (
            "component",
            format!("{component} ex:S sh:targetNode ex:a ; ex:p1 1 ."),
            true,
        ),
        (
            "nested in sh:node",
            format!("ex:S sh:targetNode ex:a ; sh:node ex:N . ex:N {select} ."),
            true,
        ),
        (
            "nested in sh:property",
            format!("ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; {select} ] ."),
            true,
        ),
        (
            "deactivated",
            format!("ex:S sh:targetNode ex:a ; sh:deactivated true ; {select} ."),
            true,
        ),
    ];
    for (case, shapes, expected) in cases {
        let engine = engine("ex:a ex:p ex:b .", &shapes);
        let snapshot = engine.snapshot();
        assert_eq!(compiled(&snapshot).uses_sparql(), expected, "{case}");
    }
}

/// Guard: with room for them, every combination's result is reported:
/// 8^4 = 4096, each with the shape's 4 KiB message.
#[test]
fn a_component_s_results_are_all_reported_when_affordable() {
    let store = engine("ex:a ex:q ex:b .", &failing_component(4, 8, 4096));
    let snapshot = store.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(report.results.len(), 4096);
    assert!(
        report
            .results
            .iter()
            .all(|result| result.messages.len() == 1 && result.messages[0].value().len() == 4096)
    );
}

/// A validation's results and their decoded messages are charged to its
/// envelope. 8^4 results, each decoding a 4 KiB message, are 16 MiB of message text alone;
/// a 1 MiB envelope refuses them: the outcome is that refusal, with no report.
#[test]
fn a_component_s_results_past_the_envelope_are_refused() {
    let store = engine("ex:a ex:q ex:b .", &failing_component(4, 8, 4096));
    let snapshot = store.snapshot();
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(1 << 20), None),
        ..Resources::default()
    };
    let outcome = nrese_shacl::validate(&snapshot, &compiled(&snapshot), DEFAULT, &resources);
    assert!(
        matches!(outcome, Err(QueryEvaluationError::MemoryLimit(_))),
        "{:?}",
        outcome.map(|report| report.results.len())
    );
}

/// Guard (fails on 707e24dd): what a change's validation finds in the
/// state before is charged per result found and returned per result found, though the set
/// it is compared in keeps one of each. Sixteen shapes each fail all 16^2 combinations of a
/// component with the same result (a result names no combination); an unrelated change
/// introduces nothing, and a 1 MiB envelope affords it, one shape at a time.
#[test]
fn repeated_results_of_a_change_s_validation_are_returned() {
    let values: Vec<String> = (0..16).map(|v| v.to_string()).collect();
    let values = values.join(" , ");
    let shapes: Vec<String> = (0..16)
        .map(|s| {
            format!(
                "ex:S{s} a sh:NodeShape ; sh:targetNode ex:a ; ex:p0 {values} ; ex:p1 {values} ."
            )
        })
        .collect();
    let store = engine(
        "ex:a ex:q ex:b .",
        &format!(
            "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:p0 ] , [ sh:path ex:p1 ] ;
               sh:validator [ a sh:SPARQLAskValidator ; sh:ask '''ASK {{ FILTER(false) }}''' ] .
             {}",
            shapes.join("\n")
        ),
    );
    let before = store.snapshot();
    let compiled_before = compiled(&before);
    let mut tx = store.transaction();
    tx.insert(QuadRef::new(
        NamedNodeRef::new_unchecked("http://example.com/z"),
        NamedNodeRef::new_unchecked("http://example.com/q"),
        NamedNodeRef::new_unchecked("http://example.com/w"),
        GraphNameRef::DefaultGraph,
    ));
    let changed: Vec<_> = tx.inserted().collect();
    let after = tx.pending_snapshot();
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(1 << 20), None),
        ..Resources::default()
    };
    let introduced = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled_before,
        DEFAULT,
        &changed,
        &resources,
    );
    assert!(
        matches!(&introduced, Ok(report) if report.results.is_empty()),
        "{:?}",
        introduced.map(|report| report.results.len())
    );
}

/// Shapes with a component whose SELECT node validator reports `?failure` once for each of
/// `values` parameter values on ex:S (targeting ex:a), and, with `named`, a property shape
/// that ex:a fails (no ex:name): `values` failures, each the same 85-byte message.
fn failure_component(values: usize, named: bool) -> String {
    let values: Vec<String> = (0..values).map(|v| v.to_string()).collect();
    format!(
        "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:p ] ;
           sh:nodeValidator [ a sh:SPARQLSelectValidator ;
             sh:select '''SELECT $this ?failure WHERE {{ BIND(true AS ?failure) }}''' ] .
         ex:S a sh:NodeShape ; sh:targetNode ex:a ; ex:p {} {} .",
        values.join(" , "),
        if named {
            "; sh:property [ sh:path ex:name ; sh:minCount 1 ]"
        } else {
            ""
        }
    )
}

/// The failures a validation keeps are charged once, and the report takes
/// them over with their charge. 8192 failures of 85 bytes are charged 133 bytes each kept
/// (the text's slot twice and the text; no key, as nothing compares them): 1,089,536
/// bytes, which a 1.5 MiB envelope affords once (not twice). The report is returned, with
/// every failure.
#[test]
fn a_failure_report_that_fits_once_is_returned() {
    let store = engine("ex:b ex:q ex:c .", &failure_component(8192, false));
    let snapshot = store.snapshot();
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(3 << 19), None),
        ..Resources::default()
    };
    let outcome = nrese_shacl::validate(&snapshot, &compiled(&snapshot), DEFAULT, &resources)
        .map(|report| (report.results.len(), report.failures.len()));
    assert!(matches!(outcome, Ok((0, 8192))), "{outcome:?}");
}

/// Incremental: a change's validation keeps the failures of the state after with their keys,
/// charged once, and matches the state before's against them by key in a charged index,
/// making none of its own. 4096 failures in each state at the node the change has the walk
/// evaluate, the same on both sides, so none is the change's: the later ones (277 bytes
/// each, 1,134,592) and the index (17 bytes each, 69,632) fit a 1.25 MiB envelope at once;
/// the later ones charged a second time would not.
#[test]
fn a_change_s_failures_are_charged_once_beside_their_comparison() {
    let store = engine("ex:b ex:q ex:c .", &failure_component(4096, true));
    let before = store.snapshot();
    let compiled_before = compiled(&before);
    let mut tx = store.transaction();
    tx.insert(QuadRef::new(
        NamedNodeRef::new_unchecked("http://example.com/z"),
        NamedNodeRef::new_unchecked("http://example.com/q"),
        NamedNodeRef::new_unchecked("http://example.com/w"),
        GraphNameRef::DefaultGraph,
    ));
    let changed: Vec<_> = tx.inserted().collect();
    let after = tx.pending_snapshot();
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(5 << 18), None),
        ..Resources::default()
    };
    let outcome = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled_before,
        DEFAULT,
        &changed,
        &resources,
    )
    .map(|report| (report.results.len(), report.failures.len()));
    assert!(matches!(outcome, Ok((0, 0))), "{outcome:?}");
}

/// RSH-07: a validation runs on its caller's resources, its SHACL-SPARQL queries included,
/// nested shapes' too. When they stop it (the cancellation fired, or the envelope refused
/// a charge), the outcome is that stop: not a report of what was found before it, and not a
/// "failure" of the constraint whose query was stopped (a commit gate would pass a warning).
#[test]
fn a_stopped_validation_returns_the_stop_not_a_report() {
    let cancelled = {
        let token = CancellationToken::new();
        token.cancel();
        Resources {
            cancellation: Some(token),
            ..Resources::default()
        }
    };
    // Forty subjects of ex:p: the query's three-way product is 64,000 rows, past 64 KiB.
    let small = Resources {
        memory: nrese_exec::Envelope::new(Some(64 * 1024), None),
        ..Resources::default()
    };
    let data: String = (0..40).map(|i| format!("ex:s{i} ex:p ex:o . ")).collect();
    let data = format!("{data} ex:a a ex:Person .");
    let wide = "SELECT $this ?value ?b ?c WHERE { ?value <http://example.com/p> ?x .
        ?b <http://example.com/p> ?y . ?c <http://example.com/p> ?z }";
    let named = "ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
        sh:property [ sh:path ex:name ; sh:minCount 1 ] .";
    let rows = [
        ("a Core shape, cancelled", named.to_owned(), &cancelled),
        (
            "sh:sparql past the envelope",
            format!(
                "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''{wide}''' ] ."
            ),
            &small,
        ),
        (
            "sh:sparql of a nested shape past the envelope",
            format!(
                "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:node ex:N .
                 ex:N a sh:NodeShape ; sh:sparql [ sh:select '''{wide}''' ] ."
            ),
            &small,
        ),
    ];
    for (row, shapes, resources) in rows {
        let engine = engine(&data, &shapes);
        let snapshot = engine.snapshot();
        let outcome = nrese_shacl::validate(&snapshot, &compiled(&snapshot), DEFAULT, resources);
        let stopped = match &outcome {
            Err(QueryEvaluationError::Cancelled) => resources.cancellation.is_some(),
            Err(QueryEvaluationError::MemoryLimit(_)) => resources.cancellation.is_none(),
            _ => false,
        };
        assert!(stopped, "{row}: {outcome:?}");
    }

    // What a change introduces, the same: ex:b is a person without a name.
    let engine = engine(&data, named);
    let before = engine.snapshot();
    let shapes = compiled(&before);
    let mut tx = engine.transaction();
    tx.insert(QuadRef::new(
        NamedNodeRef::new_unchecked("http://example.com/b"),
        NamedNodeRef::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        NamedNodeRef::new_unchecked("http://example.com/Person"),
        GraphNameRef::DefaultGraph,
    ));
    let changed: Vec<_> = tx.inserted().collect();
    let after = tx.pending_snapshot();
    let outcome =
        nrese_shacl::validate_changes(&before, &after, &shapes, DEFAULT, &changed, &cancelled);
    assert!(
        matches!(outcome, Err(QueryEvaluationError::Cancelled)),
        "validate_changes: {outcome:?}"
    );
}

/// A pattern past the size limit of a compiled regular expression, and one within it. The value
/// "a" matches neither.
const PAST_THE_LIMIT: &str = "^([a-z]{1000}){1000}$";
const WITHIN_THE_LIMIT: &str = "^b$";

/// A SELECT constraint that the values of `ex:p` on `ex:a` violate by matching `pattern`, and an
/// ASK validator that they violate by not matching it, each with whether the value "a" conforms.
fn pattern_constraints(pattern: &str) -> [(String, bool); 2] {
    let select = format!(
        "ex:Select a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Q .
         ex:Q sh:select '''SELECT $this WHERE {{
             $this <http://example.com/p> ?v FILTER REGEX(?v, \"{pattern}\") }}''' ."
    );
    let ask = format!(
        "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:checked ] ;
           sh:validator [ a sh:SPARQLAskValidator ;
             sh:ask '''ASK {{ FILTER REGEX($value, \"{pattern}\") }}''' ] .
         ex:Ask a sh:PropertyShape ; sh:targetNode ex:a ; sh:path ex:p ; ex:checked true ."
    );
    [(select, true), (ask, false)]
}

/// Spec: a SHACL-SPARQL constraint whose query needs a regular expression past this engine's
/// size limit has no verdict, so the validation has no report: it ends with an error that names
/// the limit. A constraint within the limit gives its verdict.
#[test]
fn a_constraint_past_the_pattern_size_limit_ends_the_validation_with_no_report() {
    let outcome = |shape: &str| {
        let engine = engine("ex:a ex:p \"a\" .", shape);
        let snapshot = engine.snapshot();
        nrese_shacl::validate(
            &snapshot,
            &compiled(&snapshot),
            DEFAULT,
            &Resources::default(),
        )
    };
    for (shape, _) in pattern_constraints(PAST_THE_LIMIT) {
        let outcome = outcome(&shape);
        assert!(
            matches!(&outcome, Err(error) if error.to_string().contains("1 MiB")),
            "{shape}: {outcome:?}"
        );
    }
    for (shape, conforms) in pattern_constraints(WITHIN_THE_LIMIT) {
        let report = outcome(&shape).expect("a report");
        assert_eq!(report.conforms(), conforms, "{shape}");
        assert!(report.failures.is_empty(), "{:?}", report.failures);
    }
}

/// SHACL §1.5: a shapes graph with `sh:entailment E`, where the processor doesn't support E,
/// makes the processor signal a failure: the report is no verdict (SYN-56, B-1401). The data
/// conforms to the shape, so only the failure can make the report not conform.
#[test]
fn an_unsupported_entailment_is_a_failure() {
    let engine = engine(
        "ex:a ex:name \"A\" .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a ;
           sh:property [ sh:path ex:name ; sh:minCount 1 ] .
         ex:S sh:entailment <http://www.w3.org/ns/entailment/RDFS> .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert!(report.results.is_empty(), "{:?}", report.results);
    assert!(
        report
            .failures
            .iter()
            .any(|failure| failure.contains("http://www.w3.org/ns/entailment/RDFS")),
        "{:?}",
        report.failures
    );
    assert!(!report.conforms());
}

/// The same failure has no focus node, so a change's validation reports it whatever the
/// change reaches: here a change with no statement at all.
#[test]
fn an_unsupported_entailment_fails_a_change_that_reaches_nothing() {
    let engine = engine(
        "ex:a ex:name \"A\" .",
        "ex:S sh:entailment <http://www.w3.org/ns/entailment/RDFS> .",
    );
    let before = engine.snapshot();
    let shapes = compiled(&before);
    let after = engine.snapshot();
    let report = nrese_shacl::validate_changes(
        &before,
        &after,
        &shapes,
        DEFAULT,
        &[],
        &Resources::default(),
    )
    .expect("the change's validation");
    assert!(
        report
            .failures
            .iter()
            .any(|failure| failure.contains("http://www.w3.org/ns/entailment/RDFS")),
        "{:?}",
        report.failures
    );
}

/// Whether anything applies (the vacuous-pass flag) follows what can fail (SYN-56, B-1406): a
/// node that fails a shape had something applicable. `sh:not` of a shape without constraints
/// always fails (the empty shape conforms); `sh:or ()` and `sh:xone ( [] [] )` always fail;
/// `sh:or ( [] )` and `sh:xone ( [] )` never do. Focus ex:a has no statements; ex:N needs
/// class ex:C, so ex:a fails it. Each row also checks validation agrees with its expectation.
#[test]
fn applicability_follows_what_can_fail() {
    for (row, constraint, expected) in [
        ("sh:not []", "sh:not [ ]", true),
        ("sh:or ()", "sh:or ( )", true),
        ("sh:xone ( [] [] )", "sh:xone ( [ ] [ ] )", true),
        ("guard: sh:or ( [] )", "sh:or ( [ ] )", false),
        ("guard: sh:xone ( [] )", "sh:xone ( [ ] )", false),
        ("guard: sh:or ( N N )", "sh:or ( ex:N ex:N )", true),
    ] {
        let engine = engine(
            "ex:b ex:p ex:c .",
            &format!(
                "ex:S a sh:NodeShape ; sh:targetNode ex:a ; {constraint} . ex:N sh:class ex:C ."
            ),
        );
        let snapshot = engine.snapshot();
        let shapes = compiled(&snapshot);
        let failed = !validate(&snapshot, &shapes, DEFAULT).conforms();
        assert_eq!(failed, expected, "{row}: validation");
        assert_eq!(
            nrese_shacl::applicable(&snapshot, &shapes, DEFAULT),
            expected,
            "{row}: applicable"
        );
    }
}

/// Whether a shape can fail doesn't depend on which shape is looked at
/// first. ex:B targets ex:a and needs it to conform to ex:A; ex:A needs ex:B back and has
/// `sh:in ()`, which every node fails. So ex:a fails ex:A and ex:B: validation fails, and
/// something applied. ex:A targets an absent class, so it is a root without focus nodes.
/// Roots are visited in term id order: the two declaration orders intern ex:A or ex:B first.
#[test]
fn applicability_of_recursive_shapes_does_not_depend_on_their_order() {
    let a = "ex:A a sh:NodeShape ; sh:targetClass ex:Absent ; sh:node ex:B ; sh:in ( ) .";
    let b = "ex:B a sh:NodeShape ; sh:targetNode ex:a ; sh:node ex:A .";
    for (row, shapes) in [
        ("ex:A first", format!("{a}\n{b}")),
        ("ex:B first", format!("{b}\n{a}")),
    ] {
        let engine = engine("ex:b ex:p ex:c .", &shapes);
        let snapshot = engine.snapshot();
        let shapes = compiled(&snapshot);
        assert!(
            !validate(&snapshot, &shapes, DEFAULT).conforms(),
            "{row}: validation"
        );
        assert!(
            nrese_shacl::applicable(&snapshot, &shapes, DEFAULT),
            "{row}: applicable"
        );
    }
}

/// 1000 distinct `sh:entailment` values, each a failure charged at 192 bytes: 192,000 bytes of
/// diagnostics, past a 64 KiB envelope.
fn many_entailments() -> String {
    (0..1000)
        .map(|i| format!("ex:S sh:entailment <http://example.com/entailment/regime-{i:04}> .\n"))
        .collect()
}

/// A shapes change in one transaction on `store`: the state before, its shapes, the state
/// after `removed` left the shapes graph, and that state's shapes.
fn shapes_removed(store: &Engine, removed: &str) -> (Snapshot, Shapes, Snapshot, Shapes) {
    let before = store.snapshot();
    let shapes_before = compiled(&before);
    let selection = shapes_selection(&before);
    let mut tx = store.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle)
        .for_slice(format!("{PREFIXES}{removed}").as_bytes())
    {
        let quad = quad.expect("turtle");
        tx.remove(QuadRef::new(
            &quad.subject,
            &quad.predicate,
            &quad.object,
            GraphNameRef::from(NamedNodeRef::new_unchecked(SHAPES_GRAPH)),
        ));
    }
    let after = tx.pending_snapshot();
    let shapes_after = compile(&after, selection).expect("shapes");
    (before, shapes_before, after, shapes_after)
}

/// Spec: shapes that don't compile beside others leave nothing charged for the validation after
/// them, whether they are ill-formed or one of their patterns has no room.
#[test]
fn shapes_that_do_not_compile_beside_others_leave_nothing_charged() {
    let store = engine(
        "ex:a ex:p ex:b .",
        "ex:S sh:targetNode ex:a ; sh:pattern \"^a\" .",
    );
    let view = store.snapshot();
    let many: Vec<String> = (0..20).map(|i| format!("\"^b{i}\"")).collect();
    let many = format!("ex:S sh:targetNode ex:a ; sh:pattern {}", many.join(", "));
    for (old, for_memory) in [
        (format!("{many} ; sh:nodeKind ex:Thing ."), false),
        (format!("{many}, \"{}\" .", "b".repeat(20 << 10)), true),
    ] {
        let resources = Resources {
            memory: nrese_exec::Envelope::new(Some(16 << 20), None),
            ..Resources::default()
        };
        let shapes = nrese_shacl::compile_within(&view, shapes_selection(&view), &resources);
        let shapes = shapes.expect("has room").expect("shapes");
        let charged = resources.memory.used();
        let store = engine("ex:a ex:p ex:b .", &old);
        let old = store.snapshot();
        let selection = shapes_selection(&old);
        let refused = match nrese_shacl::compile_change_shapes_beside(&old, selection, &shapes) {
            Err(QueryEvaluationError::MemoryLimit(_)) => Some(true),
            Ok(Err(_)) => Some(false),
            _ => None,
        };
        assert_eq!(refused, Some(for_memory));
        assert_eq!(resources.memory.used(), charged, "{for_memory}");
    }
}

fn small_envelope() -> Resources {
    Resources {
        memory: nrese_exec::Envelope::new(Some(64 * 1024), None),
        ..Resources::default()
    }
}

/// The state before a shapes change is validated only to tell which of
/// the state after's results are new; its failures are no part of the outcome. Removing a
/// shapes graph that asks for 1000 entailment regimes (diagnostics past a 64 KiB envelope)
/// leaves nothing to validate: the change is accepted with an empty report.
#[test]
fn removing_shapes_with_many_entailments_is_not_refused_for_their_diagnostics() {
    let shapes = many_entailments();
    let store = engine("ex:a ex:p ex:b .", &shapes);
    let (before, shapes_before, after, shapes_after) = shapes_removed(&store, &shapes);
    let outcome = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        DEFAULT,
        &small_envelope(),
    )
    .map(|report| (report.results.len(), report.failures.len()));
    assert!(matches!(outcome, Ok((0, 0))), "{outcome:?}");
}

/// As above, but the state after keeps a shape whose result (ex:a has no
/// ex:name) the state before had too, so the state before is validated; its 1000 entailment
/// failures are still no part of the outcome, nor charged: nothing is introduced.
#[test]
fn a_shapes_change_compares_results_without_the_state_before_s_diagnostics() {
    let entailments = many_entailments();
    let store = engine(
        "ex:a ex:p ex:b .",
        &format!(
            "ex:S a sh:NodeShape ; sh:targetNode ex:a ;
               sh:property [ sh:path ex:name ; sh:minCount 1 ] .
             {entailments}"
        ),
    );
    let (before, shapes_before, after, shapes_after) = shapes_removed(&store, &entailments);
    let outcome = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        DEFAULT,
        &small_envelope(),
    )
    .map(|report| (report.results.len(), report.failures.len()));
    assert!(matches!(outcome, Ok((0, 0))), "{outcome:?}");
}

/// SHACL over a private transaction (`Engine::speculative_over`), as a payload's shapes and a
/// session's validation run once speculative work is private (dictionary lifecycle V2):
/// SPARQL constraints with a nested `NOT EXISTS` are evaluated once per focus node
/// on one private view, in parallel (`validate` needs `Sync`). One projects the stored
/// value; the other a computed one, which the report takes as computed (SHACL §5.3.2, SYN-56
/// Part B) without interning it.
///
/// - Input: committed shapes with both constraints on `ex:C`; a private transaction
///   asserting 20 members of `ex:C`, each with a value only the transaction has.
/// - Expected: 40 results: `ex:Stored`'s 20 name each member's own private value (decoded
///   in the transaction's vocabulary), `ex:Computed`'s 20 each value with " computed"
///   appended. A second validation leaves the transaction's charge where the first left it;
///   the dictionary holds as many terms as before, and none of the private or computed
///   values.
#[test]
fn sparql_constraints_validate_a_private_transaction() {
    let store = engine(
        "",
        r#"ex:Stored sh:targetClass ex:C ; sh:sparql [ sh:select
            "SELECT $this ?value WHERE { $this <http://example.com/q> ?value FILTER NOT EXISTS { ?value <http://example.com/ok> true } }" ] .
        ex:Computed sh:targetClass ex:C ; sh:sparql [ sh:select
            "SELECT $this (CONCAT(STR(?v), ' computed') AS ?value) WHERE { $this <http://example.com/q> ?v FILTER NOT EXISTS { ?v <http://example.com/ok> true } }" ] ."#,
    );
    let snapshot = store.snapshot();
    let terms = store.stats().dictionary.terms;
    let budget = std::sync::Arc::new(nrese_exec::Budget::unlimited());
    let mut tx = store
        .speculative_over(&snapshot, std::sync::Arc::clone(&budget))
        .expect("private");
    let members: String = (0..20)
        .map(|n| format!("ex:n{n} a ex:C ; ex:q \"private {n}\" .\n"))
        .collect();
    for quad in RdfParser::from_format(RdfFormat::Turtle)
        .for_slice(format!("{PREFIXES}{members}").as_bytes())
    {
        let quad = quad.expect("turtle");
        tx.try_insert(QuadRef::new(
            &quad.subject,
            &quad.predicate,
            &quad.object,
            GraphNameRef::DefaultGraph,
        ))
        .expect("room");
    }
    let reads = std::sync::Arc::new(nrese_exec::Budget::unlimited());
    let view = tx
        .pending_snapshot_within(&reads)
        .expect("pending snapshot");
    let shapes = compile(&view, shapes_selection(&snapshot)).expect("shapes");
    let report = validate(&view, &shapes, DEFAULT);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let values = |shape: &str| -> Vec<Option<String>> {
        let mut values: Vec<Option<String>> = report
            .results
            .iter()
            .filter(|result| result.source_shape.to_string() == ex(shape))
            .map(|result| result.value.as_ref().map(ToString::to_string))
            .collect();
        values.sort();
        values
    };
    let expected = |suffix: &str| -> Vec<Option<String>> {
        let mut values: Vec<Option<String>> = (0..20)
            .map(|n| Some(format!("\"private {n}{suffix}\"")))
            .collect();
        values.sort();
        values
    };
    assert_eq!(values("Stored"), expected(""));
    assert_eq!(values("Computed"), expected(" computed"));
    drop(report);
    let settled = budget.used();
    assert_eq!(validate(&view, &shapes, DEFAULT).results.len(), 40);
    assert_eq!(
        budget.used(),
        settled,
        "no charge left behind per validation"
    );
    drop(tx);
    assert_eq!(
        store.stats().dictionary.terms,
        terms,
        "no term entered the dictionary"
    );
    for value in ["private 3", "private 3 computed"] {
        let value = nrese_rdf::Literal::new_simple_literal(value);
        assert_eq!(store.snapshot().lookup(TermRef::from(&value)), None);
    }
}

/// SHACL §5.3.2: a SELECT constraint's result has `sh:value` the solution's `?value` and
/// `sh:resultPath` its `?path` if that is an IRI, whatever the query computed them from: a
/// term no statement uses is still the result's term (SYN-56, B-1402).
#[test]
fn a_constraint_reports_the_terms_its_query_computed() {
    let select = |projection: &str| {
        format!(
            "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''
               SELECT $this {projection} WHERE {{ $this <http://example.com/p> ?x }}''' ] ."
        )
    };
    // The value: a literal no statement holds.
    let computed_value = engine(
        "ex:a ex:p ex:b .",
        &select("(CONCAT(\"new\", \"value\") AS ?value)"),
    );
    let snapshot = computed_value.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let values: Vec<_> = report.results.iter().map(|r| r.value.clone()).collect();
    assert_eq!(
        values,
        [Some(
            nrese_rdf::Literal::new_simple_literal("newvalue").into()
        )],
        "computed value"
    );
    // The path: an IRI no statement uses.
    let computed_path = engine(
        "ex:a ex:p ex:b .",
        &select("(IRI(\"http://example.com/computed\") AS ?path)"),
    );
    let snapshot = computed_path.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let paths: Vec<_> = report.results.iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        paths,
        [Some(PropertyPath::Predicate(NamedNode::new_unchecked(
            "http://example.com/computed"
        )))],
        "computed path"
    );
}

/// The change of one transaction on `store`: `insert` (N-Triples-like turtle) into `graph`
/// (`None`: the default graph); the state before, the change and the state after.
fn inserting(
    store: &Engine,
    insert: &str,
    graph: Option<&str>,
) -> (Snapshot, Vec<nrese_engine::EncodedQuad>, Snapshot) {
    let before = store.snapshot();
    let graph = graph.map(NamedNodeRef::new_unchecked);
    let mut tx = store.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle)
        .for_slice(format!("{PREFIXES}{insert}").as_bytes())
    {
        let quad = quad.expect("turtle");
        tx.insert(QuadRef::new(
            &quad.subject,
            &quad.predicate,
            &quad.object,
            graph.map_or(GraphNameRef::DefaultGraph, GraphNameRef::from),
        ));
    }
    let changed: Vec<_> = tx.inserted().collect();
    let after = tx.pending_snapshot();
    (before, changed, after)
}

/// A term a query computed is compared as the RDF term it is, whether or
/// not the dictionary held it: a change that stores the very term (as an unrelated statement's
/// predicate or object) leaves the result as it was, so nothing is introduced, on both routes:
/// a data change (`validate_changes`) and a change of the shapes graph
/// (`validate_shapes_change`).
#[test]
fn a_computed_term_the_change_stores_is_the_same_result() {
    let rows = [
        (
            "path",
            "(IRI(CONCAT(\"urn:computed-\", \"path\")) AS ?path)",
            "ex:z <urn:computed-path> ex:w .",
        ),
        (
            "value",
            "(CONCAT(\"computed-\", \"value\") AS ?value)",
            "ex:z ex:q \"computed-value\" .",
        ),
    ];
    for (row, projection, stored) in rows {
        let shapes = format!(
            "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''
               SELECT $this {projection} WHERE {{ }}''' ] ."
        );
        // A data change.
        let store = engine("ex:b ex:p ex:c .", &shapes);
        let (before, changed, after) = inserting(&store, stored, None);
        let compiled_before = compiled(&before);
        let introduced = nrese_shacl::validate_changes(
            &before,
            &after,
            &compiled_before,
            DEFAULT,
            &changed,
            &Resources::default(),
        )
        .expect("nothing stops it");
        assert!(
            introduced.results.is_empty(),
            "{row}, data change: {:?}",
            introduced.results
        );
        // A change of the shapes graph that stores the term.
        let store = engine("ex:b ex:p ex:c .", &shapes);
        let (before, _, after) = inserting(&store, stored, Some(SHAPES_GRAPH));
        let shapes_before = compiled(&before);
        let shapes_after = compile(&after, shapes_selection(&before)).expect("shapes");
        let introduced = nrese_shacl::validate_shapes_change(
            &before,
            Some(&shapes_before),
            &after,
            &shapes_after,
            DEFAULT,
            &Resources::default(),
        )
        .expect("nothing stops it");
        assert!(
            introduced.results.is_empty(),
            "{row}, shapes change: {:?}",
            introduced.results
        );
    }
}

/// A path is compared as the IRI it is, whether a query computed it
/// or the shape names it. Before: property shape ex:S has path ex:p, and its constraint ex:Q
/// computes `<urn:x>` (no statement uses it) as `?path`. The change gives ex:S the path
/// `<urn:x>` and ex:Q a query that names no path, so the result's path is the shape's: the
/// same IRI, the same result, nothing introduced.
#[test]
fn a_computed_path_that_becomes_the_shape_s_path_is_the_same_result() {
    let shapes = "ex:S a sh:PropertyShape ; sh:targetNode ex:a ; sh:path ex:p ; sh:sparql ex:Q .
        ex:Q sh:select '''SELECT $this (IRI(CONCAT(\"urn:\", \"x\")) AS ?path) WHERE { }''' .";
    let store = engine("ex:b ex:q ex:c .", shapes);
    let before = store.snapshot();
    let shapes_before = compiled(&before);
    let quads = |turtle: &str| -> Vec<nrese_rdf::Quad> {
        RdfParser::from_format(RdfFormat::Turtle)
            .for_slice(format!("{PREFIXES}{turtle}").as_bytes())
            .map(|quad| quad.expect("turtle"))
            .collect()
    };
    let graph = GraphNameRef::from(NamedNodeRef::new_unchecked(SHAPES_GRAPH));
    let mut tx = store.transaction();
    for quad in quads(
        "ex:S sh:path ex:p .
         ex:Q sh:select '''SELECT $this (IRI(CONCAT(\"urn:\", \"x\")) AS ?path) WHERE { }''' .",
    ) {
        tx.remove(QuadRef::new(
            &quad.subject,
            &quad.predicate,
            &quad.object,
            graph,
        ));
    }
    for quad in quads("ex:S sh:path <urn:x> . ex:Q sh:select '''SELECT $this WHERE { }''' .") {
        tx.insert(QuadRef::new(
            &quad.subject,
            &quad.predicate,
            &quad.object,
            graph,
        ));
    }
    let after = tx.pending_snapshot();
    let shapes_after = compile(&after, shapes_selection(&before)).expect("shapes");
    let later = validate(&after, &shapes_after, DEFAULT);
    let paths: Vec<_> = later.results.iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        paths,
        [Some(PropertyPath::Predicate(NamedNode::new_unchecked(
            "urn:x"
        )))],
        "the state after's result has the shape's path"
    );
    let introduced = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        DEFAULT,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "the same path, the same result: {:?}",
        introduced.results
    );
}

/// A stored triple term holding a blank node is the same value
/// whether the query binds it or the focus node stands for it. ex:S targets the objects of
/// ex:p, the stored `<<( _:b ex:q ex:o )>>`; while a flag holds, its query binds `?value` to
/// that same triple (read from the data: a triple-term `$this` isn't substituted into the
/// query, so `BIND($this …)` inside the OPTIONAL wouldn't see it), and else binds nothing,
/// so the value is the focus node either way. Deleting the flag changes no result: nothing
/// is introduced.
#[test]
fn a_stored_triple_term_is_the_same_value_bound_or_not() {
    let shapes = "ex:S a sh:NodeShape ; sh:targetObjectsOf ex:p ; sh:sparql [ sh:select '''
        SELECT $this ?value WHERE {
          OPTIONAL { <urn:flag> <urn:on> <urn:yes> . ?x <http://example.com/p> ?value }
        }''' ] .";
    let store = engine(
        "ex:s ex:p <<( _:b ex:q ex:o )>> . <urn:flag> <urn:on> <urn:yes> .",
        shapes,
    );
    let before = store.snapshot();
    let compiled_before = compiled(&before);
    let mut tx = store.transaction();
    tx.remove(QuadRef::new(
        NamedNodeRef::new_unchecked("urn:flag"),
        NamedNodeRef::new_unchecked("urn:on"),
        NamedNodeRef::new_unchecked("urn:yes"),
        GraphNameRef::DefaultGraph,
    ));
    let changed: Vec<_> = tx.deleted().collect();
    assert_eq!(changed.len(), 1, "the flag is removed");
    let after = tx.pending_snapshot();
    // Both states have the one result, the triple term its value: bound, then the focus node.
    for (state, report) in [
        ("before", validate(&before, &compiled_before, DEFAULT)),
        ("after", validate(&after, &compiled_before, DEFAULT)),
    ] {
        assert!(report.failures.is_empty(), "{state}: {:?}", report.failures);
        let values: Vec<_> = report.results.iter().map(|r| r.value.clone()).collect();
        assert!(
            matches!(values.as_slice(), [Some(nrese_rdf::Term::Triple(_))]),
            "{state}: {values:?}"
        );
    }
    let introduced = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled_before,
        DEFAULT,
        &changed,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "the same value, the same result: {:?}",
        introduced.results
    );
}

/// Spec: SHACL Appendix A pre-binds a targetObjectsOf triple focus as $this; an inner
/// BIND copies it, preserving the blank subject's stored identity (D16-067).
#[test]
fn triple_focus_is_copied_by_inner_bind() {
    let store = engine(
        "ex:s ex:p <<( _:b ex:q ex:o )>> .",
        "ex:S a sh:NodeShape ; sh:targetObjectsOf ex:p ; sh:sparql [ sh:select '''
            SELECT $this ?value WHERE {
                BIND($this AS ?value) FILTER(BOUND(?value))
            }''' ] .",
    );
    let snapshot = store.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(report.results.len(), 1, "BIND exposes the triple focus");
    let result = &report.results[0];
    assert!(matches!(result.value, Some(nrese_rdf::Term::Triple(_))));
    assert_eq!(result.value.as_ref(), Some(&result.focus_node));
    assert!(report.failures.is_empty(), "{:?}", report.failures);
}

/// The same across a change of the shapes: a constraint component's property
/// validator, a SELECT reporting each value of the path, becomes an ASK that every value
/// fails. ex:s's one value, the stored `<<( _:b ex:q ex:o )>>`, is reported by both: the same
/// result, nothing introduced.
#[test]
fn a_stored_triple_term_is_the_same_value_from_select_or_ask() {
    let shapes = "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:on ] ;
          sh:propertyValidator ex:V .
        ex:V sh:select '''SELECT $this ?value WHERE { $this $PATH ?value }''' .
        ex:P a sh:PropertyShape ; sh:targetNode ex:s ; sh:path ex:p ; ex:on true .";
    let store = engine("ex:s ex:p <<( _:b ex:q ex:o )>> .", shapes);
    let before = store.snapshot();
    let shapes_before = compiled(&before);
    let graph = GraphNameRef::from(NamedNodeRef::new_unchecked(SHAPES_GRAPH));
    let validator = NamedNodeRef::new_unchecked("http://example.com/V");
    let mut tx = store.transaction();
    tx.remove(QuadRef::new(
        validator,
        NamedNodeRef::new_unchecked("http://www.w3.org/ns/shacl#select"),
        nrese_rdf::LiteralRef::new_simple_literal(
            "SELECT $this ?value WHERE { $this $PATH ?value }",
        ),
        graph,
    ));
    tx.insert(QuadRef::new(
        validator,
        NamedNodeRef::new_unchecked("http://www.w3.org/ns/shacl#ask"),
        nrese_rdf::LiteralRef::new_simple_literal("ASK { FILTER(false) }"),
        graph,
    ));
    let after = tx.pending_snapshot();
    let shapes_after = compile(&after, shapes_selection(&before)).expect("shapes");
    for (state, report) in [
        ("SELECT", validate(&before, &shapes_before, DEFAULT)),
        ("ASK", validate(&after, &shapes_after, DEFAULT)),
    ] {
        assert!(report.failures.is_empty(), "{state}: {:?}", report.failures);
        let values: Vec<_> = report.results.iter().map(|r| r.value.clone()).collect();
        assert!(
            matches!(values.as_slice(), [Some(nrese_rdf::Term::Triple(_))]),
            "{state}: {values:?}"
        );
    }
    let introduced = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        DEFAULT,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "the same value, the same result: {:?}",
        introduced.results
    );
}

pub(super) const FRESH_VALUE_SHAPES: &str =
    "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Check .
     ex:Check sh:select '''
        SELECT $this (BNODE() AS ?value) WHERE { $this <http://example.com/p> ?x }
     ''' .";

/// A blank node a constraint's query makes (`BNODE() AS ?value`) is the result's value
/// (SHACL §5.3.2), and the same result found again is the same result: a change elsewhere
/// introduces none, though the query makes a new blank node at each evaluation.
#[test]
fn a_blank_node_a_query_made_is_the_same_result_when_found_again() {
    let data = "ex:a ex:p ex:b .";
    let store = engine(data, FRESH_VALUE_SHAPES);
    let before = store.snapshot();
    let compiled = compiled(&before);
    let report = validate(&before, &compiled, DEFAULT);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let values: Vec<_> = report.results.iter().map(|r| r.value.clone()).collect();
    assert!(
        matches!(values.as_slice(), [Some(nrese_rdf::Term::BlankNode(_))]),
        "the blank node is the value: {values:?}"
    );
    let (before, changed, after) = inserting(&store, "ex:z ex:q ex:w .", None);
    let introduced = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled,
        DEFAULT,
        &changed,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "an unrelated change introduced {:?}",
        introduced.results
    );
}

/// One blank node a query made is one node, in every result that names
/// it. The subquery makes one blank node; joined with ex:a's two ex:p values it is the value
/// of two solutions, so two results with one `sh:value` node, in the report and in its RDF
/// graph. Validated again after an unrelated change, nothing is introduced.
#[test]
fn one_blank_node_of_a_query_is_one_node_of_the_report() {
    let shapes = "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''
        SELECT $this ?value WHERE {
          { SELECT $this (BNODE() AS ?value) WHERE { } }
          $this <http://example.com/p> ?x .
        }''' ] .";
    let store = engine("ex:a ex:p ex:x1 , ex:x2 .", shapes);
    let snapshot = store.snapshot();
    let compiled = compiled(&snapshot);
    let report = validate(&snapshot, &compiled, DEFAULT);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let values: Vec<_> = report.results.iter().map(|r| r.value.clone()).collect();
    assert!(
        matches!(
            values.as_slice(),
            [Some(nrese_rdf::Term::BlankNode(a)), Some(nrese_rdf::Term::BlankNode(b))] if a == b
        ),
        "two results, one blank node: {values:?}"
    );
    let value = NamedNode::new_unchecked("http://www.w3.org/ns/shacl#value");
    let nodes: std::collections::BTreeSet<_> = report
        .to_triples()
        .into_iter()
        .filter(|triple| triple.predicate == value)
        .map(|triple| triple.object)
        .collect();
    assert_eq!(nodes.len(), 1, "one sh:value node: {nodes:?}");
    let (before, changed, after) = inserting(&store, "ex:z ex:q ex:w .", None);
    let introduced = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled,
        DEFAULT,
        &changed,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "an unrelated change introduced {:?}",
        introduced.results
    );
}

/// A query's fresh blank nodes compare up to their names, result by
/// result:
/// - a result that is unchanged stays the same when another result of the same constraint
///   goes: removing ex:a's ex:p ex:x1 removes the "newvalue" result and introduces nothing;
/// - one blank node met twice in a value stays one: TRIPLE(?b, ex:p, ?b) has subject = object.
#[test]
fn fresh_blank_nodes_compare_up_to_their_names() {
    let shapes = "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''
        SELECT $this (IF(?x = <http://example.com/x1>, CONCAT(\"new\", \"value\"), BNODE()) AS ?value)
        WHERE { $this <http://example.com/p> ?x } ORDER BY ?x''' ] .";
    let store = engine("ex:a ex:p ex:x1 , ex:x2 .", shapes);
    let before = store.snapshot();
    let compiled_before = compiled(&before);
    let mut tx = store.transaction();
    tx.remove(QuadRef::new(
        NamedNodeRef::new_unchecked("http://example.com/a"),
        NamedNodeRef::new_unchecked("http://example.com/p"),
        NamedNodeRef::new_unchecked("http://example.com/x1"),
        GraphNameRef::DefaultGraph,
    ));
    let changed: Vec<_> = tx.deleted().collect();
    let after = tx.pending_snapshot();
    let introduced = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled_before,
        DEFAULT,
        &changed,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "removing a result introduced {:?}",
        introduced.results
    );

    let shapes = "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''
        SELECT $this (TRIPLE(?b, <http://example.com/p>, ?b) AS ?value)
        WHERE { $this <http://example.com/p> ?x BIND(BNODE() AS ?b) }''' ] .";
    let store = engine("ex:a ex:p ex:x1 .", shapes);
    let snapshot = store.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let same = report.results.iter().all(|result| match &result.value {
        Some(nrese_rdf::Term::Triple(triple)) => match (&triple.subject, &triple.object) {
            (nrese_rdf::NamedOrBlankNode::BlankNode(s), nrese_rdf::Term::BlankNode(o)) => s == o,
            _ => false,
        },
        _ => false,
    });
    assert!(
        same && report.results.len() == 1,
        "one blank node, subject and object: {:?}",
        report.results
    );
}

/// Fresh blank nodes compare up to their names, not beyond: a value whose triple names one
/// fresh node twice (`<<( _:x ex:p _:x )>>`) and one that names two (`<<( _:x ex:p _:y )>>`)
/// are different results. A change of the shapes from the first query to the second
/// introduces its result; the same query again (fresh names drawn anew) introduces nothing.
#[test]
fn fresh_blank_nodes_compare_by_where_they_stand() {
    let one = "TRIPLE(?b, <http://example.com/p>, ?b)";
    let two = "TRIPLE(?b, <http://example.com/p>, BNODE())";
    let select =
        |value: &str| format!("SELECT $this ({value} AS ?value) WHERE {{ BIND(BNODE() AS ?b) }}");
    let shapes = |value: &str| {
        format!(
            "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Q .
             ex:Q sh:select '''{}''' .",
            select(value)
        )
    };
    let graph = GraphNameRef::from(NamedNodeRef::new_unchecked(SHAPES_GRAPH));
    let query = NamedNodeRef::new_unchecked("http://example.com/Q");
    let sh_select = NamedNodeRef::new_unchecked("http://www.w3.org/ns/shacl#select");
    for (row, from, to, introduced) in [("one to two", one, two, 1), ("again", one, one, 0)] {
        let store = engine("ex:b ex:q ex:c .", &shapes(from));
        let before = store.snapshot();
        let shapes_before = compiled(&before);
        let mut tx = store.transaction();
        if from != to {
            let (old, new) = (select(from), select(to));
            tx.remove(QuadRef::new(
                query,
                sh_select,
                nrese_rdf::LiteralRef::new_simple_literal(&old),
                graph,
            ));
            tx.insert(QuadRef::new(
                query,
                sh_select,
                nrese_rdf::LiteralRef::new_simple_literal(&new),
                graph,
            ));
        } else {
            // A change of the shapes that leaves the constraint as it was.
            tx.insert(QuadRef::new(
                NamedNodeRef::new_unchecked("http://example.com/S"),
                NamedNodeRef::new_unchecked("http://www.w3.org/2000/01/rdf-schema#comment"),
                nrese_rdf::LiteralRef::new_simple_literal("annotated"),
                graph,
            ));
        }
        let after = tx.pending_snapshot();
        let shapes_after = compile(&after, shapes_selection(&before)).expect("shapes");
        let report = nrese_shacl::validate_shapes_change(
            &before,
            Some(&shapes_before),
            &after,
            &shapes_after,
            DEFAULT,
            &Resources::default(),
        )
        .expect("nothing stops it");
        assert!(report.failures.is_empty(), "{row}: {:?}", report.failures);
        assert_eq!(
            report.results.len(),
            introduced,
            "{row}: {:?}",
            report.results
        );
    }
}

/// A query's fresh blank nodes are told apart from the data's, whatever their labels:
/// with a stored blank node labelled `fresh0`, TRIPLE(fresh, ex:p, stored) and
/// TRIPLE(stored, ex:p, fresh) are different results; removing the first leaves the second
/// as it was, so the change introduces nothing.
#[test]
fn fresh_blank_nodes_are_told_apart_from_stored_ones() {
    let store = engine(
        "",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''
           SELECT $this ?value WHERE {
             { $this <http://example.com/r1> ?s BIND(1 AS ?k)
               BIND(TRIPLE(BNODE(), <http://example.com/p>, ?s) AS ?value) }
             UNION
             { $this <http://example.com/r2> ?s BIND(2 AS ?k)
               BIND(TRIPLE(?s, <http://example.com/p>, BNODE()) AS ?value) }
           } ORDER BY ?k''' ] .",
    );
    let stored = nrese_rdf::BlankNodeRef::new_unchecked("fresh0");
    let quad = |predicate: &'static str| {
        QuadRef::new(
            NamedNodeRef::new_unchecked("http://example.com/a"),
            NamedNodeRef::new_unchecked(predicate),
            stored,
            GraphNameRef::DefaultGraph,
        )
    };
    let mut tx = store.transaction();
    tx.insert(quad("http://example.com/r1"));
    tx.insert(quad("http://example.com/r2"));
    tx.commit().expect("commit");
    let before = store.snapshot();
    let compiled_before = compiled(&before);
    let mut tx = store.transaction();
    tx.remove(quad("http://example.com/r1"));
    let changed: Vec<_> = tx.deleted().collect();
    let after = tx.pending_snapshot();
    let introduced = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled_before,
        DEFAULT,
        &changed,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "removing a result introduced {:?}",
        introduced.results
    );
}

/// A change of the shapes introduces what the data newly violates, even where a result's
/// value is a stored blank node labelled as a fresh one the query made before:
/// the query reports a fresh blank node for ex:a, and any named graph holding
/// `ex:z ex:q ex:w` by its name. Read the fresh node's label L; then a graph named `_:L`
/// gets that statement. One result is introduced: its value is the stored `_:L`.
#[test]
fn a_stored_blank_node_labelled_as_a_fresh_one_is_still_introduced() {
    let shapes = "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''
        SELECT $this ?value WHERE {
          { $this <http://example.com/p> ?x BIND(BNODE() AS ?value) }
          UNION
          { GRAPH ?value { <http://example.com/z> <http://example.com/q> <http://example.com/w> } }
        }''' ] .";
    let store = engine("ex:a ex:p ex:b .", shapes);
    let before = store.snapshot();
    let shapes_before = compiled(&before);
    let any = Selection::of(GraphSelector::Any).excluding(id(&before, SHAPES_GRAPH));
    let found = validate(&before, &shapes_before, any);
    let label = match found.results.as_slice() {
        [result] => match &result.value {
            Some(nrese_rdf::Term::BlankNode(node)) => node.as_str().to_owned(),
            other => panic!("a fresh blank node is the value: {other:?}"),
        },
        other => panic!("one result: {other:?}"),
    };
    let mut tx = store.transaction();
    tx.insert(QuadRef::new(
        NamedNodeRef::new_unchecked("http://example.com/z"),
        NamedNodeRef::new_unchecked("http://example.com/q"),
        NamedNodeRef::new_unchecked("http://example.com/w"),
        GraphNameRef::BlankNode(nrese_rdf::BlankNodeRef::new_unchecked(&label)),
    ));
    let after = tx.pending_snapshot();
    let shapes_after = compiled(&after);
    let introduced = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        any,
        &Resources::default(),
    )
    .expect("nothing stops it");
    let values: Vec<_> = introduced.results.iter().map(|r| r.value.clone()).collect();
    assert_eq!(
        values,
        [Some(nrese_rdf::Term::BlankNode(
            nrese_rdf::BlankNode::new_unchecked(label)
        ))],
        "the stored blank node's result is introduced"
    );
}

/// The same, inside a computed triple term: the query reports
/// TRIPLE(fresh, ex:p, ex:o) for ex:a, and TRIPLE(g, ex:p, ex:o) for any named graph g holding
/// `ex:z ex:q ex:w`. Read the fresh subject's label L; a graph named `_:L` then gets that
/// statement. Neither triple is stored, so both values are computed; one result is introduced,
/// the one whose subject is the stored `_:L`.
#[test]
fn a_stored_blank_node_inside_a_computed_triple_is_still_introduced() {
    let shapes = "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''
        SELECT $this ?value WHERE {
          { $this <http://example.com/p> ?x
            BIND(TRIPLE(BNODE(), <http://example.com/p>, <http://example.com/o>) AS ?value) }
          UNION
          { GRAPH ?g { <http://example.com/z> <http://example.com/q> <http://example.com/w> }
            BIND(TRIPLE(?g, <http://example.com/p>, <http://example.com/o>) AS ?value) }
        }''' ] .";
    let store = engine("ex:a ex:p ex:b .", shapes);
    let before = store.snapshot();
    let shapes_before = compiled(&before);
    let any = Selection::of(GraphSelector::Any).excluding(id(&before, SHAPES_GRAPH));
    let found = validate(&before, &shapes_before, any);
    let label = match found.results.as_slice() {
        [result] => match &result.value {
            Some(nrese_rdf::Term::Triple(triple)) => match &triple.subject {
                nrese_rdf::NamedOrBlankNode::BlankNode(node) => node.as_str().to_owned(),
                other => panic!("a fresh subject: {other:?}"),
            },
            other => panic!("a triple is the value: {other:?}"),
        },
        other => panic!("one result: {other:?}"),
    };
    let mut tx = store.transaction();
    tx.insert(QuadRef::new(
        NamedNodeRef::new_unchecked("http://example.com/z"),
        NamedNodeRef::new_unchecked("http://example.com/q"),
        NamedNodeRef::new_unchecked("http://example.com/w"),
        GraphNameRef::BlankNode(nrese_rdf::BlankNodeRef::new_unchecked(&label)),
    ));
    let after = tx.pending_snapshot();
    let shapes_after = compiled(&after);
    let introduced = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        any,
        &Resources::default(),
    )
    .expect("nothing stops it");
    let subjects: Vec<String> = introduced
        .results
        .iter()
        .map(|result| match &result.value {
            Some(nrese_rdf::Term::Triple(triple)) => match &triple.subject {
                nrese_rdf::NamedOrBlankNode::BlankNode(node) => node.as_str().to_owned(),
                other => format!("{other:?}"),
            },
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(subjects, [label], "the stored subject's result");
}

/// A change of the shapes compares a result's severity: a property shape that
/// ex:a fails as a Warning, made a Violation, makes its result new, as a Violation.
#[test]
fn a_shapes_change_compares_severity() {
    let iri = NamedNodeRef::new_unchecked;
    let shapes_graph = GraphNameRef::NamedNode(iri(SHAPES_GRAPH));
    let severity = "http://www.w3.org/ns/shacl#severity";
    let violation = "http://www.w3.org/ns/shacl#Violation";
    let store = engine(
        "ex:b ex:q ex:c .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:property ex:P .
         ex:P a sh:PropertyShape ; sh:path ex:name ; sh:minCount 1 ; sh:severity sh:Warning .",
    );
    let before = store.snapshot();
    let shapes_before = compiled(&before);
    let any = Selection::of(GraphSelector::Any).excluding(id(&before, SHAPES_GRAPH));
    let mut tx = store.transaction();
    let p = iri("http://example.com/P");
    tx.remove(QuadRef::new(
        p,
        iri(severity),
        iri("http://www.w3.org/ns/shacl#Warning"),
        shapes_graph,
    ));
    tx.insert(QuadRef::new(p, iri(severity), iri(violation), shapes_graph));
    let after = tx.pending_snapshot();
    let shapes_after = compiled(&after);
    let introduced = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        any,
        &Resources::default(),
    )
    .expect("nothing stops it");
    let severities: Vec<&str> = introduced
        .results
        .iter()
        .map(|result| result.severity.as_str())
        .collect();
    assert_eq!(severities, [violation], "Warning made Violation");
}

/// A change of the shapes compares the messages in effect: an `sh:sparql`
/// constraint's message, the same as its shape's, removed leaves the result's messages as
/// they were, so nothing is new.
#[test]
fn a_shapes_change_compares_effective_messages() {
    let iri = NamedNodeRef::new_unchecked;
    let shapes_graph = GraphNameRef::NamedNode(iri(SHAPES_GRAPH));
    let store = engine(
        "ex:b ex:q ex:c .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:message \"m\" ; sh:sparql ex:Q .
         ex:Q sh:select '''SELECT $this WHERE { }''' ; sh:message \"m\" .",
    );
    let before = store.snapshot();
    let shapes_before = compiled(&before);
    let any = Selection::of(GraphSelector::Any).excluding(id(&before, SHAPES_GRAPH));
    let mut tx = store.transaction();
    tx.remove(QuadRef::new(
        iri("http://example.com/Q"),
        iri("http://www.w3.org/ns/shacl#message"),
        nrese_rdf::LiteralRef::new_simple_literal("m"),
        shapes_graph,
    ));
    let after = tx.pending_snapshot();
    let shapes_after = compiled(&after);
    let introduced = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        any,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "an override equal to the shape's messages, removed: {:?}",
        introduced.results
    );
}

/// Shapes: one property shape whose `subjects` subjects of ex:p each lack ex:required, with
/// `messages` distinct `sh:message` literals: `subjects` results, each naming every message.
fn many_messages(subjects: usize, messages: usize) -> (String, String) {
    let data: String = (0..subjects)
        .map(|i| format!("ex:s{i} ex:p ex:o .\n"))
        .collect();
    let messages: Vec<String> = (0..messages).map(|i| format!("\"m{i}\"")).collect();
    let shapes = format!(
        "ex:S a sh:PropertyShape ; sh:targetSubjectsOf ex:p ; sh:path ex:required ;
           sh:minCount 1 ; sh:message {} .",
        messages.join(" , ")
    );
    (data, shapes)
}

/// A change of the shapes compares results without copying what every
/// result of a shape shares. 512 results, each with its shape's 256 messages (decoded, about
/// 25 KB per result): an annotation added to the shape changes no result, and the comparison
/// fits a 2 MiB envelope that the raw results of both states fit, though the decoded results
/// (about 13 MB) would not.
#[test]
fn a_shapes_change_compares_results_without_copying_their_messages() {
    let (data, shapes) = many_messages(512, 256);
    let store = engine(&data, &shapes);
    let (before, _, after) = inserting(
        &store,
        "ex:S rdfs:comment \"annotated\" .",
        Some(SHAPES_GRAPH),
    );
    let shapes_before = compiled(&before);
    let shapes_after = compile(&after, shapes_selection(&before)).expect("shapes");
    let resources = Resources {
        memory: nrese_exec::Envelope::new(Some(2 << 20), None),
        ..Resources::default()
    };
    let outcome = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        DEFAULT,
        &resources,
    )
    .map(|report| (report.results.len(), report.failures.len()));
    assert!(matches!(outcome, Ok((0, 0))), "{outcome:?}");
}

/// Each result's focus node with its messages as N-Triples terms, sorted.
fn messages_by_focus(report: &ValidationReport) -> Vec<(String, Vec<String>)> {
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let mut found: Vec<(String, Vec<String>)> = report
        .results
        .iter()
        .map(|result| {
            let mut messages: Vec<String> =
                result.messages.iter().map(ToString::to_string).collect();
            messages.sort();
            (result.focus_node.to_string(), messages)
        })
        .collect();
    found.sort();
    found
}

/// SHACL 1.0 §5.3.2, `sh:resultMessage`: "The binding for the variable message", then "For
/// SPARQL-based constraints: The values of sh:message of the SPARQL-based constraint"; "The
/// rules are meant to be executed from top to bottom, so that the first bound value will be
/// used." A row that binds `?message` has that message and not the constraint's; a row of
/// the same query that leaves it unbound has the constraint's.
#[test]
fn a_message_the_query_binds_comes_before_the_constraint_s() {
    let engine = engine(
        "ex:a ex:p 1 ; ex:m \"from the row\" . ex:b ex:p 1 .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a , ex:b ; sh:sparql ex:Q .
         ex:Q sh:message \"declared\" ; sh:select '''SELECT $this ?message WHERE {
             $this <http://example.com/p> ?o . OPTIONAL { $this <http://example.com/m> ?message } }''' .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(
        messages_by_focus(&report),
        [
            (ex("a"), vec!["\"from the row\"".to_owned()]),
            (ex("b"), vec!["\"declared\"".to_owned()]),
        ]
    );
}

/// SHACL 1.0 §5.3.2, `sh:resultMessage` of a SPARQL-based constraint component: "The values
/// of sh:message of the validator", which "may include the names of any SELECT result
/// variables via {?varName} or {$varName}. If the constraint is based on a SPARQL-based
/// constraint component, then the component's parameter names can also be used. These
/// {?varName} and {$varName} blocks SHOULD be replaced with suitable string representations
/// of the values of said variables." A literal is represented by its lexical form (as the
/// SHACL test suite's `propertyValidator-select-001` expects). The validator's message comes
/// before the component's.
#[test]
fn a_select_validator_s_message_is_filled_from_the_solution_and_the_parameters() {
    let engine = engine(
        "ex:a ex:label \"Munich\" .",
        "ex:Lang a sh:ConstraintComponent ; sh:parameter [ sh:path ex:lang ] ;
           sh:message \"the component's message\" ;
           sh:propertyValidator [ a sh:SPARQLSelectValidator ;
             sh:message \"{?value} has no language {$lang}\" ;
             sh:select '''SELECT $this ?value WHERE {
                 $this $PATH ?value . FILTER (!langMatches(lang(?value), $lang)) }''' ] .
         ex:S a sh:NodeShape ; sh:targetNode ex:a ;
           sh:property [ sh:path ex:label ; ex:lang \"de\" ] .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(
        messages_by_focus(&report),
        [(ex("a"), vec!["\"Munich has no language de\"".to_owned()])]
    );
}

/// SHACL 1.0 §6.3: for an ASK-based validator, each value node the query answers false for
/// is "one solution consisting of the bindings ($this, focus node) and ($value, v)", and "The
/// production rules for the validation results are identical to those for SPARQL-based
/// constraints" (§5.3.2): the validator's message has `{$value}` and the parameters filled in.
#[test]
fn an_ask_validator_s_message_is_filled_from_the_value_and_the_parameters() {
    let engine = engine(
        "ex:a ex:label \"Munich\" .",
        "ex:Lang a sh:ConstraintComponent ; sh:parameter [ sh:path ex:lang ] ;
           sh:validator [ a sh:SPARQLAskValidator ;
             sh:message \"{$value} has no language {?lang}\" ;
             sh:ask '''ASK { FILTER (langMatches(lang($value), $lang)) }''' ] .
         ex:S a sh:NodeShape ; sh:targetNode ex:a ;
           sh:property [ sh:path ex:label ; ex:lang \"de\" ] .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(
        messages_by_focus(&report),
        [(ex("a"), vec!["\"Munich has no language de\"".to_owned()])]
    );
}

/// SHACL 1.0 §2.1.5: the values of `sh:message` are "xsd:string literals or literals with a
/// language tag", and §3.6.2.7: `sh:resultMessage` "may have multiple values" with no two of
/// one language tag. A message keeps its language tag: one the query binds, and each of a
/// constraint's messages in several languages, each filled in (§5.3.2).
#[test]
fn a_message_keeps_its_language_tag() {
    let engine = engine(
        "ex:a ex:p 1 ; ex:m \"aus der Zeile\"@de . ex:b ex:p 2 .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a , ex:b ; sh:sparql ex:Q .
         ex:Q sh:message \"{?o} ist falsch\"@de , \"{?o} is wrong\"@en ;
           sh:select '''SELECT $this ?o ?message WHERE {
             $this <http://example.com/p> ?o . OPTIONAL { $this <http://example.com/m> ?message } }''' .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(
        messages_by_focus(&report),
        [
            (ex("a"), vec!["\"aus der Zeile\"@de".to_owned()]),
            (
                ex("b"),
                vec![
                    "\"2 is wrong\"@en".to_owned(),
                    "\"2 ist falsch\"@de".to_owned()
                ]
            ),
        ]
    );
}

/// SHACL 1.0 §5.3.2 gives `sh:resultMessage` only from `?message` and the `sh:message`s of
/// the constraint, validator or component; §3.6.2.7 says results "may" have messages. Where
/// none of those exists (and the shape has no `sh:message`, §2.1.5), the result has no
/// message: none is made up.
#[test]
fn a_constraint_without_messages_reports_none() {
    let engine = engine(
        "ex:a ex:label \"Munich\" .",
        "ex:Lang a sh:ConstraintComponent ; sh:parameter [ sh:path ex:lang ] ;
           sh:validator [ a sh:SPARQLAskValidator ;
             sh:ask '''ASK { FILTER (langMatches(lang($value), $lang)) }''' ] .
         ex:S a sh:NodeShape ; sh:targetNode ex:a ;
           sh:property [ sh:path ex:label ; ex:lang \"de\" ] ;
           sh:sparql [ sh:select '''SELECT $this ?o WHERE { $this <http://example.com/label> ?o }''' ] .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(
        messages_by_focus(&report),
        [(ex("a"), vec![]), (ex("a"), vec![])]
    );
}

/// SHACL 1.0 §2.1.5 copies a shape's `sh:message`s into its results, and notes that "in
/// SHACL-SPARQL, SPARQL-based constraints and SPARQL-based constraint components provide
/// additional means to declare such messages"; §5.3.2 gives a SPARQL-based constraint's
/// result "The values of sh:message of the SPARQL-based constraint". A result of a
/// constraint with its own message has that message, filled in, and not the shape's.
#[test]
fn a_constraint_s_filled_message_comes_before_the_shape_s() {
    let engine = engine(
        "ex:a ex:p 1 .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:message \"the shape's\" ; sh:sparql ex:Q .
         ex:Q sh:message \"{?o} is wrong\" ;
           sh:select '''SELECT $this ?o WHERE { $this <http://example.com/p> ?o }''' .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(
        messages_by_focus(&report),
        [(ex("a"), vec!["\"1 is wrong\"".to_owned()])]
    );
}

/// SHACL 1.0 §5.3.2: message blocks name "SELECT result variables via {?varName} or
/// {$varName}", and a variable's name is any SPARQL 1.1 `VARNAME`, which may hold `·`
/// (U+00B7) and letters beyond ASCII. Such a block is filled in as any other.
#[test]
fn a_block_naming_any_sparql_variable_is_filled() {
    let engine = engine(
        "ex:a ex:p 1 .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Q .
         ex:Q sh:message \"{?wert·größe} is wrong\" ;
           sh:select '''SELECT $this ?wert·größe WHERE { $this <http://example.com/p> ?wert·größe }''' .",
    );
    let snapshot = engine.snapshot();
    let report = validate(&snapshot, &compiled(&snapshot), DEFAULT);
    assert_eq!(
        messages_by_focus(&report),
        [(ex("a"), vec!["\"1 is wrong\"".to_owned()])]
    );
}

/// A change that leaves a result's messages in effect as they were introduces nothing: the
/// messages are the same whether the shape gives them (§2.1.5) or the query binds the same
/// literal as `?message` (§5.3.2). Before the change ex:a has no ex:m, so the result has the
/// shape's message "same"; the change binds `?message` to "same".
#[test]
fn a_change_that_keeps_the_messages_in_effect_introduces_nothing() {
    let store = engine(
        "ex:a ex:p 1 .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:message \"same\" ;
           sh:sparql [ sh:select '''SELECT $this ?message WHERE {
             $this <http://example.com/p> ?o . OPTIONAL { $this <http://example.com/m> ?message } }''' ] .",
    );
    let (before, changed, after) = inserting(&store, "ex:a ex:m \"same\" .", None);
    let introduced = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled(&before),
        DEFAULT,
        &changed,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "the same message, bound: {:?}",
        introduced.results
    );
}

/// The change of one transaction on `store` in `graph` (`None`: the default graph): `remove`
/// then `insert` (turtle); the state before, the quads changed and the state after.
fn changing(
    store: &Engine,
    remove: &str,
    insert: &str,
    graph: Option<&str>,
) -> (Snapshot, Vec<nrese_engine::EncodedQuad>, Snapshot) {
    let before = store.snapshot();
    let graph = graph
        .map(NamedNodeRef::new_unchecked)
        .map_or(GraphNameRef::DefaultGraph, GraphNameRef::from);
    let quads = |turtle: &str| -> Vec<nrese_rdf::Quad> {
        RdfParser::from_format(RdfFormat::Turtle)
            .for_slice(format!("{PREFIXES}{turtle}").as_bytes())
            .map(|quad| quad.expect("turtle"))
            .collect()
    };
    let mut tx = store.transaction();
    for quad in quads(remove) {
        tx.remove(QuadRef::new(
            &quad.subject,
            &quad.predicate,
            &quad.object,
            graph,
        ));
    }
    for quad in quads(insert) {
        tx.insert(QuadRef::new(
            &quad.subject,
            &quad.predicate,
            &quad.object,
            graph,
        ));
    }
    let changed: Vec<_> = tx.inserted().chain(tx.deleted()).collect();
    let after = tx.pending_snapshot();
    (before, changed, after)
}

/// A result's messages are a set (SHACL 1.0 §3.6.2.7: `sh:resultMessage` "may have multiple
/// values"): a data change that swaps the values two message templates name leaves the same
/// messages, "1" and "2", on the same result, so nothing is introduced.
#[test]
fn a_data_change_that_swaps_two_filled_messages_introduces_nothing() {
    let store = engine(
        "ex:a ex:x \"1\" ; ex:y \"2\" .",
        "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Q .
         ex:Q sh:message \"{?x}\" , \"{?y}\" ;
           sh:select '''SELECT $this ?x ?y WHERE {
             $this <http://example.com/x> ?x . $this <http://example.com/y> ?y }''' .",
    );
    let (before, changed, after) = changing(
        &store,
        "ex:a ex:x \"1\" ; ex:y \"2\" .",
        "ex:a ex:x \"2\" ; ex:y \"1\" .",
        None,
    );
    let introduced = nrese_shacl::validate_changes(
        &before,
        &after,
        &compiled(&before),
        DEFAULT,
        &changed,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "the same messages, swapped: {:?}",
        introduced.results
    );
}

/// As for a data change, a change of the shapes that swaps the values two message templates
/// name leaves the same messages on the same result: nothing is introduced.
#[test]
fn a_shapes_change_that_swaps_two_filled_messages_introduces_nothing() {
    let select = |x: &str, y: &str| {
        format!(
            "ex:Q sh:select '''SELECT $this ?x ?y WHERE {{
               $this <http://example.com/p> ?o . BIND (\"{x}\" AS ?x) BIND (\"{y}\" AS ?y) }}''' ."
        )
    };
    let store = engine(
        "ex:a ex:p 1 .",
        &format!(
            "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Q .
             ex:Q sh:message \"{{?x}}\" , \"{{?y}}\" . {}",
            select("1", "2")
        ),
    );
    let (before, _, after) = changing(
        &store,
        &select("1", "2"),
        &select("2", "1"),
        Some(SHAPES_GRAPH),
    );
    let shapes_before = compiled(&before);
    let shapes_after = compile(&after, shapes_selection(&before)).expect("shapes");
    let introduced = nrese_shacl::validate_shapes_change(
        &before,
        Some(&shapes_before),
        &after,
        &shapes_after,
        DEFAULT,
        &Resources::default(),
    )
    .expect("nothing stops it");
    assert!(
        introduced.results.is_empty(),
        "the same messages, swapped: {:?}",
        introduced.results
    );
}

/// A query's result as deep as triple-term nesting may go ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`]),
/// holding a fresh blank node at its innermost level, is keyed for comparison level by level:
/// a change of the shapes that leaves the constraint as it was introduces nothing, on threads
/// of 2 MiB and of 1 MiB of stack.
#[test]
fn a_result_at_the_nesting_ceiling_is_keyed_on_a_small_stack() {
    for stack in [2 << 20, 1 << 20] {
        keyed_on_a_stack_of(stack);
    }
}

fn keyed_on_a_stack_of(stack: usize) {
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(|| {
            let mut binds = String::from(
                "BIND(TRIPLE(BNODE(), <http://example.com/p>, <http://example.com/o>) AS ?v1)",
            );
            for level in 2..=nrese_rdf::MAX_TRIPLE_TERM_DEPTH {
                binds += &format!(
                    " BIND(TRIPLE(<http://example.com/s>, <http://example.com/p>, ?v{}) AS ?v{level})",
                    level - 1
                );
            }
            let select = format!(
                "SELECT $this (?v{} AS ?value) WHERE {{ {binds} }}",
                nrese_rdf::MAX_TRIPLE_TERM_DEPTH
            );
            let shapes = format!(
                "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Q .
                 ex:Q sh:select '''{select}''' ."
            );
            let store = engine("ex:b ex:q ex:c .", &shapes);
            let before = store.snapshot();
            let shapes_before = compiled(&before);
            let mut tx = store.transaction();
            // A change of the shapes that leaves the constraint as it was.
            tx.insert(QuadRef::new(
                NamedNodeRef::new_unchecked("http://example.com/S"),
                NamedNodeRef::new_unchecked("http://www.w3.org/2000/01/rdf-schema#comment"),
                nrese_rdf::LiteralRef::new_simple_literal("annotated"),
                GraphNameRef::from(NamedNodeRef::new_unchecked(SHAPES_GRAPH)),
            ));
            let after = tx.pending_snapshot();
            let shapes_after = compile(&after, shapes_selection(&before)).expect("shapes");
            let report = nrese_shacl::validate_shapes_change(
                &before,
                Some(&shapes_before),
                &after,
                &shapes_after,
                DEFAULT,
                &Resources::default(),
            )
            .expect("nothing stops it");
            assert!(report.failures.is_empty(), "{:?}", report.failures);
            assert!(report.results.is_empty(), "{:?}", report.results);
        })
        .expect("a thread")
        .join()
        .unwrap_or_else(|_| panic!("the validation on {stack} bytes of stack ends"));
}

/// Spec: SHACL §4.4.3: the values of `sh:pattern` are valid patterns of SPARQL's REGEX, and
/// one that isn't makes the shape ill-formed. A valid pattern past this engine's size limit is
/// another matter: its shape is refused, and the error names the limit. One within it is
/// matched.
#[test]
fn a_pattern_is_called_invalid_only_where_it_is() {
    for (pattern, invalid, named) in [
        ("(", true, "isn't a valid regular expression"),
        (r"^\\w{1,30}$", false, "1 MiB"),
        (r"^(\\w{100}){100}$", false, "1 MiB"),
    ] {
        let shape = format!("ex:S sh:targetNode ex:a ; sh:pattern \"{pattern}\" .");
        let engine = engine("ex:a ex:p ex:b .", &shape);
        let snapshot = engine.snapshot();
        let errors = compile(&snapshot, shapes_selection(&snapshot)).expect_err(&shape);
        let [error] = &errors[..] else {
            panic!("one error: {errors:?}")
        };
        assert_eq!(
            error.message.contains("isn't a valid"),
            invalid,
            "{pattern}: {error}"
        );
        assert!(error.message.contains("sh:pattern"), "{pattern}: {error}");
        assert!(error.message.contains(named), "{pattern}: {error}");
    }
    let shape = "ex:S sh:targetObjectsOf ex:p ; sh:pattern \"^[A-Za-z0-9_]{1,255}$\" .";
    let engine = engine("ex:a ex:p \"word\" , \"two words\" .", shape);
    let snapshot = engine.snapshot();
    let shapes = compile(&snapshot, shapes_selection(&snapshot)).expect(shape);
    assert_eq!(validate(&snapshot, &shapes, DEFAULT).results.len(), 1);
}
