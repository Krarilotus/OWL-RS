//! Load-order invariance of an OWL 2 QL read: the same statements, loaded in another order,
//! give their terms other dictionary ids, and must tell a reader the same rows, status,
//! reasons, QL report and EXPLAIN, and the store the same undecided report. Reasons and the
//! report are compared raw: no blank node may appear in them. Elsewhere, blank-node labels are
//! compared written `_:b` ([`stable`]): a label is the store's, not the data's.

use nrese_store::{ReadScope, StoreService};

use super::ql_scope_member_tests::{compare_on, stable, store, told};

/// Spec (scope invariance): two outside-profile class assertions, each on its own property; a
/// graph the reader can't read that mentions the second's individual, property and filler,
/// loaded first or last, tells the reader nothing.
#[test]
fn the_hidden_graph_loaded_first_or_last_tells_the_reader_the_same() {
    let readable = ":a1 a [ a owl:Restriction ; owl:onProperty :p1 ; owl:allValuesFrom :X ] .\n\
                    :a2 a [ a owl:Restriction ; owl:onProperty :p2 ; owl:allValuesFrom :Y ] .\n\
                    :b a :X .";
    let hidden = ":closed { :a2 :seen :g . :p2 :seen :g . :Y :seen :g . }";
    let differ = compare_on(
        "hidden graph first or last",
        &[
            ("A", store(readable)),
            (
                "B, hidden graph last",
                store(&format!("{readable}\n{hidden}")),
            ),
            (
                "B, hidden graph first",
                store(&format!("{hidden}\n{readable}")),
            ),
        ],
        &["SELECT ?x WHERE { ?x a :X }", "SELECT ?x WHERE { ?x a :Y }"],
    );
    assert!(differ.is_empty(), "{differ:#?}");
}

/// Spec: a completeness reason names no blank node: a blank node's label is the store's, and
/// which blank node an axiom has first follows the load order. Each case asserts an
/// individual into an expression with no class or property of its own, so a reason can name
/// only an individual: a named one in an enumeration, an anonymous one in an enumeration, and
/// an anonymous one in a complement.
#[test]
fn a_reason_never_names_a_blank_node() {
    let cases = [
        "_:x a [ a owl:Class ; owl:oneOf ( :i ) ] .",
        "_:x a [ a owl:Class ; owl:oneOf ( _:y ) ] .",
        "_:x a [ a owl:Class ; owl:complementOf owl:Nothing ] .",
    ];
    let mut blank = Vec::new();
    for case in cases {
        let store = store(&format!("{case}\n:b a :X ."));
        let text = told(&store, "SELECT ?x WHERE { ?x a :X }", ReadScope::All);
        eprintln!("=== {case}\n{text}");
        let reasons: Vec<&str> = text
            .lines()
            .filter(|line| line.trim_start().starts_with("reason") || line.contains("ql reason"))
            .collect();
        assert!(
            !reasons.is_empty(),
            "setup: {case} must give a reason:\n{text}"
        );
        blank.extend(
            (reasons.iter())
                .filter(|line| line.contains("_:"))
                .map(|line| format!("{case}: {line}")),
        );
    }
    assert!(blank.is_empty(), "reasons naming a blank node: {blank:#?}");
}

