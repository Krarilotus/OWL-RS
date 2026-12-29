//! GeoSPARQL filter functions (native/geo.rs) against known answers.

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{QueryOptions, QueryResults, evaluate_query, explain_query};
use nrese_sparql_syntax::SparqlParser;

const PREFIXES: &str = "PREFIX geo: <http://www.opengis.net/ont/geosparql#> \
    PREFIX geof: <http://www.opengis.net/def/function/geosparql/> \
    PREFIX uom: <http://www.opengis.net/def/uom/OGC/1.0/> \
    PREFIX ex: <http://example.com/> ";

// Spec: a constructed GML geometry uses GML 3.2, including its namespace.
#[test]
fn d066_gml_uses_gml32_namespace() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let rows = select(
        &engine,
        r#"SELECT (geof:centroid('<gml:Point xmlns:gml="http://www.opengis.net/gml/3.2"><gml:pos>1 2</gml:pos></gml:Point>'^^geo:gmlLiteral) AS ?g) WHERE {}"#,
    );
    let Some(Term::Literal(gml)) = &rows[0][0] else {
        panic!("GML literal expected: {rows:?}")
    };
    assert!(
        gml.value()
            .contains("xmlns:gml=\"http://www.opengis.net/gml/3.2\""),
        "{gml}"
    );
}

