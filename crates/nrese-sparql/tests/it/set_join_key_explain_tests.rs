//! The plans of the benchmark gate's `DISTINCT`, `GROUP BY` and `EXISTS` queries kept in
//! this repository (the fast suite's, DBpedia's, the Olympics' and the entities' query
//! files; BSBM's are filled from templates outside it), and of set-evaluation shapes beside
//! them, over one fixed dataset: they stay what they were when the set evaluation started
//! keeping a blank node shared between join inputs as a join key (none of these queries
//! shares one). Compared with `set_join_key_explain.txt`, the plans as EXPLAIN printed them
//! before that change (written with `NRESE_PLANS_OUT=<file>`, which writes this run's
//! plans there instead of comparing).

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{QueryOptions, explain_query};
use nrese_sparql_syntax::SparqlParser;

/// The gate's queries, by file.
const GATE: &[(&str, &str)] = &[
    (
        "first-load/members",
        include_str!("../../../../benches/fast/queries/first-load/members.rq"),
    ),
    (
        "op-aggregates/likes-per-city",
        include_str!("../../../../benches/fast/queries/op-aggregates/likes-per-city.rq"),
    ),
    (
        "op-aggregates/score-by-tag",
        include_str!("../../../../benches/fast/queries/op-aggregates/score-by-tag.rq"),
    ),
    (
        "op-group/distinct-authors",
        include_str!("../../../../benches/fast/queries/op-group/distinct-authors.rq"),
    ),
    (
        "op-group/tag-counts",
        include_str!("../../../../benches/fast/queries/op-group/tag-counts.rq"),
    ),
    (
        "op-group/untitled",
        include_str!("../../../../benches/fast/queries/op-group/untitled.rq"),
    ),
    (
        "op-negation/not-exists",
        include_str!("../../../../benches/fast/queries/op-negation/not-exists.rq"),
    ),
    (
        "plan-mix/likes-per-city",
        include_str!("../../../../benches/fast/queries/plan-mix/likes-per-city.rq"),
    ),
    (
        "plan-mix/score-by-tag",
        include_str!("../../../../benches/fast/queries/plan-mix/score-by-tag.rq"),
    ),
    (
        "q-paths/follows-reach",
        include_str!("../../../../benches/fast/queries/q-paths/follows-reach.rq"),
    ),
    (
        "q-sideways/exists",
        include_str!("../../../../benches/fast/queries/q-sideways/exists.rq"),
    ),
    (
        "support-stress/count",
        include_str!("../../../../benches/fast/queries/support-stress/count.rq"),
    ),
    (
        "support-stress/probe",
        include_str!("../../../../benches/fast/queries/support-stress/probe.rq"),
    ),
    (
        "dbpedia-core/q03-top-birthplaces",
        include_str!("../../../../benches/competitors/queries/dbpedia-core/q03-top-birthplaces.rq"),
    ),
    (
        "dbpedia-core/q10-types-count",
        include_str!("../../../../benches/competitors/queries/dbpedia-core/q10-types-count.rq"),
    ),
    (
        "dbpedia-core/q12-goals-per-team",
        include_str!("../../../../benches/competitors/queries/dbpedia-core/q12-goals-per-team.rq"),
    ),
    (
        "dbpedia-core/q13-no-death",
        include_str!("../../../../benches/competitors/queries/dbpedia-core/q13-no-death.rq"),
    ),
    (
        "olympics/q03-gold-by-team",
        include_str!("../../../../benches/competitors/queries/olympics/q03-gold-by-team.rq"),
    ),
    (
        "olympics/q04-top-medallists",
        include_str!("../../../../benches/competitors/queries/olympics/q04-top-medallists.rq"),
    ),
    (
        "olympics/q07-games-by-year",
        include_str!("../../../../benches/competitors/queries/olympics/q07-games-by-year.rq"),
    ),
    (
        "olympics/q09-no-medal",
        include_str!("../../../../benches/competitors/queries/olympics/q09-no-medal.rq"),
    ),
    (
        "olympics/q13-avg-age-by-games",
        include_str!("../../../../benches/competitors/queries/olympics/q13-avg-age-by-games.rq"),
    ),
    (
        "entities/q05-group-born",
        include_str!("../../../../benches/competitors/queries/entities/q05-group-born.rq"),
    ),
];