/// The reason lines of [`told`]'s text, raw.
fn reasons(text: &str) -> String {
    (text.lines())
        .filter(|line| line.contains("reason ["))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Spec (the blank rule, S1): an individual asserted into an expression with no class or
/// property of its own is told without naming any of the expression's members: which member
/// the schema read keeps follows the load order. Two members, loaded in either order, give the
/// reader the same reasons and the store the same undecided report, compared raw.
#[test]
fn a_term_free_expression_names_none_of_its_members() {
    let expression = "_:e a owl:Class ; owl:complementOf owl:Nothing .";
    let orders = [
        format!("{expression}\n:a a _:e .\n:z a _:e .\n:b a :X ."),
        format!(":z a _:e .\n:a a _:e .\n{expression}\n:b a :X ."),
    ];
    let seen: Vec<(String, String)> = (orders.iter())
        .map(|data| {
            let store = store(data);
            let text = told(&store, "SELECT ?x WHERE { ?x a :X }", ReadScope::All);
            eprintln!("=== {data}\n{text}");
            (reasons(&text), format!("{:?}", store.undecided_report()))
        })
        .collect();
    assert!(!seen[0].0.is_empty(), "setup: the read must give a reason");
    assert_eq!(seen[0], seen[1], "the two load orders tell differently");
    for member in ["<http://e/a>", "<http://e/z>"] {
        assert!(
            !seen[0].0.contains(member) && !seen[0].1.contains(member),
            "a member is named: {seen:?}"
        );
    }
}

/// Spec (the blank rule and the value order): where the reader leaves out or alters an axiom,
/// the reason writes its diagnostic's terms as the reader is told them, every blank node alike
/// at any depth, and is chosen by that text. Two broken lists with blank heads; two literals
/// where OWL's vocabulary takes none, plain, differing only by language or by direction; and
/// two triple terms two deep with blank nodes inside: each pair, loaded in either order, tells
/// the reader the same, compared raw, and names no blank node.
#[test]
fn a_left_out_axiom_is_told_by_value() {
    let cases = [
        (":A owl:unionOf _:bad1 .", ":B owl:unionOf _:bad2 ."),
        (
            ":a owl:onProperty \"left\" .",
            ":a owl:onProperty \"right\" .",
        ),
        (
            ":a owl:onProperty \"a\"@en .",
            ":a owl:onProperty \"a\"@fr .",
        ),
        (
            ":a owl:onProperty \"x\"@en--ltr .",
            ":a owl:onProperty \"x\"@en--rtl .",
        ),
        (
            ":a owl:onProperty <<( _:s1 :q <<( _:t1 :r \"one\" )>> )>> .",
            ":a owl:onProperty <<( _:s2 :q <<( _:t2 :r \"two\" )>> )>> .",
        ),
    ];
    let mut wrong = Vec::new();
    for (one, two) in cases {
        let orders = [
            format!("{one}\n{two}\n:x a :C ."),
            format!("{two}\n{one}\n:x a :C ."),
        ];
        let seen = orders.map(|data| {
            let text = told(&store(&data), "SELECT ?x WHERE { ?x a :C }", ReadScope::All);
            eprintln!("=== {data}\n{text}");
            reasons(&text)
        });
        assert!(
            seen[0].contains("leaves out or alters"),
            "setup: {one} {two} must leave an axiom out: {seen:?}"
        );
        if seen[0] != seen[1] {
            wrong.push(format!(
                "{one} {two}: the two load orders tell differently: {seen:?}"
            ));
        }
        if seen.iter().any(|s| s.contains("_:")) {
            wrong.push(format!(
                "{one} {two}: a reason names a blank node: {seen:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const DATA_PREFIXES: &str = "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
                             @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n";

const CLASSES: usize = 4;
const PROPERTIES: usize = 3;
const INDIVIDUALS: usize = 4;

/// `seed` varied by `NRESE_FUZZ_SEED` (a number) for sweeps over many seeds; without it, the
/// same cases on every run.
fn fuzz(seed: u64) -> u64 {
    let fuzz: u64 = std::env::var("NRESE_FUZZ_SEED")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    seed ^ fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// A small deterministic generator (the tests need no randomness crate).
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n as u64) as usize
    }

    /// `items` in a random order.
    fn shuffled<T: Clone>(&mut self, items: &[T]) -> Vec<T> {
        let mut out = items.to_vec();
        for i in (1..out.len()).rev() {
            out.swap(i, self.below(i + 1));
        }
        out
    }
}

/// An `owl:Restriction` on `property`, with `rest` its other property, written inline.
fn restriction(property: String, rest: &str) -> String {
    format!("[ a owl:Restriction ; owl:onProperty {property} ; {rest} ]")
}

/// One random statement over a fixed vocabulary, in Turtle: QL axioms and the outside-profile
/// ones a hazard names (universals, maximum cardinalities, unions, transitive and functional
/// properties, class assertions into expressions), the members of one expression with no
/// class or property (`_:free`), broken lists with blank heads (`_:bad0`, `_:bad1`), literals
/// where OWL's vocabulary takes none (plain, differing by language, by direction) and triple
/// terms two deep with blank nodes inside there, and classes every individual is in. Other
/// blank nodes are written inline.
fn statement(random: &mut Lcg) -> String {
    let c = |random: &mut Lcg| format!(":C{}", random.below(CLASSES));
    let p = |random: &mut Lcg| format!(":p{}", random.below(PROPERTIES));
    let a = |random: &mut Lcg| format!(":a{}", random.below(INDIVIDUALS));
    match random.below(19) {
        15 => {
            let language = ["en", "fr"][random.below(2)];
            format!("{} owl:onProperty \"a\"@{language} .", a(random))
        }
        16 => {
            let direction = ["ltr", "rtl"][random.below(2)];
            format!("{} owl:onProperty \"x\"@en--{direction} .", a(random))
        }
        17 => {
            let (n, m) = (random.below(2), random.below(2));
            format!(
                "{} owl:onProperty <<( _:s{n} :q <<( _:t{m} :r \"{n}\" )>> )>> .",
                a(random)
            )
        }
        18 => format!("owl:Thing rdfs:subClassOf {} .", c(random)),
        12 => format!(
            "{} a _:free .\n_:free a owl:Class ; owl:complementOf owl:Nothing .",
            a(random)
        ),
        13 => format!("{} owl:unionOf _:bad{} .", c(random), random.below(2)),
        14 => {
            let literal = ["left", "right"][random.below(2)];
            format!("{} owl:onProperty \"{literal}\" .", a(random))
        }
        0 => format!("{} rdfs:subClassOf {} .", c(random), c(random)),
        1 => {
            let (sub, p, f) = (c(random), p(random), c(random));
            let r = restriction(p, &format!("owl:someValuesFrom {f}"));
            format!("{sub} rdfs:subClassOf {r} .")
        }
        2 => {
            let (x, p, f) = (a(random), p(random), c(random));
            let r = restriction(p, &format!("owl:allValuesFrom {f}"));
            format!("{x} a {r} .")
        }
        3 => format!("{} a owl:TransitiveProperty .", p(random)),
        4 => format!("{} a owl:FunctionalProperty .", p(random)),
        5 => {
            let (sub, p, f) = (c(random), p(random), c(random));
            let r = restriction(p, &format!("owl:allValuesFrom {f}"));
            format!("{sub} rdfs:subClassOf {r} .")
        }
        6 => format!("{} a {} .", a(random), c(random)),
        7 => format!("{} {} {} .", a(random), p(random), a(random)),
        8 => format!("{} rdfs:subPropertyOf {} .", p(random), p(random)),
        9 => {
            let (sub, p) = (c(random), p(random));
            let r = restriction(p, "owl:maxCardinality \"1\"^^xsd:nonNegativeInteger");
            format!("{sub} rdfs:subClassOf {r} .")
        }
        10 => format!("{} owl:inverseOf {} .", p(random), p(random)),
        _ => {
            let (x, l, r) = (a(random), c(random), c(random));
            format!("{x} a [ a owl:Class ; owl:unionOf ( {l} {r} ) ] .")
        }
    }
}

/// Everything a reader of every graph is told of each query on the vocabulary (one class, two
/// classes by two variables, one property), and the store's undecided report: the reasons and
/// the report raw, where the blank rule allows no blank node; elsewhere (rows, EXPLAIN) blank
/// labels written `_:b`.
fn everything(store: &StoreService) -> String {
    let mut out = String::new();
    for i in 0..CLASSES {
        let query = format!("SELECT ?x WHERE {{ ?x a :C{i} }}");
        out += &told(store, &query, ReadScope::All);
    }
    for i in 1..CLASSES {
        let query = format!("SELECT ?x ?y WHERE {{ ?x a :C{} . ?y a :C{i} }}", i - 1);
        out += &told(store, &query, ReadScope::All);
    }
    for i in 0..PROPERTIES {
        let query = format!("SELECT ?x ?y WHERE {{ ?x :p{i} ?y }}");
        out += &told(store, &query, ReadScope::All);
    }
    out += &format!("undecided report: {:?}\n", store.undecided_report());
    (out.lines())
        .map(
            |line| match line.contains("reason [") || line.starts_with("undecided report") {
                true => format!("{line}\n"),
                false => stable(&format!("{line}\n")),
            },
        )
        .collect()
}

/// Spec (load-order invariance): a small store with QL and outside-profile axioms, its
/// statements loaded in three orders (as drawn, reversed, shuffled), tells a reader of every
/// graph the same rows, status, reasons, QL report and EXPLAIN, and gives the same undecided
/// report. Eight cases a seed; `NRESE_FUZZ_SEED` varies them. A differing case is reported with
/// its first differing line and the data of both orders.
#[test]
fn a_ql_store_tells_the_same_in_every_load_order() {
    let mut differ = Vec::new();
    for case in 1..=8u64 {
        let mut random = Lcg(fuzz(case));
        let count = 4 + random.below(6);
        let drawn: Vec<String> = (0..count).map(|_| statement(&mut random)).collect();
        let reversed: Vec<String> = drawn.iter().rev().cloned().collect();
        let shuffled = random.shuffled(&drawn);
        let orders = [
            ("as drawn", drawn),
            ("reversed", reversed),
            ("shuffled", shuffled),
        ];
        let seen: Vec<(&str, String, String)> = orders
            .iter()
            .map(|(name, order)| {
                let data = format!("{DATA_PREFIXES}{}", order.join("\n"));
                let text = everything(&store(&data));
                (*name, data, text)
            })
            .collect();
        let (first, first_data, first_text) = &seen[0];
        for (name, data, text) in &seen[1..] {
            if text == first_text {
                continue;
            }
            let line = (text.lines().zip(first_text.lines()))
                .find(|(a, b)| a != b)
                .map(|(a, b)| format!("{first}: {b}\n{name}: {a}"))
                .unwrap_or_else(|| "the texts differ in length".to_owned());
            differ.push(format!(
                "case {case}, {first} against {name}:\n{line}\n--- {first}:\n{first_data}\n\
                 --- {name}:\n{data}"
            ));
        }
    }
    for d in &differ {
        eprintln!("=== {d}\n");
    }
    assert!(
        differ.is_empty(),
        "{} orders differ:\n{}",
        differ.len(),
        differ.join("\n\n")
    );
}