fn engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let wkt = nrese_rdf::vocab::geosparql::WKT_LITERAL;
    let as_wkt = NamedNode::new_unchecked("http://www.opengis.net/ont/geosparql#asWKT");
    for (name, text) in [
        ("square", "POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))"),
        ("inner", "POLYGON((2 2, 4 2, 4 4, 2 4, 2 2))"),
        ("neighbour", "POLYGON((10 0, 20 0, 20 10, 10 10, 10 0))"),
        ("overlapping", "POLYGON((5 5, 15 5, 15 15, 5 15, 5 5))"),
        ("far", "POLYGON((50 50, 60 50, 60 60, 50 60, 50 50))"),
        ("centre", "POINT(5 5)"),
        ("corner", "POINT(0 0)"),
        ("road", "LINESTRING(-5 5, 15 5)"),
    ] {
        tx.insert(
            Quad::new(
                NamedNode::new_unchecked(format!("http://example.com/{name}")),
                as_wkt.clone(),
                Literal::new_typed_literal(text, wkt),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    engine
}

pub(super) fn select(engine: &Engine, query: &str) -> Vec<Vec<Option<Term>>> {
    let text = format!("{PREFIXES}{query}");
    let query = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    assert_eq!(
        explain_query(&snapshot, &query, &options).unwrap().executor,
        "native",
        "{text}"
    );
    let QueryResults::Solutions(solutions) = evaluate_query(&snapshot, &query, &options).unwrap()
    else {
        panic!("solutions")
    };
    let variables = solutions.variables().to_vec();
    solutions
        .map(|s| {
            let s = s.unwrap();
            variables.iter().map(|v| s.get(v).cloned()).collect()
        })
        .collect()
}

/// The features `relation(square-or-other, ?x)` holds for, by local name.
fn related(engine: &Engine, relation: &str, of: &str) -> Vec<String> {
    let rows = select(
        engine,
        &format!(
            "SELECT ?x WHERE {{ ex:{of} geo:asWKT ?a . ?x geo:asWKT ?b FILTER(?x != ex:{of} && geof:{relation}(?a, ?b)) }} ORDER BY ?x"
        ),
    );
    rows.into_iter()
        .map(|row| match &row[0] {
            Some(Term::NamedNode(n)) => n
                .as_str()
                .trim_start_matches("http://example.com/")
                .to_owned(),
            other => panic!("{other:?}"),
        })
        .collect()
}

fn number(engine: &Engine, expression: &str) -> Option<f64> {
    let rows = select(
        engine,
        &format!("SELECT ?v WHERE {{ BIND({expression} AS ?v) }}"),
    );
    rows[0][0].as_ref().map(|term| match term {
        Term::Literal(l) => l.value().parse().unwrap(),
        other => panic!("{other:?}"),
    })
}

fn wkt(text: &str) -> String {
    format!("\"{text}\"^^geo:wktLiteral")
}

/// Of the square of one degree at the equator on WGS 84, in square metres (Karney's `Planimeter`).
const DEGREE: f64 = 12_308_778_361.469;

fn area(engine: &Engine, shape: &str) -> f64 {
    let area = number(engine, &format!("geof:area({shape}, uom:metre)"));
    area.unwrap_or_else(|| panic!("no area: {shape}"))
}

/// A polygon of one ring through `points`, as it is written and the other way round.
fn both_ways(points: &str) -> [String; 2] {
    let points: Vec<&str> = points.split(", ").collect();
    let turned: Vec<&str> = points.iter().rev().copied().collect();
    [points, turned].map(|p| wkt(&format!("POLYGON(({}, {}))", p.join(", "), p[0])))
}

/// Spec (OGC 22-047r1, `geof:area`: the area of a geometry): a polygon has one area, whichever way
/// its rings are written, each by itself, also in a multipolygon, in a collection and with latitude
/// first. Known areas: the square of one degree, which has a twin south of the equator, and sums and
/// differences of the two.
#[test]
fn an_area_does_not_depend_on_the_direction_of_a_ring() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    // A rectangle's ring, counter-clockwise and clockwise.
    let ring = |[x, y, right, top]: [i32; 4]| {
        [
            format!("({x} {y}, {right} {y}, {right} {top}, {x} {top}, {x} {y})"),
            format!("({x} {y}, {x} {top}, {right} {top}, {right} {y}, {x} {y})"),
        ]
    };
    let square = ring([0, 0, 1, 1]);
    let twin = ring([0, -1, 1, 0]);
    let large = area(
        &engine,
        &wkt(&format!("POLYGON({})", ring([-1, -1, 2, 2])[0])),
    );
    assert!((large / DEGREE - 9.0).abs() < 0.01, "{large}");
    let mut wrong = Vec::new();
    let mut check = |shape: String, expected: f64| {
        let found = area(&engine, &shape);
        if (found / expected - 1.0).abs() > 1e-9 {
            wrong.push(format!("{shape}: {found}, not {expected}"));
        }
    };
    for one in &square {
        check(wkt(&format!("POLYGON({one})")), DEGREE);
        let latitude_first = "<http://www.opengis.net/def/crs/EPSG/0/4326>";
        check(wkt(&format!("{latitude_first} POLYGON({one})")), DEGREE);
        check(
            format!("geof:envelope({})", wkt(&format!("POLYGON({one})"))),
            DEGREE,
        );
        for outer in &ring([-1, -1, 2, 2]) {
            check(wkt(&format!("POLYGON({outer}, {one})")), large - DEGREE);
        }
        for other in &twin {
            check(
                wkt(&format!("MULTIPOLYGON(({one}), ({other}))")),
                2.0 * DEGREE,
            );
            let nested = format!("GEOMETRYCOLLECTION(MULTIPOLYGON(({other})), POINT(5 5))");
            check(
                wkt(&format!("GEOMETRYCOLLECTION(POLYGON({one}), {nested})")),
                2.0 * DEGREE,
            );
        }
    }
    let disc = "geof:buffer(\"POINT(0 0)\"^^geo:wktLiteral, 1000, uom:metre)";
    let disc = area(&engine, disc) / (std::f64::consts::PI * 1e6);
    assert!((0.98..1.01).contains(&disc), "{disc}");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The areas of `shapes` that aren't the expected ones, to a millionth.
fn wrong_areas(shapes: impl IntoIterator<Item = (String, f64)>) -> Vec<String> {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let wrong = shapes.into_iter().filter_map(|(shape, expected)| {
        let found = area(&engine, &shape);
        ((found / expected - 1.0).abs() > 1e-6).then(|| format!("{shape}: {found}, not {expected}"))
    });
    wrong.collect()
}

/// Spec: the same for rings whose direction in the plane of longitude and latitude isn't theirs on
/// the globe, or that have none. That a side is a geodesic, which between two points of one latitude
/// bulges towards the pole, is our reading: the standard names no kind. The areas are those of
/// Karney's GeographicLib (its Python edition).
#[test]
fn an_area_is_the_one_a_ring_encloses_however_flat_or_crossed_it_is() {
    let shapes = [
        ("0 60, 50 61, 100 60", 2_460_066_232_591.0),
        ("0 50, 0.5 50.0002, 1 50", 3_497_905.0),
        (
            "0 50, 10 50, 10 50.05, 8 50.05, 6 50.05, 4 50.05, 2 50.05, 0 50.05",
            1_515_174_074.0,
        ),
        ("0 0, 0 1, 6 -2, 6 3", 147_883_406_657.0),
        ("1 0, 1 1, 0 1, 1 1, 2 1, 2 0", 12_308_778_361.0),
        ("170 0, 190 0, 190 1, 170 1", 248_716_173_206.0),
    ];
    let wrong = wrong_areas(
        shapes
            .into_iter()
            .flat_map(|(points, expected)| both_ways(points).map(|shape| (shape, expected))),
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Rings over more than 180 degrees of longitude, counter-clockwise on the globe, with the areas of
/// Karney's GeographicLib to their left: belts, crossed, round a pole, and with a side of more than
/// 180 degrees, which goes the short way round.
const WIDE: [(&str, f64); 10] = [
    (
        "-170 -10, 0 -10, 170 -10, 170 10, 0 10, -170 10",
        360_577_337_310_959.0,
    ),
    (
        "-170 -10, 0 -10, 170 -10, 170 60, 0 60, -170 60",
        418_959_527_337_240.0,
    ),
    (
        "-170 -80, 0 -80, 170 -80, 170 80, 0 80, -170 80",
        481_289_945_438_632.0,
    ),
    (
        "-100 0, -100 1, 0 0, 100 -2, 100 3, 0 0.5",
        4_212_319_235_858.0,
    ),
    (
        "-180 -90, 180 -90, 180 -70, 90 -70, 0 -70, -90 -70, -180 -70",
        10_175_187_229_322.0,
    ),
    ("0 89, 90 88, 180 89, -90 88", 49_908_258_340.0),
    ("170 0, -170 0, -170 1, 170 1", 248_716_173_206.0),
    ("350 0, 10 0, 10 1, 350 1", 248_716_173_206.0),
    ("130 -80, -130 -80, -130 80, 130 80", 140_448_661_900_197.0),
    ("-170 -80, 170 -80, 170 80, -170 80", 482_154_356_831_798.0),
];

/// Spec (OGC 06-103r4, 6.1.11: an exterior ring is counter-clockwise, an interior one clockwise): a
/// wide polygon written so has the area to the left of its outer ring, less its holes. Which side of
/// a ring counts on a globe is our reading.
#[test]
fn a_wide_polygon_written_counter_clockwise_has_its_area() {
    let one = |(points, expected)| (both_ways(points)[0].clone(), expected);
    let holes = [
        (
            "POLYGON((-170 -60, 0 -60, 170 -60, 170 60, 0 60, -170 60, -170 -60), \
             (0 0, 0 1, 1 1, 1 0, 0 0))",
            477_329_408_585_158.0,
        ),
        (
            "POLYGON((160 0, -160 0, -160 10, 160 10, 160 0), \
             (175 4, 175 6, -175 6, -175 4, 175 4))",
            4_857_306_472_255.0,
        ),
    ];
    let holes = holes.map(|(shape, expected)| (wkt(shape), expected));
    let wrong = wrong_areas(WIDE.into_iter().map(one).chain(holes));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: a polygon has one area, whichever way its rings are written, also over more than 180 degrees
/// of longitude. The strip along a parallel runs the other way on the globe than in the plane; the
/// ocean's island is written as its outer ring is.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_wide_polygon_has_its_area_whichever_way_it_is_written() {
    let strip = (
        "-100 50, 0 50, 100 50, 100 50.05, 60 50.05, 20 50.05, -20 50.05, -60 50.05, -100 50.05",
        9_749_217_911_850.0,
    );
    let shapes = WIDE.into_iter().chain([strip]);
    let rings =
        shapes.flat_map(|(points, expected)| both_ways(points).map(|shape| (shape, expected)));
    let ocean = "POLYGON((-170 -60, 0 -60, 170 -60, 170 60, 0 60, -170 60, -170 -60), \
         (0 0, 1 0, 1 1, 0 1, 0 0))";
    let wrong = wrong_areas(rings.chain([(wkt(ocean), 477_329_408_585_158.0)]));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: a box from -180 to 180 degrees is the zone between its two parallels, whose area on the
/// ellipsoid has a closed form. That such a side is the whole parallel, not nothing, is our reading.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_box_round_the_globe_has_the_area_of_its_zone() {
    let zones = [
        (-10, 10, 88_187_925_166_400.0),
        (0, 90, 255_032_810_862_044.0),
        (-60, 85, 474_670_616_009_070.0),
        (-90, 90, 510_065_621_724_088.0),
    ];
    let wrong = wrong_areas(zones.into_iter().flat_map(|(low, high, expected)| {
        both_ways(&format!("-180 {low}, 180 {low}, 180 {high}, -180 {high}"))
            .map(|shape| (shape, expected))
    }));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn relations_between_features() {
    let engine = engine();
    assert_eq!(
        related(&engine, "sfContains", "square"),
        ["centre", "inner"]
    );
    assert_eq!(related(&engine, "sfWithin", "inner"), ["square"]);
    assert_eq!(
        related(&engine, "sfTouches", "square"),
        ["corner", "neighbour"]
    );
    assert_eq!(related(&engine, "sfOverlaps", "square"), ["overlapping"]);
    assert_eq!(related(&engine, "sfCrosses", "square"), ["road"]);
    assert_eq!(related(&engine, "sfDisjoint", "square"), ["far"]);
    assert_eq!(
        related(&engine, "sfIntersects", "square"),
        [
            "centre",
            "corner",
            "inner",
            "neighbour",
            "overlapping",
            "road"
        ]
    );
    // Egenhofer and RCC8 names of the same relations.
    assert_eq!(related(&engine, "ehInside", "inner"), ["square"]);
    assert_eq!(
        related(&engine, "ehMeet", "square"),
        ["corner", "neighbour"]
    );
    assert_eq!(related(&engine, "rcc8ntpp", "inner"), ["square"]);
    assert_eq!(related(&engine, "rcc8ec", "square"), ["neighbour"]);
    assert_eq!(related(&engine, "rcc8po", "square"), ["overlapping"]);
    // DE-9IM.
    let rows = select(
        &engine,
        "SELECT ?x WHERE { ex:inner geo:asWKT ?a . ?x geo:asWKT ?b FILTER(geof:relate(?a, ?b, \"T*F**F***\")) } ORDER BY ?x",
    );
    assert_eq!(rows.len(), 2, "within itself and the square");
}

#[test]
fn measures_in_metres_and_degrees() {
    let engine = engine();
    // Berlin to Paris on the WGS84 ellipsoid: 879.7 km (877.5 km on a sphere).
    let berlin_paris = number(
        &engine,
        &format!(
            "geof:distance({}, {}, uom:metre)",
            wkt("POINT(13.405 52.52)"),
            wkt("POINT(2.3522 48.8566)")
        ),
    )
    .unwrap();
    assert!((berlin_paris - 879_699.0).abs() < 100.0, "{berlin_paris}");
    // The same, with EPSG:4326's latitude-first order.
    let swapped = number(
        &engine,
        &format!(
            "geof:distance({}, {}, uom:metre)",
            wkt("<http://www.opengis.net/def/crs/EPSG/0/4326> POINT(52.52 13.405)"),
            wkt("POINT(2.3522 48.8566)")
        ),
    )
    .unwrap();
    assert!((swapped - berlin_paris).abs() < 1.0);
    // Planar degrees; from a point to a polygon's nearest edge.
    let degrees = number(
        &engine,
        &format!(
            "geof:distance({}, {}, uom:degree)",
            wkt("POINT(0 0)"),
            wkt("POINT(3 4)")
        ),
    )
    .unwrap();
    assert!((degrees - 5.0).abs() < 1e-9);
    let to_polygon = number(
        &engine,
        &format!(
            "geof:distance({}, {}, uom:metre)",
            wkt("POINT(0 1)"),
            wkt("POLYGON((1 0, 2 0, 2 2, 1 2, 1 0))")
        ),
    )
    .unwrap();
    assert!((to_polygon - 111_300.0).abs() < 1_000.0, "{to_polygon}");
    // A 1° square at the equator: about 12,308 km².
    let area = number(
        &engine,
        &format!(
            "geof:area({}, uom:metre)",
            wkt("POLYGON((0 0, 1 0, 1 1, 0 1, 0 0))")
        ),
    )
    .unwrap();
    assert!((area / 1e6 - 12_308.0).abs() < 100.0, "{area}");
    // One degree of the equator: about 111.3 km.
    let length = number(
        &engine,
        &format!("geof:length({}, uom:metre)", wkt("LINESTRING(0 0, 1 0)")),
    )
    .unwrap();
    assert!((length - 111_319.5).abs() < 50.0, "{length}");
    // Different reference systems aren't compared.
    assert!(
        number(
            &engine,
            &format!(
                "geof:distance({}, {}, uom:metre)",
                wkt("<http://www.opengis.net/def/crs/EPSG/0/3857> POINT(0 0)"),
                wkt("POINT(1 1)")
            ),
        )
        .is_none()
    );
    // A projected system whose axes are known to be in metres measures in metres; another
    // unit, or a system whose unit isn't known, is refused, never answered with the raw
    // coordinate measure in whatever unit was asked (SPR-19: 300 in metres and in degrees
    // alike).
    let in_crs = |crs: &str, text: &str| {
        wkt(&format!(
            "<http://www.opengis.net/def/crs/EPSG/0/{crs}> {text}"
        ))
    };
    let (a, b) = (
        in_crs("3857", "POINT(0 0)"),
        in_crs("3857", "LINESTRING(300 400, 300 0)"),
    );
    let square = in_crs("3857", "POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))");
    let measured =
        |expression: String| number(&engine, &expression).unwrap_or_else(|| panic!("{expression}"));
    assert_eq!(
        measured(format!("geof:distance({a}, {b}, uom:metre)")),
        300.0
    );
    assert_eq!(measured(format!("geof:length({b}, uom:metre)")), 400.0);
    assert_eq!(
        measured(format!("geof:area({square}, uom:squareMetre)")),
        100.0
    );
    let disc = measured(format!(
        "geof:area(geof:buffer({a}, 1, uom:metre), uom:squareMetre)"
    ));
    assert!((3.0..3.2).contains(&disc), "{disc}");
    // The same system under its other EPSG identifier forms (a dataset version, GML's
    // versioned URN and legacy URL) measures as well; another code, or a suffix that isn't
    // one, under them doesn't.
    let points = |of: &dyn Fn(f64) -> String| {
        format!("geof:distance({}, {}, uom:metre)", of(0.0), of(300.0))
    };
    let versioned = |x: f64| {
        wkt(&format!(
            "<http://www.opengis.net/def/crs/EPSG/8.9.2/3857> POINT({x} 0)"
        ))
    };
    let gml = |srs: &'static str| {
        move |x: f64| {
            format!(
                "'<gml:Point xmlns:gml=\"http://www.opengis.net/gml/3.2\" srsName=\"{srs}\"><gml:pos>{x} 0</gml:pos></gml:Point>'^^geo:gmlLiteral"
            )
        }
    };
    for measure in [
        points(&versioned),
        points(&gml("urn:ogc:def:crs:EPSG:6.18:3:3857")),
        points(&gml("http://www.opengis.net/gml/srs/epsg.xml#3857")),
    ] {
        assert_eq!(measured(measure), 300.0);
    }
    let (c, d) = (
        in_crs("2056", "POINT(0 0)"),
        in_crs("2056", "POINT(300 400)"),
    );
    for refused in [
        format!("geof:distance({a}, {b}, uom:degree)"),
        format!("geof:length({b}, uom:radian)"),
        format!("geof:area({square}, uom:degree)"),
        format!("geof:buffer({a}, 1, uom:degree)"),
        format!("geof:distance({c}, {d}, uom:metre)"),
        format!("geof:area(geof:envelope({c}), uom:squareMetre)"),
        points(&|x| {
            wkt(&format!(
                "<http://www.opengis.net/def/crs/EPSG/8.9.2/2056> POINT({x} 0)"
            ))
        }),
        points(&|x| {
            wkt(&format!(
                "<http://www.opengis.net/def/crs/EPSG/0/3857x> POINT({x} 0)"
            ))
        }),
    ] {
        assert!(
            select(
                &engine,
                &format!("SELECT ?v WHERE {{ BIND({refused} AS ?v) }}")
            )[0][0]
                .is_none(),
            "{refused}"
        );
    }
}

#[test]
fn constructions_and_properties() {
    let engine = engine();
    let one = |expression: &str| -> String {
        let rows = select(
            &engine,
            &format!("SELECT ?v WHERE {{ BIND({expression} AS ?v) }}"),
        );
        match &rows[0][0] {
            Some(Term::Literal(l)) => l.value().to_owned(),
            other => panic!("{expression}: {other:?}"),
        }
    };
    let area_of = |expression: &str| -> f64 {
        number(&engine, &format!("geof:area({expression}, uom:degree)")).unwrap_or_else(|| {
            // Planar areas are asked in the system's own unit: use a projected system.
            number(&engine, &format!("geof:area({expression}, uom:metre)")).unwrap()
        })
    };
    let projected = |text: &str| {
        wkt(&format!(
            "<http://www.opengis.net/def/crs/EPSG/0/3857> {text}"
        ))
    };
    let a = projected("POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))");
    let b = projected("POLYGON((5 5, 15 5, 15 15, 5 15, 5 5))");
    assert!((area_of(&format!("geof:intersection({a}, {b})")) - 25.0).abs() < 1e-6);
    assert!((area_of(&format!("geof:union({a}, {b})")) - 175.0).abs() < 1e-6);
    assert!((area_of(&format!("geof:difference({a}, {b})")) - 75.0).abs() < 1e-6);
    assert!((area_of(&format!("geof:symDifference({a}, {b})")) - 150.0).abs() < 1e-6);
    let line = projected("LINESTRING(0 0, 10 5, 0 10)");
    assert!((area_of(&format!("geof:convexHull({line})")) - 50.0).abs() < 1e-6);
    assert!((area_of(&format!("geof:envelope({line})")) - 100.0).abs() < 1e-6);
    let circle = area_of(&format!(
        "geof:buffer({}, 10, uom:metre)",
        projected("POINT(0 0)")
    ));
    assert!(
        (circle - std::f64::consts::PI * 100.0).abs() < 5.0,
        "{circle}"
    );
    assert_eq!(
        one(&format!(
            "geof:centroid({})",
            wkt("POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))")
        )),
        "POINT(2 2)"
    );
    assert_eq!(
        one(&format!("geof:getSRID({})", wkt("POINT(1 2)"))),
        "http://www.opengis.net/def/crs/OGC/1.3/CRS84"
    );
    assert_eq!(
        one(&format!("geof:dimension({})", wkt("LINESTRING(0 0, 1 1)"))),
        "1"
    );
    assert_eq!(
        one(&format!("geof:isEmpty({})", wkt("POINT(1 2)"))),
        "false"
    );
    // Not a WKT literal: an error, so the BIND leaves the variable unbound.
    assert!(number(&engine, "geof:area(\"POINT(1 2)\", uom:metre)").is_none());

    // Metres on CRS84: a 1 km buffer around Berlin covers about pi km² (geodesic area),
    // and reaches 1 km north, not more.
    let berlin = wkt("POINT(13.4 52.5)");
    let disc = format!("geof:buffer({berlin}, 1000, uom:metre)");
    let area = number(&engine, &format!("geof:area({disc}, uom:metre)")).unwrap();
    assert!(
        (area / (std::f64::consts::PI * 1e6) - 1.0).abs() < 0.02,
        "{area}"
    );
    let within = |lat: f64| {
        one(&format!(
            "geof:sfWithin({}, {disc})",
            wkt(&format!("POINT(13.4 {lat})"))
        ))
    };
    // 990 m and 1010 m north: 1 degree of latitude is about 111.2 km.
    assert!(matches!(
        within(52.5 + 0.99 / 111.25).as_str(),
        "true" | "1"
    ));
    assert!(matches!(
        within(52.5 + 1.01 / 111.25).as_str(),
        "false" | "0"
    ));
    // Constructed coordinates without the clipping arithmetic's noise.
    let square = |x: f64| {
        wkt(&format!(
            "POLYGON(({x} 34.1, {} 34.1, {} 34.5, {x} 34.5, {x} 34.1))",
            x + 0.4,
            x + 0.4
        ))
    };
    let intersection = one(&format!(
        "geof:intersection({}, {})",
        square(-83.6),
        square(-83.4)
    ));
    assert!(!intersection.contains("0000000"), "{intersection}");

    // The boundary: a polygon's ring, a line's end points, nothing for a point.
    assert_eq!(
        one(&format!(
            "geof:boundary({})",
            wkt("POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))")
        )),
        "LINESTRING(0 0,4 0,4 4,0 4,0 0)"
    );
    assert_eq!(
        one(&format!(
            "geof:boundary({})",
            wkt("LINESTRING(0 0, 1 1, 2 0)")
        )),
        "MULTIPOINT((0 0),(2 0))"
    );
    assert!(matches!(
        one(&format!(
            "geof:isEmpty(geof:boundary({}))",
            wkt("POINT(1 2)")
        ))
        .as_str(),
        "true" | "1"
    ));
    // An empty literal is the empty geometry, equal to other empty ones.
    assert!(matches!(
        one(&format!(
            "geof:sfEquals({}, {})",
            wkt(""),
            wkt("LINESTRING EMPTY")
        ))
        .as_str(),
        "true" | "1"
    ));
}

/// A relation stated in the data holds for the triple pattern, also between nodes without
/// geometries; one both stated and computed is one solution.
#[test]
fn stated_relations_count_too() {
    let engine = engine();
    let mut tx = engine.transaction();
    let geo = |local: &str| {
        NamedNode::new_unchecked(format!("http://www.opengis.net/ont/geosparql#{local}"))
    };
    let ex = |local: &str| NamedNode::new_unchecked(format!("http://example.com/{local}"));
    for (s, p, o) in [("x", "sfTouches", "y"), ("square", "sfContains", "inner")] {
        tx.insert(Quad::new(ex(s), geo(p), ex(o), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let names = |query: &str| -> Vec<String> {
        select(&engine, query)
            .into_iter()
            .map(|row| match &row[0] {
                Some(Term::NamedNode(n)) => n
                    .as_str()
                    .trim_start_matches("http://example.com/")
                    .to_owned(),
                other => panic!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(names("SELECT ?b WHERE { ex:x geo:sfTouches ?b }"), ["y"]);
    assert_eq!(names("SELECT ?a WHERE { ?a geo:sfTouches ex:y }"), ["x"]);
    assert_eq!(
        names("SELECT ?a WHERE { ?a geo:sfTouches ?b FILTER(?b = ex:y) }"),
        ["x"]
    );
    let contained = names("SELECT ?b WHERE { ex:square geo:sfContains ?b }");
    assert_eq!(
        contained.iter().filter(|n| *n == "inner").count(),
        1,
        "{contained:?}"
    );
}

/// With the query-rewrite extension off (`geosparql_stated_only`), a relation in a triple
/// pattern matches the statements that assert it and nothing computed from geometries;
/// the filter functions still compute (GeoSPARQL's requirements 4 to 6 against 28 to 30).
#[test]
fn stated_only_reads_the_asserted_relations() {
    let engine = engine();
    let mut tx = engine.transaction();
    let geo = |local: &str| {
        NamedNode::new_unchecked(format!("http://www.opengis.net/ont/geosparql#{local}"))
    };
    let ex = |local: &str| NamedNode::new_unchecked(format!("http://example.com/{local}"));
    tx.insert(Quad::new(ex("x"), geo("sfContains"), ex("y"), GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    let names = |query: &str, stated_only: bool| -> Vec<String> {
        let query = SparqlParser::new()
            .parse_query(&format!("{PREFIXES}{query}"))
            .unwrap();
        let options = QueryOptions {
            geosparql_stated_only: stated_only,
            ..QueryOptions::default()
        };
        let snapshot = engine.snapshot();
        let QueryResults::Solutions(solutions) =
            evaluate_query(&snapshot, &query, &options).unwrap()
        else {
            panic!("solutions")
        };
        let mut names: Vec<String> = solutions
            .map(|s| match s.unwrap().iter().next().map(|(_, t)| t.clone()) {
                Some(Term::NamedNode(n)) => n
                    .as_str()
                    .trim_start_matches("http://example.com/")
                    .to_owned(),
                other => panic!("{other:?}"),
            })
            .collect();
        names.sort();
        names
    };
    // The square contains `inner` and the point `centre` by their geometries.
    let computed = names("SELECT ?b WHERE { ex:square geo:sfContains ?b }", false);
    assert!(computed.contains(&"inner".to_owned()), "{computed:?}");
    assert!(names("SELECT ?b WHERE { ex:square geo:sfContains ?b }", true).is_empty());
    for stated_only in [false, true] {
        assert_eq!(
            names("SELECT ?b WHERE { ex:x geo:sfContains ?b }", stated_only),
            ["y"]
        );
    }
    let filtered = "SELECT ?b WHERE { ex:square geo:asWKT ?s . ?b geo:asWKT ?w \
                    FILTER(geof:sfContains(?s, ?w)) }";
    assert_eq!(names(filtered, true), names(filtered, false));
}

/// Relations as triple patterns: between random geometries, `?a geo:R ?b` equals the
/// filter `geof:R(wkt(?a), wkt(?b))` for every relation (the R-tree finds the candidates,
/// or every object for disjointness), and features stand in for their default geometry.
#[test]
fn relations_as_triple_patterns() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let wkt = nrese_rdf::vocab::geosparql::WKT_LITERAL;
    let geo = |local: &str| {
        NamedNode::new_unchecked(format!("http://www.opengis.net/ont/geosparql#{local}"))
    };
    let ex = |local: &str| NamedNode::new_unchecked(format!("http://example.com/{local}"));
    let mut state: u64 = 11;
    let mut next = |n: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % n
    };
    for i in 0..40 {
        let (x, y) = (next(20), next(20));
        let text = match next(3) {
            0 => format!("POINT({x} {y})"),
            1 => format!("LINESTRING({x} {y}, {} {})", x + next(6), y + next(6)),
            _ => {
                let (w, h) = (1 + next(8), 1 + next(8));
                format!(
                    "POLYGON(({x} {y}, {} {y}, {} {}, {x} {}, {x} {y}))",
                    x + w,
                    x + w,
                    y + h,
                    y + h
                )
            }
        };
        let g = ex(&format!("g{i}"));
        tx.insert(
            Quad::new(
                g.clone(),
                geo("asWKT"),
                Literal::new_typed_literal(text, wkt),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
        if i < 10 {
            tx.insert(
                Quad::new(
                    ex(&format!("f{i}")),
                    geo("hasDefaultGeometry"),
                    g,
                    GraphName::DefaultGraph,
                )
                .as_ref(),
            );
        }
    }
    // Empty geometries: equal to each other, without a bounding box.
    for (name, text) in [
        ("empty", "GEOMETRYCOLLECTION EMPTY"),
        ("nowhere", "POINT EMPTY"),
    ] {
        let literal = Literal::new_typed_literal(text, wkt);
        let quad = Quad::new(ex(name), geo("asWKT"), literal, GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let pairs = |query: &str| -> Vec<String> {
        let mut rows: Vec<String> = select(&engine, query)
            .into_iter()
            .map(|row| {
                row.iter()
                    .map(|t| t.as_ref().map_or("-".to_owned(), ToString::to_string))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        rows.sort();
        rows
    };
    let mut nonempty = 0;
    for relation in [
        "sfEquals",
        "ehEquals",
        "rcc8eq",
        "sfDisjoint",
        "sfIntersects",
        "sfTouches",
        "sfCrosses",
        "sfWithin",
        "sfContains",
        "sfOverlaps",
        "ehCovers",
        "ehCoveredBy",
        "ehInside",
        "rcc8ec",
        "rcc8po",
        "rcc8ntpp",
        "rcc8dc",
    ] {
        let property = pairs(&format!(
            "SELECT ?a ?b WHERE {{ ?a geo:{relation} ?b . ?a geo:asWKT ?x . ?b geo:asWKT ?y }}"
        ));
        let function = pairs(&format!(
            "SELECT ?a ?b WHERE {{ ?a geo:asWKT ?x . ?b geo:asWKT ?y FILTER(geof:{relation}(?x, ?y)) }}"
        ));
        assert_eq!(property, function, "{relation}");
        nonempty += usize::from(!property.is_empty());
        // A feature relates as its default geometry does.
        let features = pairs(&format!(
            "SELECT ?b WHERE {{ ex:f3 geo:{relation} ?b . ?b geo:asWKT ?y }}"
        ));
        let geometry = pairs(&format!(
            "SELECT ?b WHERE {{ ex:g3 geo:{relation} ?b . ?b geo:asWKT ?y }}"
        ));
        assert_eq!(features, geometry, "{relation}");
        // From a constant side the candidates come from the R-tree.
        let filtered = pairs(&format!(
            "SELECT ?b WHERE {{ ex:g3 geo:asWKT ?x . ?b geo:asWKT ?y FILTER(geof:{relation}(?x, ?y)) }}"
        ));
        assert_eq!(geometry, filtered, "{relation} from a constant");
        // And from an empty shape, which has no box: the empty ones.
        let empty = pairs(&format!(
            "SELECT ?b WHERE {{ ex:empty geo:{relation} ?b . ?b geo:asWKT ?y }}"
        ));
        let filtered = pairs(&format!(
            "SELECT ?b WHERE {{ ex:empty geo:asWKT ?x . ?b geo:asWKT ?y FILTER(geof:{relation}(?x, ?y)) }}"
        ));
        assert_eq!(empty, filtered, "{relation} from an empty shape");
    }
    assert!(nonempty >= 10, "{nonempty}");
    // Both sides free; a constant side starting the joins; one pattern with LIMIT.
    let within = pairs("SELECT ?f WHERE { ?f geo:sfWithin ex:g0 . ?f geo:hasDefaultGeometry ?g }");
    let check = pairs(
        "SELECT ?f WHERE { ?f geo:hasDefaultGeometry ?g . ?g geo:asWKT ?x . ex:g0 geo:asWKT ?y FILTER(geof:sfWithin(?x, ?y)) }",
    );
    assert_eq!(within, check);
    assert!(pairs("SELECT ?a ?b WHERE { ?a geo:sfIntersects ?b } LIMIT 3").len() <= 3);
}

/// `FILTER(geof:R(?wkt, constant))` over a `geo:asWKT` pattern starts from the R-tree's
/// candidates: the answers equal the plain evaluation's for every relation, and a small
/// search box reads few rows.
#[test]
fn filter_functions_use_the_index() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let wkt = nrese_rdf::vocab::geosparql::WKT_LITERAL;
    let as_wkt = NamedNode::new_unchecked("http://www.opengis.net/ont/geosparql#asWKT");
    for i in 0..400u32 {
        let (x, y) = (i % 20, i / 20);
        tx.insert(
            Quad::new(
                NamedNode::new_unchecked(format!("http://example.com/g{i}")),
                as_wkt.clone(),
                Literal::new_typed_literal(format!("POINT({x} {y})"), wkt),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let boxed = "\"POLYGON((2.5 2.5, 5.5 2.5, 5.5 5.5, 2.5 5.5, 2.5 2.5))\"^^geo:wktLiteral";
    for relation in [
        "sfWithin",
        "sfIntersects",
        "sfDisjoint",
        "ehInside",
        "rcc8ntpp",
    ] {
        let text = format!(
            "{PREFIXES}SELECT ?g WHERE {{ ?g geo:asWKT ?w FILTER(geof:{relation}(?w, {boxed})) }}"
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let answer = |options: &QueryOptions| -> Vec<String> {
            let QueryResults::Solutions(solutions) =
                evaluate_query(&snapshot, &query, options).unwrap()
            else {
                panic!()
            };
            let mut rows: Vec<String> = solutions.map(|s| s.unwrap()[0].to_string()).collect();
            rows.sort();
            rows
        };
        let plain = QueryOptions {
            as_written: true,
            ..QueryOptions::default()
        };
        assert_eq!(
            answer(&QueryOptions::default()),
            answer(&plain),
            "{relation}"
        );
    }
    let text = format!(
        "{PREFIXES}SELECT ?g WHERE {{ ?g geo:asWKT ?w FILTER(geof:sfWithin(?w, {boxed})) }}"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let plan = explain_query(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert_eq!(plan.rows, 9);
    // The seed decides the conjunct on the indexed shapes: no literal is decoded again.
    assert_eq!(plan.decoded, 0, "{:#?}", plan.steps);
    let largest = plan.steps.iter().map(|s| s.rows).max().unwrap();
    assert!(largest < 50, "{:#?}", plan.steps);
}

/// Spec (docs/limits.md): a WKT literal is read to 128 brackets in each other, a GML one to 128
/// elements, a GeoJSON one to 127 values; past that it is no geometry, in a function and in the
/// index alike. Shapes beside each other are no depth.
#[test]
fn geometry_literals_are_read_to_a_fixed_depth() {
    let nested = |[open, inner, close, datatype]: [&str; 4], times: usize| {
        let (open, close) = (open.repeat(times), close.repeat(times));
        format!("'{open}{inner}{close}'^^geo:{datatype}")
    };
    let wkt_parts = ["GeometryCollection (", "POINT(1 2)", ")", "wktLiteral"];
    let gml_parts = [
        "<MultiGeometry><geometryMember>",
        "<Point><pos>1 2</pos></Point>",
        "</geometryMember></MultiGeometry>",
        "gmlLiteral",
    ];
    let geojson_parts = [
        r#"{"type":"GeometryCollection","geometries":["#,
        r#"{"type":"Point","coordinates":[1,2]}"#,
        "]}",
        "geoJSONLiteral",
    ];
    let beside = format!(
        "GEOMETRYCOLLECTION({}POINT(1 2))",
        "POINT(1 2),".repeat(200)
    );
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut wrong = Vec::new();
    for (shape, read) in [
        (nested(wkt_parts, 127), true),
        (nested(wkt_parts, 128), false),
        (nested(gml_parts, 63), true),
        (nested(gml_parts, 64), false),
        (nested(geojson_parts, 62), true),
        (nested(geojson_parts, 63), false),
        (wkt(&beside), true),
    ] {
        let dimension = number(&engine, &format!("geof:dimension({shape})"));
        if dimension != read.then_some(0.0) {
            wrong.push(format!("{dimension:?}: {}", &shape[..40]));
        }
    }
    let mut tx = engine.transaction();
    let as_wkt = NamedNode::new_unchecked("http://www.opengis.net/ont/geosparql#asWKT");
    for (name, times) in [("plain", 0), ("deep", 127), ("deeper", 128)] {
        let subject = NamedNode::new_unchecked(format!("http://example.com/{name}"));
        let [open, inner, close, _] = wkt_parts;
        let text = format!("{}{inner}{}", open.repeat(times), close.repeat(times));
        let literal = Literal::new_typed_literal(text, nrese_rdf::vocab::geosparql::WKT_LITERAL);
        tx.insert(Quad::new(subject, as_wkt.clone(), literal, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let rows = select(
        &engine,
        "SELECT ?x WHERE { ex:plain geo:sfIntersects ?x } ORDER BY ?x",
    );
    let related: Vec<String> = rows
        .iter()
        .flatten()
        .flatten()
        .map(ToString::to_string)
        .collect();
    if related != ["<http://example.com/deep>", "<http://example.com/plain>"] {
        wrong.push(format!("related: {related:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (OGC 22-047r1, 10.8.1.1 and 10.9.39): EPSG:4326 is latitude first under each of its names,
/// and a shape keeps the name its literal uses.
#[test]
fn epsg_4326_is_latitude_first_under_each_of_its_names() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    for name in [
        "http://www.opengis.net/def/crs/EPSG/0/4326",
        "http://www.opengis.net/def/crs/EPSG/8.9.2/4326",
        "urn:ogc:def:crs:EPSG::4326",
    ] {
        let there = format!("'<{name}> POINT(52 13)'^^geo:wktLiteral");
        let rows = select(
            &engine,
            &format!(
                "SELECT (geof:sfEquals({there}, 'POINT(13 52)'^^geo:wktLiteral) AS ?same) \
                 (STR(geof:getSRID({there})) AS ?system) (STR(geof:asWKT({there})) AS ?text) WHERE {{}}"
            ),
        );
        let found: Vec<_> = rows[0].iter().flatten().map(ToString::to_string).collect();
        let text = |t: &str| Literal::from(t).to_string();
        let same = Literal::from(true).to_string();
        assert_eq!(
            found,
            [same, text(name), text(&format!("<{name}> POINT(52 13)"))]
        );
    }
}

/// Spec (OGC 22-047r1, 10.9.25): a length is measured between places. A coordinate that isn't a number
/// names none, and there is none past a pole: no value, whatever else the shape holds.
#[test]
fn a_length_needs_places() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let line = |points: &str| format!("<LineString><posList>{points}</posList></LineString>");
    let gml = |inside: &str| format!("'<MultiGeometry>{inside}</MultiGeometry>'^^geo:gmlLiteral");
    let good = format!("<geometryMember>{}</geometryMember>", line("0 0 0 1"));
    let bad = format!("<geometryMember>{}</geometryMember>", line("0 0 NaN 1"));
    let length =
        |shape: String, unit| number(&engine, &format!("geof:length({shape}, uom:{unit})"));
    assert_eq!(length(gml(&good), "degree"), Some(1.0));
    assert_eq!(length(gml(&(good + &bad)), "degree"), None);
    assert_eq!(length(wkt("LINESTRING(0 0, 1 91)"), "metre"), None);
}

/// GeoJSON and GML literals take part like WKT ones: in relations as triple patterns, in
/// filters (index-seeded), with GML's EPSG:4326 read latitude first.
#[test]
fn geojson_and_gml_literals() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let geo = |local: &str| {
        NamedNode::new_unchecked(format!("http://www.opengis.net/ont/geosparql#{local}"))
    };
    for (name, property, datatype, text) in [
        (
            "area",
            "asGeoJSON",
            "geoJSONLiteral",
            r#"{"type":"Polygon","coordinates":[[[0,0],[10,0],[10,10],[0,10],[0,0]]]}"#,
        ),
        (
            "inside",
            "asGML",
            "gmlLiteral",
            r#"<gml:Point xmlns:gml="http://www.opengis.net/gml/3.2" srsName="EPSG:4326"><gml:pos>6 5</gml:pos></gml:Point>"#,
        ),
        (
            "outside",
            "asGML",
            "gmlLiteral",
            r#"<gml:Point xmlns:gml="http://www.opengis.net/gml/3.2" srsName="http://www.opengis.net/def/crs/EPSG/0/4326"><gml:pos>1 20</gml:pos></gml:Point>"#,
        ),
        ("same", "asWKT", "wktLiteral", "POINT(20 1)"),
    ] {
        tx.insert(
            Quad::new(
                NamedNode::new_unchecked(format!("http://example.com/{name}")),
                geo(property),
                Literal::new_typed_literal(text, nrese_rdf::Datatype::new(geo(datatype)).unwrap()),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    let names = |rows: Vec<Vec<Option<Term>>>| -> Vec<String> {
        rows.into_iter()
            .map(|row| match &row[0] {
                Some(Term::NamedNode(n)) => n
                    .as_str()
                    .trim_start_matches("http://example.com/")
                    .to_owned(),
                other => panic!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(
        names(select(
            &engine,
            "SELECT ?x WHERE { ?x geo:sfWithin ex:area FILTER(?x != ex:area) }"
        )),
        ["inside"]
    );
    assert_eq!(
        names(select(
            &engine,
            "SELECT ?x WHERE { ?x geo:sfEquals ex:same FILTER(?x != ex:same) }"
        )),
        ["outside"]
    );
    let within = r#""{\"type\":\"Polygon\",\"coordinates\":[[[4,4],[8,4],[8,8],[4,8],[4,4]]]}"^^geo:geoJSONLiteral"#;
    assert_eq!(
        names(select(
            &engine,
            &format!("SELECT ?x WHERE {{ ?x geo:asGML ?l FILTER(geof:sfWithin(?l, {within})) }}")
        )),
        ["inside"]
    );
    let rows = select(
        &engine,
        &format!(
            "SELECT ?v WHERE {{ BIND(geof:asGeoJSON({}) AS ?v) }}",
            wkt("POINT(1 2)")
        ),
    );
    let Some(Term::Literal(l)) = &rows[0][0] else {
        panic!("{rows:?}")
    };
    assert_eq!(l.value(), r#"{"coordinates":[1.0,2.0],"type":"Point"}"#);
    assert_eq!(
        l.datatype().as_str(),
        "http://www.opengis.net/ont/geosparql#geoJSONLiteral"
    );
    let projected = wkt("<http://www.opengis.net/def/crs/EPSG/0/3857> POINT(1 2)");
    let rows = select(
        &engine,
        &format!("SELECT ?v WHERE {{ BIND(geof:asGeoJSON({projected}) AS ?v) }}"),
    );
    assert_eq!(rows[0][0], None, "GeoJSON is CRS84 only");
}