/// BSBM's explore queries (those of its query mix) and BI queries: the suite's own templates
/// (BIBM 0.7.8) filled with one fixed value per parameter type (`ProductType6`,
/// `ProductFeature8` to `10`, `dataFromProducer1/Product1`, `dataFromProducer1/Producer1`,
/// `dataFromVendor1/Offer1`, `dataFromRatingSite1/Review1`, the countries US, DE and AT,
/// the months 2008-01 to 2008-03, the date 2008-06-20, the numbers 100 and 500), in
/// `set_join_key_bsbm/`.
const BSBM: &[(&str, &str)] = &[
    ("bsbm/bi-q01", include_str!("set_join_key_bsbm/bi-q01.rq")),
    ("bsbm/bi-q02", include_str!("set_join_key_bsbm/bi-q02.rq")),
    ("bsbm/bi-q03", include_str!("set_join_key_bsbm/bi-q03.rq")),
    ("bsbm/bi-q04", include_str!("set_join_key_bsbm/bi-q04.rq")),
    ("bsbm/bi-q05", include_str!("set_join_key_bsbm/bi-q05.rq")),
    ("bsbm/bi-q06", include_str!("set_join_key_bsbm/bi-q06.rq")),
    ("bsbm/bi-q07", include_str!("set_join_key_bsbm/bi-q07.rq")),
    ("bsbm/bi-q08", include_str!("set_join_key_bsbm/bi-q08.rq")),
    (
        "bsbm/explore-q01",
        include_str!("set_join_key_bsbm/explore-q01.rq"),
    ),
    (
        "bsbm/explore-q02",
        include_str!("set_join_key_bsbm/explore-q02.rq"),
    ),
    (
        "bsbm/explore-q03",
        include_str!("set_join_key_bsbm/explore-q03.rq"),
    ),
    (
        "bsbm/explore-q04",
        include_str!("set_join_key_bsbm/explore-q04.rq"),
    ),
    (
        "bsbm/explore-q05",
        include_str!("set_join_key_bsbm/explore-q05.rq"),
    ),
    (
        "bsbm/explore-q07",
        include_str!("set_join_key_bsbm/explore-q07.rq"),
    ),
    (
        "bsbm/explore-q08",
        include_str!("set_join_key_bsbm/explore-q08.rq"),
    ),
    (
        "bsbm/explore-q09",
        include_str!("set_join_key_bsbm/explore-q09.rq"),
    ),
    (
        "bsbm/explore-q10",
        include_str!("set_join_key_bsbm/explore-q10.rq"),
    ),
    (
        "bsbm/explore-q11",
        include_str!("set_join_key_bsbm/explore-q11.rq"),
    ),
    (
        "bsbm/explore-q12",
        include_str!("set_join_key_bsbm/explore-q12.rq"),
    ),
];

/// Shapes that take each branch of the set evaluation (`native/sets.rs`): a join beside a
/// union, a path after a union, OPTIONALs aggregated apart, a cross product grouped in
/// chunks, and a blank node in one input only.
const SHAPES: &[(&str, &str)] = &[
    (
        "union-join",
        "SELECT DISTINCT ?c { { ?p e:author ?u } UNION { ?p e:likes ?u } ?u e:city ?c }",
    ),
    (
        "union-path",
        "SELECT DISTINCT ?u { { ?p e:author ?u } UNION { ?p e:likes ?u } ?u e:follows+ ?v }",
    ),
    (
        "union-unshared-blank",
        "SELECT DISTINCT ?u { { ?p e:author ?u } UNION { ?p e:likes ?u } ?u e:follows [] }",
    ),
    (
        "optional-under-distinct",
        "SELECT DISTINCT ?u ?c { ?p e:author ?u OPTIONAL { ?u e:city ?c } }",
    ),
    (
        "detached-optionals",
        "SELECT ?p (COUNT(DISTINCT ?doc) AS ?docs) (GROUP_CONCAT(DISTINCT ?place) AS ?places) \
         { ?p a e:Person OPTIONAL { ?p e:in ?doc } OPTIONAL { ?p e:at ?place } } GROUP BY ?p",
    ),
    (
        "crossed-group",
        "SELECT ?c (COUNT(DISTINCT ?t) AS ?n) \
         { ?u e:city ?c . { ?p e:tag ?t OPTIONAL { ?p e:title ?title } } } GROUP BY ?c",
    ),
    (
        // Two inputs sharing only a blank node, grouped by the chunked cross-product
        // grouping as before (the parser reads a label across BIND as one blank node).
        "crossed-group-blank-key",
        "SELECT ?p (COUNT(*) AS ?n) { ?p e:author _:u BIND(1 AS ?one) _:u e:city ?c } GROUP BY ?p",
    ),
    (
        "exists-over-a-join",
        "SELECT ?u { ?u a e:Person FILTER EXISTS { { ?p e:author ?u } UNION { ?p e:likes ?u } ?p e:tag ?t } }",
    ),
];

const SHAPE_PREFIXES: &str = "PREFIX e: <http://example.org/fast/>\n";

fn iri(text: &str) -> NamedNode {
    NamedNode::new_unchecked(text)
}

/// A few of each kind of statement the queries read: the fast suite's social data
/// (`e:`), its support-stress classes, DBpedia's people and career stations, the
/// Olympics' results, BSBM's products, offers and reviews, and the entities' birth years.
fn dataset() -> Vec<Quad> {
    const E: &str = "http://example.org/fast/";
    const TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    const DBO: &str = "http://dbpedia.org/ontology/";
    const O: &str = "http://wallscope.co.uk/ontology/olympics/";
    const R: &str = "http://wallscope.co.uk/resource/olympics/";
    let mut quads = Vec::new();
    let mut add = |s: String, p: String, o: Term| {
        quads.push(Quad::new(iri(&s), iri(&p), o, GraphName::DefaultGraph));
    };
    let node = |text: String| Term::from(iri(&text));
    let number = |n: i64| Term::from(Literal::from(n));
    let text = |t: String| Term::from(Literal::new_simple_literal(t));
    for i in 0..30 {
        let u = format!("{E}u{i}");
        add(u.clone(), TYPE.into(), node(format!("{E}Person")));
        add(
            u.clone(),
            format!("{E}city"),
            node(format!("{E}c{}", i % 5)),
        );
        add(u.clone(), format!("{E}age"), number(20 + i * 3));
        add(u.clone(), format!("{E}name"), text(format!("user {i}")));
        add(
            u.clone(),
            format!("{E}follows"),
            node(format!("{E}u{}", (i * 7 + 1) % 30)),
        );
        add(u.clone(), format!("{E}in"), node(format!("{E}d{}", i % 4)));
        if i % 3 != 0 {
            add(u, format!("{E}at"), node(format!("{E}pl{}", i % 3)));
        }
    }
    for i in 0..40 {
        let p = format!("{E}p{i}");
        add(
            p.clone(),
            format!("{E}author"),
            node(format!("{E}u{}", i % 30)),
        );
        add(p.clone(), format!("{E}tag"), node(format!("{E}t{}", i % 6)));
        add(
            p.clone(),
            format!("{E}likes"),
            node(format!("{E}u{}", (i * 11) % 30)),
        );
        add(p.clone(), format!("{E}score"), number((i * 13) % 120));
        if i % 2 == 0 {
            add(p, format!("{E}title"), text(format!("post {i}")));
        }
    }
    for i in 0..6 {
        let t = format!("{E}t{i}");
        add(
            t.clone(),
            format!("{E}broader"),
            node(format!("{E}t{}", (i + 1) % 6)),
        );
        add(
            t,
            "http://www.w3.org/2000/01/rdf-schema#label".into(),
            text(format!("tag {i}")),
        );
    }
    for i in 0..10 {
        add(format!("{E}i{i}"), TYPE.into(), node(format!("{E}C0")));
    }
    for i in 0..20 {
        let p = format!("http://dbpedia.org/resource/P{i}");
        add(p.clone(), TYPE.into(), node(format!("{DBO}Person")));
        add(
            p.clone(),
            format!("{DBO}birthPlace"),
            node(format!("http://dbpedia.org/resource/Place{}", i % 4)),
        );
        if i % 3 == 0 {
            add(p, format!("{DBO}deathDate"), number(1900 + i));
        }
    }
    for i in 0..10 {
        let s = format!("http://dbpedia.org/resource/Station{i}");
        add(s.clone(), TYPE.into(), node(format!("{DBO}CareerStation")));
        add(
            s.clone(),
            format!("{DBO}team"),
            node(format!("http://dbpedia.org/resource/Team{}", i % 3)),
        );
        add(s, format!("{DBO}numberOfGoals"), number(i));
    }
    for i in 0..30 {
        let x = format!("{R}result/{i}");
        add(
            x.clone(),
            format!("{O}athlete"),
            node(format!("{R}athlete/{}", i % 10)),
        );
        add(
            x.clone(),
            format!("{O}games"),
            node(format!("{R}games/{}", i % 4)),
        );
        match i % 3 {
            0 => add(x, format!("{O}medal"), node(format!("{R}medal/Gold"))),
            1 => add(x, format!("{O}medal"), node(format!("{R}medal/Silver"))),
            _ => {}
        }
    }
    for i in 0..10 {
        let a = format!("{R}athlete/{i}");
        add(
            a.clone(),
            "http://www.w3.org/2000/01/rdf-schema#label".into(),
            text(format!("athlete {i}")),
        );
        add(
            a.clone(),
            "http://xmlns.com/foaf/0.1/age".into(),
            number(18 + i),
        );
        add(
            a,
            format!("{DBO}team"),
            node(format!("http://dbpedia.org/resource/Team{}", i % 3)),
        );
    }
    for i in 0..4 {
        add(
            format!("{R}games/{i}"),
            "http://dbpedia.org/property/year".into(),
            number(1996 + 4 * i),
        );
    }
    // BSBM: product types, products with features and properties, producers, vendors,
    // offers, reviews and reviewers, numbered as the generator numbers them.
    const INST: &str = "http://www4.wiwiss.fu-berlin.de/bizer/bsbm/v01/instances/";
    const VOC: &str = "http://www4.wiwiss.fu-berlin.de/bizer/bsbm/v01/vocabulary/";
    const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
    const DC: &str = "http://purl.org/dc/elements/1.1/";
    const REV: &str = "http://purl.org/stuff/rev#";
    const FOAF: &str = "http://xmlns.com/foaf/0.1/";
    const COUNTRY: &str = "http://downlode.org/rdf/iso-3166/countries#";
    let countries = ["US", "DE", "AT"];
    for t in 1..=6 {
        add(
            format!("{INST}ProductType{t}"),
            TYPE.into(),
            node(format!("{VOC}ProductType")),
        );
    }
    for f in 8..=12 {
        add(
            format!("{INST}ProductFeature{f}"),
            RDFS_LABEL.into(),
            text(format!("feature {f}")),
        );
    }
    for p in 1..=2 {
        let producer = format!("{INST}dataFromProducer1/Producer{p}");
        add(
            producer.clone(),
            RDFS_LABEL.into(),
            text(format!("producer {p}")),
        );
        add(
            producer,
            format!("{VOC}country"),
            node(format!("{COUNTRY}{}", countries[p % 3])),
        );
    }
    for i in 1..=12 {
        let product = format!("{INST}dataFromProducer1/Product{i}");
        let producer = node(format!("{INST}dataFromProducer1/Producer{}", i % 2 + 1));
        add(product.clone(), TYPE.into(), node(format!("{VOC}Product")));
        add(
            product.clone(),
            TYPE.into(),
            node(format!("{INST}ProductType{}", i % 6 + 1)),
        );
        add(
            product.clone(),
            RDFS_LABEL.into(),
            text(format!("product {i}")),
        );
        add(
            product.clone(),
            "http://www.w3.org/2000/01/rdf-schema#comment".into(),
            text(format!("about {i}")),
        );
        add(product.clone(), format!("{VOC}producer"), producer.clone());
        add(product.clone(), format!("{DC}publisher"), producer);
        for f in [8 + i % 5, 8 + (i + 2) % 5] {
            add(
                product.clone(),
                format!("{VOC}productFeature"),
                node(format!("{INST}ProductFeature{f}")),
            );
        }
        for k in 1..=5 {
            add(
                product.clone(),
                format!("{VOC}productPropertyTextual{k}"),
                text(format!("text {i} {k}")),
            );
        }
        for k in 1..=4 {
            add(
                product.clone(),
                format!("{VOC}productPropertyNumeric{k}"),
                number(i * 97 % 1000 + k),
            );
        }
    }
    for v in 1..=3 {
        let vendor = format!("{INST}dataFromVendor1/Vendor{v}");
        add(
            vendor.clone(),
            RDFS_LABEL.into(),
            text(format!("vendor {v}")),
        );
        add(
            vendor.clone(),
            format!("{VOC}country"),
            node(format!("{COUNTRY}{}", countries[v % 3])),
        );
        add(
            vendor,
            format!("{FOAF}homepage"),
            node(format!("http://vendor{v}.example/")),
        );
    }
    for o in 1..=20 {
        let offer = format!("{INST}dataFromVendor1/Offer{o}");
        let vendor = node(format!("{INST}dataFromVendor1/Vendor{}", o % 3 + 1));
        add(
            offer.clone(),
            format!("{VOC}product"),
            node(format!("{INST}dataFromProducer1/Product{}", o % 12 + 1)),
        );
        add(
            offer.clone(),
            format!("{VOC}price"),
            number(50 + o * 13 % 400),
        );
        add(offer.clone(), format!("{VOC}vendor"), vendor.clone());
        add(offer.clone(), format!("{DC}publisher"), vendor);
        add(
            offer.clone(),
            format!("{VOC}validTo"),
            number(20_080_601 + o),
        );
        add(offer.clone(), format!("{VOC}deliveryDays"), number(o % 7));
        add(
            offer,
            format!("{VOC}offerWebpage"),
            node(format!("http://vendor.example/offer{o}")),
        );
    }
    for r in 1..=6 {
        let reviewer = format!("{INST}dataFromRatingSite1/Reviewer{r}");
        add(
            reviewer.clone(),
            format!("{FOAF}name"),
            text(format!("reviewer {r}")),
        );
        add(
            reviewer,
            format!("{VOC}country"),
            node(format!("{COUNTRY}{}", countries[r % 3])),
        );
    }
    for r in 1..=24 {
        let review = format!("{INST}dataFromRatingSite1/Review{r}");
        add(
            review.clone(),
            format!("{VOC}reviewFor"),
            node(format!("{INST}dataFromProducer1/Product{}", r % 12 + 1)),
        );
        add(
            review.clone(),
            format!("{REV}reviewer"),
            node(format!("{INST}dataFromRatingSite1/Reviewer{}", r % 6 + 1)),
        );
        add(
            review.clone(),
            format!("{DC}title"),
            text(format!("review {r}")),
        );
        add(
            review.clone(),
            format!("{REV}text"),
            text(format!("text of review {r}")),
        );
        add(
            review.clone(),
            format!("{VOC}reviewDate"),
            number(20_080_100 + r),
        );
        add(review.clone(), format!("{DC}date"), number(20_080_100 + r));
        for k in 1..=4 {
            if (r + k) % 3 != 0 {
                add(
                    review.clone(),
                    format!("{VOC}rating{k}"),
                    number((r * k) % 10 + 1),
                );
            }
        }
    }
    for i in 0..20 {
        add(
            format!("http://example.org/ent{i}"),
            "http://example.org/born".into(),
            number(1950 + i % 7),
        );
    }
    let d = "http://example.org/support/D";
    for i in 0..10 {
        let x = Term::from(iri(d));
        let graph = match i < 5 {
            true => GraphName::DefaultGraph,
            false => GraphName::NamedNode(iri("http://example.org/support/g")),
        };
        quads.push(Quad::new(
            iri(&format!("http://example.org/support/x{i}")),
            iri(TYPE),
            x,
            graph,
        ));
    }
    quads
}

/// Each query's plan as EXPLAIN gives it, without times: a line per step, indented by
/// its depth, with its operator, detail, estimate and rows.
fn plans() -> String {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in dataset() {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let mut out = String::new();
    let shapes = SHAPES
        .iter()
        .map(|&(name, query)| (name, format!("{SHAPE_PREFIXES}{query}")));
    let gate = GATE
        .iter()
        .chain(BSBM)
        .map(|&(name, query)| (name, query.to_owned()));
    for (name, text) in gate.chain(shapes) {
        let query = SparqlParser::new()
            .parse_query(&text)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let explanation = explain_query(&snapshot, &query, &QueryOptions::default())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        out.push_str(&format!("== {name} ({} rows)\n", explanation.rows));
        for step in &explanation.steps {
            out.push_str(&format!(
                "{}{} | {} | estimate {:?} | rows {}\n",
                "  ".repeat(step.depth),
                step.operator,
                step.detail,
                step.estimated_rows,
                step.rows
            ));
        }
    }
    out
}

/// Spec: the accepted change keeps the plan of every query whose join inputs share no
/// blank node; EXPLAIN shows the plan.
#[test]
fn checkout_plans_of_queries_without_a_shared_blank_node_stay_as_they_were() {
    let plans = plans();
    if let Some(path) = std::env::var_os("NRESE_PLANS_OUT") {
        std::fs::write(path, &plans).unwrap();
        return;
    }
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/it/set_join_key_explain.txt"
    );
    let before = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let before = before.replace("\r\n", "\n");
    let changed: Vec<&str> = before
        .split("== ")
        .zip(plans.split("== "))
        .filter(|(before, now)| before != now)
        .map(|(_, now)| now.lines().next().unwrap_or_default())
        .collect();
    assert!(
        changed.is_empty() && before == plans,
        "plans changed: {changed:?}\nnow:\n{plans}"
    );
}
