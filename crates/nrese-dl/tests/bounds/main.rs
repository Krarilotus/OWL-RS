//! The upper bound U1 (docs/design/owl2-dl.md §8, package 3.2), evaluated by the rule
//! reasoner and checked:
//!
//! - on PAGOdA's running example (Zhou et al., JAIR 2015, Table 2), against the bound the
//!   paper computes for it (Example 5.6);
//! - through its Notation3 form, which must give the same closure;
//! - with large at-least restrictions collapsed, against the full encoding;
//! - on fuzzed ontologies with ABoxes ([`fuzz`]): a clash-free U1 must be a model of the
//!   ontology (so it contains every certain answer), L ⊆ U1, and an L violation means a
//!   clash in U1;
//! - on the W3C OWL 2 test cases ([`w3c`]).

mod fuzz;
mod support;
mod w3c;

use std::collections::{BTreeSet, HashMap};

use nrese_dl::bounds::{Answer, AtomicQuery, Bounds, INVENTED_VALUE, Origin};
use nrese_rdf_io::RdfFormat;
use nrese_reasoner::{ir, rulesets::Ruleset};
use support::{Table, Triple};

const EX: &str = "http://example.org/kex#";

/// PAGOdA's running example `Kex` (Table 2) in OWL: rules (R1)–(R9) as axioms, facts
/// (D1)–(D15) as assertions.
const KEX: &str = r#"
@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
:Carnivore a owl:Class . :Mammal a owl:Class . :Herbivore a owl:Class .
:Folivore a owl:Class . :MeatEater a owl:Class . :Plant a owl:Class . :Leaf a owl:Class .
:eats a owl:ObjectProperty .
:Carnivore rdfs:subClassOf :Mammal .
:Herbivore rdfs:subClassOf :Mammal .
:Folivore owl:disjointWith :MeatEater .
:Herbivore rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :eats ; owl:allValuesFrom :Plant ] .
:Mammal rdfs:subClassOf [ a owl:Class ; owl:unionOf ( :Herbivore :MeatEater ) ] .
:MeatEater rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :eats ; owl:someValuesFrom :Herbivore ] .
:Mammal rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :eats ; owl:someValuesFrom owl:Thing ] .
:Folivore rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :eats ; owl:someValuesFrom :Leaf ] .
:Leaf rdfs:subClassOf :Plant .
:tiger a :Mammal . :lion a :Mammal . :python a :MeatEater . :python :eats :rabbit .
:rabbit a :Herbivore . :wolf a :Mammal . :wolf a :MeatEater . :wolf :eats :sheep .
:sheep a :Herbivore . :sheep :eats :grass . :howler a :Mammal . :howler a :Folivore .
:a_hare a :Mammal . :a_hare a :Folivore . :a_hare :eats :willow .
"#;

struct Example {
    table: Table,
    input: Vec<Triple>,
    program: nrese_dl::bounds::Program,
    lower: support::Closure,
    upper: support::Closure,
}

fn example(text: &str) -> Example {
    let mut table = Table::default();
    let input = table.parse(RdfFormat::Turtle, text.as_bytes());
    let (ontology, normalised) = support::read(&mut table, &input);
    let program = support::compile(&mut table, &ontology, &normalised);
    let lower = support::lower(&mut table, &input);
    let upper = support::upper(&mut table, &program, &input);
    Example {
        table,
        input,
        program,
        lower,
        upper,
    }
}

fn ex(table: &mut Table, local: &str) -> u64 {
    table.named(&format!("{EX}{local}"))
}

#[test]
fn normalised_assertions_keep_missing_memberships_clashes_and_original_sources() {
    use nrese_owl::{Axiom, ClassExpr, Concept};

    for contradictory in [false, true] {
        let mut text = String::from(
            r#"
@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
:C a owl:Class .
:b a :C .
:a a [ a owl:Class; owl:complementOf [ a owl:Class; owl:complementOf :C ] ] .
"#,
        );
        if contradictory {
            text.push_str(":a a [ a owl:Class; owl:complementOf :C ] .\n");
        }
        let mut table = Table::default();
        let input = table.parse(RdfFormat::Turtle, text.as_bytes());
        let (ontology, normalised) = support::read(&mut table, &input);
        let (a, b, c) = (
            ex(&mut table, "a"),
            ex(&mut table, "b"),
            ex(&mut table, "C"),
        );
        let source = ontology
            .axioms
            .iter()
            .position(|axiom| {
                matches!(axiom, Axiom::ClassAssertion(expr, individual)
                    if *individual == a
                        && matches!(ontology.classes.get(expr.0), ClassExpr::Not(inner)
                            if matches!(ontology.classes.get(inner.0), ClassExpr::Not(_))))
            })
            .unwrap();
        let ordinary_source = ontology
            .axioms
            .iter()
            .position(
                |axiom| matches!(axiom, Axiom::ClassAssertion(_, individual) if *individual == b),
            )
            .unwrap();
        assert!(
            normalised
                .facts
                .concepts
                .contains(&(Concept::Named(c), a, source))
        );
        let program = support::compile(&mut table, &ontology, &normalised);
        let missing = [a, program.names.rdf_type, c];
        let ordinary = [b, program.names.rdf_type, c];
        assert!(!input.contains(&missing));
        assert!(input.contains(&ordinary));
        let seeded: Vec<_> = program
            .facts
            .iter()
            .filter(|(fact, _)| *fact == missing)
            .collect();
        assert_eq!(
            seeded.len(),
            1,
            "seed the normalised membership exactly once"
        );
        assert_eq!(seeded[0].1.origin, Origin::Assertion);
        assert_eq!(seeded[0].1.sources, vec![vec![source]]);
        assert!(seeded[0].1.approximations.exact());
        assert!(
            program.facts.iter().all(|(fact, provenance)| {
                *fact != ordinary
                    && !provenance
                        .sources
                        .iter()
                        .flatten()
                        .any(|&s| s == ordinary_source)
            }),
            "ordinary named ABox facts and provenance must not be retained twice"
        );
        // Also retain the existing fresh-concept assertion path (the negative case).
        for &(concept, individual, source) in &normalised.facts.concepts {
            if let Concept::Fresh(q) = concept {
                let fact = [
                    individual,
                    program.names.rdf_type,
                    program.names.fresh[q as usize],
                ];
                assert!(program.facts.iter().any(|(f, p)| {
                    *f == fact && p.origin == Origin::Assertion && p.sources == vec![vec![source]]
                }));
            }
        }
        assert!(program.incomplete.is_empty());
        let upper = support::upper(&mut table, &program, &input);
        assert!(upper.facts.binary_search(&missing).is_ok());
        assert!(upper.facts.binary_search(&ordinary).is_ok());
        assert_eq!(
            upper.facts.iter().any(|t| t[1] == program.names.clash),
            contradictory
        );
    }
}

#[test]
fn pagoda_running_example_gives_the_papers_bound() {
    let mut e = example(KEX);
    assert!(e.program.incomplete.is_empty());
    let has = |e: &mut Example, s: &str, p: &str, o: &str| {
        let rdf_type = e.program.names.rdf_type;
        let s = ex(&mut e.table, s);
        let p = if p == "a" {
            rdf_type
        } else {
            ex(&mut e.table, p)
        };
        let o = ex(&mut e.table, o);
        e.upper.facts.binary_search(&[s, p, o]).is_ok()
    };
    // Certain answers (by hand, as in the paper's §3): all in U1.
    for (s, p, o) in [
        ("rabbit", "a", "Mammal"),
        ("howler", "a", "Herbivore"),
        ("a_hare", "a", "Herbivore"),
        ("grass", "a", "Plant"),
        ("willow", "a", "Plant"),
    ] {
        assert!(has(&mut e, s, p, o), "{s} {p} {o}");
    }
    // The clash of (R3) fires on howler and a_hare (Example 5.3), and U1 still answers.
    let clash = e.program.names.clash;
    let clashes: BTreeSet<String> = e
        .upper
        .facts
        .iter()
        .filter(|t| t[1] == clash)
        .map(|t| e.table.text(t[0]))
        .collect();
    assert_eq!(
        clashes,
        BTreeSet::from([format!("<{EX}a_hare>"), format!("<{EX}howler>")])
    );
    // q(x) = ∃y eats(x, y) ∧ Plant(y) over U1: Example 5.6's answers over named terms.
    let (eats, plant) = (ex(&mut e.table, "eats"), ex(&mut e.table, "Plant"));
    let rdf_type = e.program.names.rdf_type;
    let plants: BTreeSet<u64> = e
        .upper
        .facts
        .iter()
        .filter(|t| t[1] == rdf_type && t[2] == plant)
        .map(|t| t[0])
        .collect();
    let answers: BTreeSet<String> = e
        .upper
        .facts
        .iter()
        .filter(|t| t[1] == eats && plants.contains(&t[2]) && !e.program.is_internal(t[0]))
        .map(|t| e.table.text(t[0]).replace(EX, "").replace(['<', '>'], ""))
        .collect();
    let paper: BTreeSet<String> = [
        "tiger", "lion", "python", "rabbit", "wolf", "sheep", "howler", "a_hare",
    ]
    .map(str::to_owned)
    .into();
    assert_eq!(answers, paper);
    // L ⊆ U1, and the gap: Herbivore(howler) needs reasoning by cases.
    let bounds = Bounds::new(
        &e.program,
        &e.table,
        e.lower.facts.clone(),
        e.upper.facts.clone(),
    );
    assert_eq!(bounds.lower_not_in_upper(), Vec::<Triple>::new());
    let herbivore = ex(&mut e.table, "Herbivore");
    let howler = ex(&mut e.table, "howler");
    match bounds.answer(AtomicQuery::Instances(herbivore)) {
        Answer::Gap { candidates, .. } => {
            assert!(candidates.contains(&[howler, rdf_type, herbivore]))
        }
        Answer::Exact(_) | Answer::Unbounded(_) => panic!("Herbivore(howler) is not in L"),
    }
    let grass = ex(&mut e.table, "grass");
    assert_eq!(
        bounds.answer(AtomicQuery::Fact([grass, rdf_type, plant])),
        Answer::Exact(vec![[grass, rdf_type, plant]])
    );
    // Provenance: every clause rule names its source axioms.
    assert!(e.program.rules.iter().all(|r| match r.provenance.origin {
        Origin::Clause(_) | Origin::Chain | Origin::Key | Origin::Skolem | Origin::Assertion => {
            !r.provenance.sources.is_empty()
        }
        Origin::Thing | Origin::Equality | Origin::Nominal | Origin::Builtin => true,
    }));
}

#[test]
fn the_n3_form_gives_the_same_closure() {
    let mut e = example(KEX);
    // U1's own terms have no IRI: written as they are, the text would be no N3.
    let raw = e.program.to_n3(&|t| e.table.text(t));
    assert!(
        matches!(raw, Err(nrese_dl::bounds::RenderError::OwnTerm { .. })),
        "{raw:?}"
    );
    let copied = assert_n3_round_trip(&mut e);
    // support::upper (what the other tests read) gives the same answers.
    let program = &e.program;
    let answers = |facts: &[Triple]| -> Vec<Triple> {
        facts
            .iter()
            .filter(|t| !program.is_internal(t[0]) && !program.is_internal(t[2]))
            .copied()
            .collect()
    };
    assert_eq!(answers(&copied), answers(&e.upper.facts));
}

/// The export names U1's own terms apart from every input term, whatever IRIs the input
/// holds: an individual `b` spelled as an earlier export named the Skolem constant of
/// `A ⊑ ∃r.B` stays apart from that constant, so the text doesn't make `b` a `B`, nor
/// derive the clash of `B` and `C`.
#[test]
fn the_n3_form_names_own_terms_apart_from_the_input() {
    let text = |b: &str| {
        format!(
            r#"
@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
:A a owl:Class . :B a owl:Class . :C a owl:Class . :r a owl:ObjectProperty .
:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :B ] .
:B owl:disjointWith :C .
:a a :A .
<{b}> a :C .
"#
        )
    };
    let mut first = example(&text(&format!("{EX}b")));
    let (a, r) = (ex(&mut first.table, "a"), ex(&mut first.table, "r"));
    let skolem = first
        .upper
        .facts
        .iter()
        .find(|f| f[0] == a && f[1] == r && first.program.is_internal(f[2]))
        .expect("a's r-successor is U1's constant")[2];
    let alias = first.table.own_iris(&first.program)[&skolem].clone();
    // The same ontology, b spelled as that name: the terms keep their ids.
    let mut e = example(&text(&alias));
    let b = e.table.named(&alias);
    assert_eq!(b, ex(&mut first.table, "b"));
    assert!(e.program.is_internal(skolem) && !e.program.is_internal(b));
    let copied = assert_n3_round_trip(&mut e);
    let (rdf_type, class_b) = (e.program.names.rdf_type, ex(&mut e.table, "B"));
    assert!(!copied.contains(&[b, rdf_type, class_b]));
}

/// U1 through its Notation3 export, named as the bounds example names it
/// ([`Table::own_iris`]), and read back as a reader of the text would: over the input's
/// terms, so a name the input holds is that term. Only the export's names the input
/// doesn't hold are then decoded to U1's terms. The text's facts must be U1's, and its
/// closure U1's closure by the same engine, which this returns.
fn assert_n3_round_trip(e: &mut Example) -> Vec<Triple> {
    let own = e.table.own_iris(&e.program);
    let text = {
        let table = &e.table;
        let term = |t| {
            own.get(&t)
                .map_or_else(|| table.text(t), |iri| format!("<{iri}>"))
        };
        e.program.to_n3(&term).expect("no blank nodes")
    };
    let held = e.table.terms.len() as u64;
    let n3 = nrese_reasoner::n3::compile("u1", &text, &mut e.table).expect("U1 is valid N3");
    let names: HashMap<u64, u64> = (own.iter())
        .map(|(&t, iri)| (e.table.named(iri), t))
        .filter(|&(read, _)| read >= held)
        .collect();
    let decode = |facts: &[Triple]| -> Vec<Triple> {
        let mut out: Vec<Triple> = (facts.iter())
            .map(|f| f.map(|x| names.get(&x).copied().unwrap_or(x)))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    };
    let upper_input = support::upper_input(&e.program, &e.input);
    let mut input = e.input.clone();
    input.extend(n3.facts);
    assert_eq!(decode(&input), upper_input);
    let from_n3 = support::upper_copied(&mut e.table, &n3.rules, &input);
    let rules = support::reasoner_rules(&e.program);
    let copied = support::upper_copied(&mut e.table, &rules, &upper_input);
    assert_eq!(decode(&from_n3), copied);
    copied
}

/// `≥ n` collapsed to two constants keeps every answer and every clash of the full
/// encoding (the homomorphism and symmetry argument of `bounds::upper`'s docs).
#[test]
fn collapsed_at_least_keeps_answers_and_clashes() {
    let prefix = r#"
@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
:A a owl:Class . :B a owl:Class . :C a owl:Class . :D a owl:Class .
:r a owl:ObjectProperty . :s a owl:ObjectProperty .
:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ;
    owl:minQualifiedCardinality "5"^^xsd:nonNegativeInteger ; owl:onClass :B ] .
:B rdfs:subClassOf :C , [ a owl:Restriction ; owl:onProperty :s ; owl:hasValue :o ] .
:r rdfs:range :D .
:a a :A . :a :r :b .
"#;
    let cases = [
        ("consistent", ""),
        (
            "at-most atom",
            ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; \
             owl:maxQualifiedCardinality \"3\"^^xsd:nonNegativeInteger ; owl:onClass :B ] .",
        ),
        ("functional", ":r a owl:FunctionalProperty ."),
        (
            "at-most above n",
            ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; \
             owl:maxQualifiedCardinality \"7\"^^xsd:nonNegativeInteger ; owl:onClass :B ] .",
        ),
        ("inverse functional", ":s a owl:InverseFunctionalProperty ."),
    ];
    for (name, extra) in cases {
        let text = format!("{prefix}{extra}\n");
        let mut table = Table::default();
        let input = table.parse(RdfFormat::Turtle, text.as_bytes());
        let (ontology, normalised) = support::read(&mut table, &input);
        let full = support::compile(&mut table, &ontology, &normalised);
        let options = nrese_dl::bounds::Options { max_skolems: 2 };
        let collapsed = support::compile_with(&mut table, &ontology, &normalised, options);
        assert!(
            !full
                .rules
                .iter()
                .any(|r| r.provenance.approximations.collapsed)
        );
        assert!(
            collapsed
                .rules
                .iter()
                .any(|r| r.provenance.approximations.collapsed)
        );
        let answers = |program: &nrese_dl::bounds::Program, table: &mut Table| {
            let closure = support::upper(table, program, &input);
            let clash = closure.facts.iter().any(|t| t[1] == program.names.clash);
            let named: BTreeSet<Triple> = closure
                .facts
                .into_iter()
                .filter(|t| !t.iter().any(|&x| program.is_internal(x)))
                .collect();
            (named, clash)
        };
        let (full_answers, full_clash) = answers(&full, &mut table);
        let (collapsed_answers, collapsed_clash) = answers(&collapsed, &mut table);
        let lost: Vec<_> = full_answers.difference(&collapsed_answers).collect();
        assert!(lost.is_empty(), "{name}: the collapse lost {lost:?}");
        assert!(
            !full_clash || collapsed_clash,
            "{name}: the collapse lost the clash"
        );
        let expect_clash = name != "consistent";
        assert_eq!(full_clash, expect_clash, "{name}");
    }
}

#[test]
fn chains_nominals_cardinalities_and_keys() {
    let text = r#"
@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
:A a owl:Class . :B a owl:Class . :C a owl:Class . :D a owl:Class .
:r a owl:ObjectProperty . :s a owl:ObjectProperty . :t a owl:ObjectProperty .
:f a owl:ObjectProperty , owl:FunctionalProperty . :k a owl:DatatypeProperty .
:t a owl:TransitiveProperty .
:t owl:propertyChainAxiom ( :r :s ) .
:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:hasValue :o ] .
:B rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :f ; owl:maxCardinality "1"^^xsd:nonNegativeInteger ] .
:C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:minCardinality "2"^^xsd:nonNegativeInteger ] .
:D owl:hasKey ( :k ) .
:a a :A . :o :s :p . :p :t :q .
:b :f :c1 . :b :f :c2 .
:d1 a :D . :d2 a :D . :d1 :k "7"^^xsd:integer . :d2 :k "7"^^xsd:integer .
:e a :C .
"#;
    let mut e = example(text);
    let rdf_type = e.program.names.rdf_type;
    let same = e.program.names.same_as;
    let (r, t) = (ex(&mut e.table, "r"), ex(&mut e.table, "t"));
    let mut has = |s: &str, p: u64, o: &str| {
        let (s, o) = (ex(&mut e.table, s), ex(&mut e.table, o));
        e.upper.facts.binary_search(&[s, p, o]).is_ok()
    };
    // A ⊑ ∃r.{o} with the nominal; the chain r∘s ⊑ t; t transitive.
    assert!(has("a", r, "o"));
    assert!(has("a", t, "p"));
    assert!(has("a", t, "q"));
    // Functional: the two successors are equal; the key equates d1 and d2.
    assert!(has("c1", same, "c2"));
    assert!(has("d1", same, "d2"));
    // ≥ 2 s at e: two Skolem constants, distinct, no clash.
    let _ = rdf_type;
    let s = ex(&mut e.table, "s");
    let e_ = ex(&mut e.table, "e");
    let successors = e
        .upper
        .facts
        .iter()
        .filter(|f| f[0] == e_ && f[1] == s)
        .count();
    assert_eq!(successors, 2);
    assert!(!e.upper.facts.iter().any(|f| f[1] == e.program.names.clash));
    // The key is a rule of U1: covered, so U1 bounds every answer.
    assert!(
        e.program.incomplete.is_empty(),
        "{:?}",
        e.program.incomplete
    );
}

/// A key over `owl:topObjectProperty` (review A-1704): named `a`, `b` in `K` share a named
/// value (`a` itself) by the universal property, so the key makes them equal (OWL 2 Direct
/// Semantics, §2.3.5) and `b : A` follows; with `a ≠ b` asserted, there is no model.
#[test]
fn a_key_over_the_universal_property_equates() {
    for different in [false, true] {
        let mut text = String::from(
            r#"
@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
:K a owl:Class . :A a owl:Class .
:a a owl:NamedIndividual . :b a owl:NamedIndividual .
:K owl:hasKey ( owl:topObjectProperty ) .
:a a :K , :A . :b a :K .
"#,
        );
        if different {
            text.push_str(":a owl:differentFrom :b .\n");
        }
        let mut e = example(&text);
        let clash = e.upper.facts.iter().any(|f| f[1] == e.program.names.clash);
        if different {
            assert!(clash, "a ≠ b against the key");
        } else {
            let (b, a) = (ex(&mut e.table, "b"), ex(&mut e.table, "A"));
            let fact = [b, e.program.names.rdf_type, a];
            assert!(e.upper.facts.binary_search(&fact).is_ok(), "b : A");
        }
    }
}

/// A key of no property makes every named member of its class one (OWL 2 Direct Semantics,
/// §2.3.5), which U1 doesn't compile: it marks the key not compiled, so it proves no
/// consistency over it, here against `a ≠ b`. The reader leaves such a key out of the source
/// (*Structural Specification* §9.5), so it is given to U1 past the reader.
#[test]
fn u1_proves_no_consistency_over_a_key_it_did_not_compile() {
    use nrese_owl::{Axiom, ClassExpr, ExprId};
    let mut table = Table::default();
    let input = table.parse(
        RdfFormat::Turtle,
        b"@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
:K a owl:Class . :a a owl:NamedIndividual , :K . :b a owl:NamedIndividual , :K .
:a owl:differentFrom :b .",
    );
    let (mut ontology, _) = support::read(&mut table, &input);
    let k = ex(&mut table, "K");
    let class = ExprId(ontology.classes.intern(ClassExpr::Class(k)));
    ontology
        .axioms
        .push(Axiom::HasKey(class, Vec::new(), Vec::new()));
    ontology.sources.push(Vec::new());
    let normalised = nrese_owl::normalise(&ontology);
    let program = support::compile(&mut table, &ontology, &normalised);
    let upper = support::upper(&mut table, &program, &input);
    let clash = upper.facts.iter().any(|f| f[1] == program.names.clash);
    assert!(
        clash || !program.proves_consistency(|_| true),
        "proved consistent; incomplete {:?}",
        program.incomplete
    );
}

/// U1 proves an ontology consistent only where it has a model. Without one:
/// - a data existential over a defined datatype with no value (review A-1705): `xsd:string`
///   and `xsd:integer` have disjoint value spaces (OWL 2 Structural Specification, §4), so
///   `D` is empty and `a : A` has no `d` value in it;
/// - a TBox alone, `⊤ ⊑ A ⊑ ⊥` (review A-1703): the domain is never empty (OWL 2 Direct
///   Semantics, §2.2), so its element is in `A`, which has none;
/// - a value a defined datatype forces (`D ≡ {0}`) that a negative assertion excludes, or
///   that a key shares with an individual in a disjoint class (Direct Semantics, §2.3.5);
///   also where the negative assertion is on a super-property, which has the value too, or
///   on a property the value reaches through inverses, which the reader accepts on data
///   properties outside OWL 2 DL (`d⁻ = r`, `r⁻ = q`: `q` = `d`; F1's review, W1).
///
/// With one, the proof stands: a defined datatype with values (`xsd:integer[≥ 0]`, PR #30),
/// a datatype in the OWL 2 map (§4), one outside it whose values XML Schema or RDF gives (it has
/// at least one, whatever the map says of it), and the forced value where the negative
/// assertion or the key is on another property (PR #30). Not where a model may have no value
/// for the datatype: a name nothing defines, `xsd:error`, which has none, `xsd:NOTATION` and
/// `xsd:ENTITY`, whose values a schema declares, and the type of complex content `xsd:anyType`.
/// Nor where an axiom names a datatype of XML Schema or RDF whose impossible literals nothing
/// notices (`rdf:JSON`): the data may hold one.
#[test]
fn a_proof_of_consistency_needs_a_model() {
    let data = ":A a owl:Class . :d a owl:DatatypeProperty . :q a owl:DatatypeProperty . \
                :a a :A .";
    let some = |range: &str| {
        format!(
            "{data} :A rdfs:subClassOf \
             [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom {range} ] ."
        )
    };
    let defined = |definition: &str| {
        format!(
            "{} :D a rdfs:Datatype ; owl:equivalentClass [ a rdfs:Datatype ; {definition} ] .",
            some(":D")
        )
    };
    let zero = defined("owl:oneOf ( \"0\"^^xsd:integer )");
    let not_zero = |property: &str| {
        format!(
            "{zero} [] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; \
             owl:assertionProperty {property} ; owl:targetValue \"0\"^^xsd:integer ."
        )
    };
    let key = |property: &str| {
        format!(
            "{zero} owl:Thing owl:hasKey ( {property} ) . :B a owl:Class ; \
             owl:disjointWith :A . :b a :B ; {property} \"0\"^^xsd:integer ."
        )
    };
    let cases = [
        (
            "an empty defined datatype",
            defined("owl:intersectionOf ( xsd:string xsd:integer )"),
            false,
        ),
        (
            "a forced value a negative assertion excludes",
            not_zero(":d"),
            false,
        ),
        ("a forced value a key shares", key(":d"), false),
        (
            "a forced value a negative assertion on a super-property excludes",
            format!("{} :d rdfs:subPropertyOf :q .", not_zero(":q")),
            false,
        ),
        (
            "a forced value a negative assertion through inverses excludes",
            format!(
                "{} :r a owl:ObjectProperty . :d owl:inverseOf :r . :r owl:inverseOf :q .",
                not_zero(":q")
            ),
            false,
        ),
        (
            "a negative assertion on another property",
            not_zero(":q"),
            true,
        ),
        ("a key on another property", key(":q"), true),
        (
            "a TBox alone",
            ":A a owl:Class . owl:Thing rdfs:subClassOf :A . :A rdfs:subClassOf owl:Nothing ."
                .to_owned(),
            false,
        ),
        (
            "an inhabited defined datatype",
            defined(
                "owl:onDatatype xsd:integer ; \
                 owl:withRestrictions ( [ xsd:minInclusive \"0\"^^xsd:integer ] )",
            ),
            true,
        ),
        ("a datatype outside the map", some("xsd:date"), true),
        ("a datatype nothing defines", some(":T"), false),
        (
            "a datatype nothing defines or uses",
            format!("{data} :T a rdfs:Datatype ."),
            true,
        ),
        ("a datatype without values", some("xsd:error"), false),
        ("notations", some("xsd:NOTATION"), false),
        ("an entity", some("xsd:ENTITY"), false),
        ("entities", some("xsd:ENTITIES"), false),
        ("the type of any content", some("xsd:anyType"), false),
        (
            "JSON, whose literals aren't judged",
            some("rdf:JSON"),
            false,
        ),
        (
            "a name of JSON alone",
            format!("{data} rdf:JSON a rdfs:Datatype ."),
            false,
        ),
        (
            "a name of XML Schema's nothing defines",
            format!("{data} xsd:datetime a rdfs:Datatype ."),
            false,
        ),
        (
            "a date and a datatype nothing defines",
            format!("{} :q rdfs:range :T .", some("xsd:date")),
            false,
        ),
        (
            "two dates",
            format!(
                "{data} :A rdfs:subClassOf [ a owl:Restriction ; \
             owl:onProperty :d ; owl:minQualifiedCardinality \"2\"^^xsd:nonNegativeInteger ; \
             owl:onDataRange xsd:date ] ."
            ),
            false,
        ),
        (
            "a date a negative assertion may exclude",
            format!(
                "{} [] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; \
                 owl:assertionProperty :d ; owl:targetValue \"2001-01-01\"^^xsd:date .",
                some("xsd:date")
            ),
            false,
        ),
        // Every value of the map, and no date: `:a`'s value has no place.
        (
            "a date where the property's range is every datatype of the map",
            format!(
                "{} :d rdfs:range [ a rdfs:Datatype ; owl:unionOf ( owl:real xsd:float \
                 xsd:double rdf:PlainLiteral xsd:boolean xsd:hexBinary xsd:base64Binary \
                 xsd:anyURI xsd:dateTime rdf:XMLLiteral ) ] .",
                some("xsd:date")
            ),
            false,
        ),
        (
            "a date where the property's range is every value",
            format!("{} :d rdfs:range rdfs:Literal .", some("xsd:date")),
            true,
        ),
        (
            "a date where the property's range is a datatype defined as every value",
            format!(
                "{} :V a rdfs:Datatype ; owl:equivalentClass rdfs:Literal . \
                 :W a rdfs:Datatype ; owl:equivalentClass :V . :d rdfs:range :W .",
                some("xsd:date")
            ),
            true,
        ),
        (
            "a date where the property's range is a union with a datatype defined as every value",
            format!(
                "{} :V a rdfs:Datatype ; owl:equivalentClass rdfs:Literal . \
                 :d rdfs:range [ a rdfs:Datatype ; owl:unionOf ( xsd:string :V ) ] .",
                some("xsd:date")
            ),
            true,
        ),
        (
            "a date where the property's range is a datatype defined as a union with itself",
            format!(
                "{} :V a rdfs:Datatype ; owl:equivalentClass \
                 [ a rdfs:Datatype ; owl:unionOf ( xsd:string :V ) ] . :d rdfs:range :V .",
                some("xsd:date")
            ),
            false,
        ),
        (
            "a date where the property's range is a datatype defined by itself",
            format!(
                "{} :V a rdfs:Datatype ; owl:equivalentClass :W . \
                 :W a rdfs:Datatype ; owl:equivalentClass :V . :d rdfs:range :W .",
                some("xsd:date")
            ),
            false,
        ),
        ("a datatype in the map", some("xsd:dateTime"), true),
        // `xsd:boolean` has two values, so three distinct ones can't exist.
        (
            "three values of a datatype that has two",
            format!(
                "{data} :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; \
                 owl:minQualifiedCardinality \"3\"^^xsd:nonNegativeInteger ; \
                 owl:onDataRange xsd:boolean ] ."
            ),
            false,
        ),
        // Two different individuals have a model: a difference is no clash.
        (
            "a difference between two individuals",
            format!("{data} :b a owl:Thing . :a owl:differentFrom :b ."),
            true,
        ),
    ];
    let mut wrong = Vec::new();
    for (name, axioms, proved) in cases {
        let e = example(&format!(
            "@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
{axioms}"
        ));
        let clash = e.upper.facts.iter().any(|f| f[1] == e.program.names.clash);
        if (!clash && e.program.proves_consistency(|_| true)) != proved {
            let unchecked = &e.program.unchecked;
            wrong.push(format!(
                "{name}: proved {}, clash {clash}, unchecked {unchecked:?}",
                !proved
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// XML Schema 1.1 and RDF 1.1/1.2 give each of these datatypes outside the OWL 2 map at least one
/// value, so a class whose members have some value of it has a model. `xsd:anySimpleType` and
/// `xsd:anyAtomicType` have values too, but an impossible literal of theirs isn't noticed.
#[test]
fn each_datatype_with_values_outside_the_map_keeps_the_proof_of_consistency() {
    let mut wrong = Vec::new();
    for datatype in "xsd:date xsd:time xsd:gYearMonth xsd:gYear xsd:gMonthDay xsd:gDay xsd:gMonth \
        xsd:duration xsd:yearMonthDuration xsd:dayTimeDuration xsd:ID xsd:IDREF xsd:IDREFS \
        xsd:NMTOKENS xsd:QName rdf:HTML rdf:langString"
        .split_whitespace()
    {
        let e = example(&format!(
            "@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
:A a owl:Class . :d a owl:DatatypeProperty . :a a :A .
:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom {datatype} ] ."
        ));
        if !e.program.proves_consistency(|_| true) {
            wrong.push(datatype);
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// A value U1 invents makes its answers incomplete, not its proof of consistency: the
/// invented value removes no atom, and whatever could fix it is unchecked. So `A ⊑
/// ∃d.xsd:dateTime`, `a : A` (a model gives `a` any `dateTime`) is proved consistent, with
/// the existential's axiom in `incomplete` for that reason alone.
#[test]
fn an_invented_data_value_alone_keeps_the_proof_of_consistency() {
    let e = example(
        "@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
:A a owl:Class . :d a owl:DatatypeProperty . :a a :A .
:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:dateTime ] .",
    );
    let incomplete = &e.program.incomplete;
    assert!(!incomplete.is_empty(), "U1 invents a value");
    assert!(
        incomplete.iter().all(|&(_, why)| why == INVENTED_VALUE),
        "{incomplete:?}"
    );
    assert!(!e.upper.facts.iter().any(|f| f[1] == e.program.names.clash));
    assert!(
        e.program.proves_consistency(|_| true),
        "{:?}",
        e.program.unchecked
    );
}

/// Where U1 doesn't contain every certain answer, the bounds' answer is never exact. A key
/// over a value a singleton range fixes: `a`'s `d`-value is `"fixed"`, `b`'s too, so the key
/// makes `a = b` and `a : C2`; U1 invents `a`'s value, so it holds `C2(b)` alone, as L does.
#[test]
fn an_answer_u1_does_not_bound_is_never_exact() {
    let mut e = example(
        "@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
:C0 a owl:Class . :C1 a owl:Class . :C2 a owl:Class . :d a owl:DatatypeProperty .
:C0 rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:string ] .
:d rdfs:range [ a rdfs:Datatype ; owl:oneOf ( \"fixed\" ) ] .
:C1 owl:hasKey ( :d ) . :a a :C0 , :C1 . :b a :C1 , :C2 ; :d \"fixed\" .",
    );
    let lower = e.lower.facts.clone();
    let bounds = Bounds::new(&e.program, &e.table, lower, e.upper.facts.clone());
    let (b, c2) = (ex(&mut e.table, "b"), ex(&mut e.table, "C2"));
    let rdf_type = e.program.names.rdf_type;
    assert_eq!(
        bounds.answer(AtomicQuery::Instances(c2)),
        Answer::Unbounded(vec![[b, rdf_type, c2]])
    );
}

/// U1's equality rules are OWL 2 RL's that conclude facts, as the reasoner's ruleset states
/// them, rule for rule: `bounds::upper` writes the five out a second time, and the
/// reasoner's equality module stands in for exactly those.
#[test]
fn the_equality_rules_are_owl_2_rls() {
    let mut e = example(KEX);
    let rl = Ruleset::Owl2Rl.rules(&mut e.table).expect("it parses");
    let facts = |r: &ir::Rule| r.name.starts_with("eq-") && r.head != ir::Head::Inconsistent;
    let five = |rules: Vec<ir::Rule>| rules.into_iter().filter(facts).collect::<Vec<_>>();
    assert_eq!(five(support::reasoner_rules(&e.program)), five(rl));
}

/// The union of every datatype of the OWL 2 datatype map, one per family of values: it holds
/// every value the map has, and no value outside it.
const EVERY_DATATYPE_OF_THE_MAP: &str = "[ a rdfs:Datatype ; owl:unionOf ( owl:real xsd:float \
     xsd:double rdf:PlainLiteral xsd:boolean xsd:hexBinary xsd:base64Binary xsd:anyURI \
     xsd:dateTime rdf:XMLLiteral ) ]";

/// Whether the bounds of `e` prove its ontology consistent: U1 over its input, with what the
/// program checks and what the closure holds.
fn upper_proves_consistency(e: &Example) -> bool {
    Bounds::new(
        &e.program,
        &e.table,
        e.lower.facts.clone(),
        e.upper.facts.clone(),
    )
    .consistent()
}

/// An example over `axioms`, with the prefixes the tests below use.
fn with_prefixes(axioms: &str) -> Example {
    example(&format!(
        "@prefix : <http://example.org/kex#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
{axioms}"
    ))
}

/// The data domain may hold values outside every datatype of the map (OWL 2 Direct
/// Semantics §2.2: `rdfs:Literal` is the whole data domain, each datatype a part of it), so
/// `A ⊑ ∃p.¬M`, with `M` every datatype of the map, has a model: `a`'s `p`-value is such a
/// value, and `p`'s domain makes `a` a `C`. The bounds never answer `C`'s instances exactly
/// without `a`. `∃p.¬rdfs:Literal` has no value at all: there U1 derives a clash at `a`.
#[test]
fn an_existential_outside_every_datatype_of_the_map_never_answers_its_domain_exactly() {
    let some = |range: &str| {
        with_prefixes(&format!(
            ":A a owl:Class . :C a owl:Class . :p a owl:DatatypeProperty ; rdfs:domain :C . \
             :a a :A . :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
             owl:someValuesFrom [ a rdfs:Datatype ; owl:datatypeComplementOf {range} ] ] ."
        ))
    };
    let mut e = some(EVERY_DATATYPE_OF_THE_MAP);
    let (a, c) = (ex(&mut e.table, "a"), ex(&mut e.table, "C"));
    let bounds = Bounds::new(
        &e.program,
        &e.table,
        e.lower.facts.clone(),
        e.upper.facts.clone(),
    );
    let answer = bounds.answer(AtomicQuery::Instances(c));
    assert!(
        !matches!(&answer, Answer::Exact(found) if !found.iter().any(|t| t[0] == a)),
        "the instances of C answered exactly without a: {answer:?}"
    );
    let mut none = some("rdfs:Literal");
    let a = ex(&mut none.table, "a");
    let clash = none.program.names.clash;
    assert!(
        none.upper.facts.iter().any(|f| f[0] == a && f[1] == clash),
        "no clash at a over the complement of rdfs:Literal"
    );
}

/// A range that holds every value of the datatype map may still miss the value of a literal
/// of a datatype outside the map (`"x"^^:T`, `:T` defined nowhere): under some map that value
/// is outside every datatype of this one. So U1 doesn't prove `range(p) = M`, `p(a, "x"^^:T)`
/// consistent. `rdfs:Literal` holds every value under every map: as a range it tests nothing,
/// and U1 proves the same assertion consistent.
#[test]
fn a_range_holding_every_value_of_the_map_still_tests_a_literal_outside_it() {
    let mut wrong = Vec::new();
    for (name, range, proved) in [
        (
            "every datatype of the map",
            EVERY_DATATYPE_OF_THE_MAP,
            false,
        ),
        ("rdfs:Literal", "rdfs:Literal", true),
    ] {
        let e = with_prefixes(&format!(
            ":p a owl:DatatypeProperty ; rdfs:range {range} . :a :p \"x\"^^:T ."
        ));
        let clash = e.upper.facts.iter().any(|f| f[1] == e.program.names.clash);
        let got = upper_proves_consistency(&e);
        if got != proved {
            wrong.push(format!(
                "{name}: proved {got}, clash {clash}, unchecked {:?}, incomplete {:?}",
                e.program.unchecked, e.program.incomplete
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A subproperty's values are its super-property's too, so where a key compares the values of
/// `:id`, U1 compares those written on `:id2 ⊑ :id` as well (and reads them by value): its
/// compared predicates name both, and a property no key reaches stays uncompared.
#[test]
fn a_key_compares_the_values_of_every_subproperty_of_its_property() {
    let mut e = with_prefixes(
        ":K a owl:Class ; owl:hasKey ( :id ) . :id a owl:DatatypeProperty . \
         :id2 a owl:DatatypeProperty ; rdfs:subPropertyOf :id . \
         :id3 a owl:DatatypeProperty ; rdfs:subPropertyOf :id2 . \
         :name a owl:DatatypeProperty . \
         :a a :K ; :id3 \"07\"^^xsd:integer ; :name \"a\" . :b a :K ; :id \"7\"^^xsd:integer .",
    );
    let compared = e.program.compared_predicates().clone();
    let mut missing = Vec::new();
    for local in ["id", "id2", "id3"] {
        if !compared.contains(&ex(&mut e.table, local)) {
            missing.push(local);
        }
    }
    assert!(missing.is_empty(), "not compared: {missing:?}");
    assert!(
        !compared.contains(&ex(&mut e.table, "name")),
        "a property no key reaches is compared"
    );
}

/// Equal data values written two ways are one value, and a key compares its values by value
/// (OWL 2 Direct Semantics §2.3.5): `"07"` written on `:id3 ⊑ :id2 ⊑ :id` and `"7"` on `:id`,
/// both `xsd:integer`, give `a` and `b` one `:id` value, so the key makes them one individual
/// and `b` an `E`. Bounds over closures that keep the two literals apart, as `Bounds::new`
/// gets them here (each literal its own term), never answer `E`'s instances exactly without
/// `b`, and with `a owl:differentFrom b`, which has no model, never prove the ontology
/// consistent.
#[test]
fn bounds_over_literals_kept_apart_never_decide_what_a_key_over_equal_values_entails() {
    let key = ":K a owl:Class ; owl:hasKey ( :id ) . :id a owl:DatatypeProperty . \
         :id2 a owl:DatatypeProperty ; rdfs:subPropertyOf :id . \
         :id3 a owl:DatatypeProperty ; rdfs:subPropertyOf :id2 . :E a owl:Class . \
         :a a owl:NamedIndividual , :K , :E ; :id3 \"07\"^^xsd:integer . \
         :b a owl:NamedIndividual , :K ; :id \"7\"^^xsd:integer .";
    let bounds = |e: &Example| {
        Bounds::new(
            &e.program,
            &e.table,
            e.lower.facts.clone(),
            e.upper.facts.clone(),
        )
    };
    let mut wrong = Vec::new();
    let mut e = with_prefixes(key);
    let (b, class) = (ex(&mut e.table, "b"), ex(&mut e.table, "E"));
    if let Answer::Exact(found) = bounds(&e).answer(AtomicQuery::Instances(class))
        && !found.iter().any(|t| t[0] == b)
    {
        wrong.push(format!(
            "E's instances answered exactly without b: {found:?}"
        ));
    }
    let different = with_prefixes(&format!("{key} :a owl:differentFrom :b ."));
    if bounds(&different).consistent() {
        wrong.push("proved consistent with a owl:differentFrom b".to_owned());
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A valid literal of a datatype of the map has its value there however large it is:
/// `"1"` followed by forty zeros, as `xsd:integer`, is an integer, so it is in every
/// datatype of the map's union `M`. A range `M` therefore holds every value `p` has here,
/// and U1 proves `range(p) = M` with `p(a, 5)` consistent, with `p(a, that integer)` too,
/// and with that integer on another property `q` while `p` has no value at all.
#[test]
fn a_range_of_every_datatype_of_the_map_proves_its_own_values_consistent() {
    let large = "\"10000000000000000000000000000000000000000\"^^xsd:integer";
    let mut wrong = Vec::new();
    for (name, assertion) in [
        ("a small integer on p", ":a :p 5 .".to_owned()),
        ("a large integer on p", format!(":a :p {large} .")),
        (
            "a large integer on another property",
            format!(":q a owl:DatatypeProperty . :a :q {large} ."),
        ),
    ] {
        let e = with_prefixes(&format!(
            ":p a owl:DatatypeProperty ; rdfs:range {EVERY_DATATYPE_OF_THE_MAP} . {assertion}"
        ));
        let clash = e.upper.facts.iter().any(|f| f[1] == e.program.names.clash);
        if !upper_proves_consistency(&e) {
            wrong.push(format!(
                "{name}: not proved, clash {clash}, unchecked {:?}, incomplete {:?}",
                e.program.unchecked, e.program.incomplete
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A range `M` of every datatype of the map fails only for a value outside the map, wherever
/// that value comes from, and U1 drops the range: a literal of a datatype outside the map on
/// `q ⊑ p` reaches `p` through the subproperty, so the bounds don't prove it consistent;
/// `A ⊑ ∃p.rdfs:Literal` can take a value of the map, which `M` holds: proved. Under the range
/// `rdfs:Literal`, which holds every value, both are proved, so a cell that isn't fails for its
/// range. `:T` stays undeclared: the reader reads a datatype outside the map with no definition
/// as outside OWL 2 DL ("undefined datatype"), and then nothing is proved. So `A ⊑ ∃p.:T`, which
/// may need a value outside the map, is read so whatever the range, and its guard is pinned at the
/// program: under `M` the range's clause is unchecked, under `rdfs:Literal` it isn't.
#[test]
fn a_range_of_the_map_is_proved_only_where_no_value_outside_the_map_reaches_its_property() {
    const RANGE: &str = "data values tested against a data range";
    let some = |filler: &str| {
        format!(
            ":A a owl:Class ; rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
             owl:someValuesFrom {filler} ] . :a a :A ."
        )
    };
    let with_range = |range: &str, axioms: &str| {
        with_prefixes(&format!(
            ":p a owl:DatatypeProperty ; rdfs:range {range} . {axioms}"
        ))
    };
    let state = |e: &Example| {
        let clash = e.upper.facts.iter().any(|f| f[1] == e.program.names.clash);
        format!(
            "clash {clash}, left out {}, unchecked {:?}, incomplete {:?}",
            e.program.left_out, e.program.unchecked, e.program.incomplete
        )
    };
    let mut wrong = Vec::new();
    for (name, axioms, proved) in [
        (
            "a literal outside the map through a subproperty",
            ":q a owl:DatatypeProperty ; rdfs:subPropertyOf :p . :a :q \"x\"^^:T .".to_owned(),
            false,
        ),
        (
            "an existential over rdfs:Literal",
            some("rdfs:Literal"),
            true,
        ),
    ] {
        for (range, want) in [(EVERY_DATATYPE_OF_THE_MAP, proved), ("rdfs:Literal", true)] {
            let e = with_range(range, &axioms);
            let got = upper_proves_consistency(&e);
            if got != want {
                wrong.push(format!(
                    "{name}, range {range}: proved {got}, {}",
                    state(&e)
                ));
            }
        }
    }
    let name = "an existential over a datatype outside the map";
    for (range, want) in [(EVERY_DATATYPE_OF_THE_MAP, true), ("rdfs:Literal", false)] {
        let e = with_range(range, &some(":T"));
        let got = e.program.unchecked.iter().any(|&(_, why, _)| why == RANGE);
        if got != want {
            wrong.push(format!(
                "{name}, range {range}: the range's clause unchecked {got}, {}",
                state(&e)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The compared predicates close over subproperties in whatever order the inclusions are
/// written: a chain of a thousand written from its far end (`r1000 ⊑ r999`, …, `r1 ⊑ p0`),
/// a cycle that reaches the key's property (`c1 ⊑ c2`, `c2 ⊑ c1`, `c2 ⊑ p0`), each compared
/// where the key is on `p0`. A property a chain member is under (`r1 ⊑ s`) and a pair no key
/// reaches (`q1 ⊑ q2`) are not compared.
#[test]
fn a_key_compares_every_subproperty_in_any_order_and_no_other_property() {
    const LINKS: usize = 1000;
    let mut axioms = String::from(
        ":K a owl:Class ; owl:hasKey ( :p0 ) . :p0 a owl:DatatypeProperty . \
         :c1 a owl:DatatypeProperty ; rdfs:subPropertyOf :c2 . \
         :c2 a owl:DatatypeProperty ; rdfs:subPropertyOf :c1 , :p0 . \
         :s a owl:DatatypeProperty . \
         :q1 a owl:DatatypeProperty ; rdfs:subPropertyOf :q2 . :q2 a owl:DatatypeProperty . ",
    );
    for i in (1..=LINKS).rev() {
        let up = if i == 1 {
            "p0".to_owned()
        } else {
            format!("r{}", i - 1)
        };
        axioms.push_str(&format!(
            ":r{i} a owl:DatatypeProperty ; rdfs:subPropertyOf :{up} . "
        ));
    }
    axioms.push_str(":r1 rdfs:subPropertyOf :s . :a a :K ; :p0 \"1\"^^xsd:integer .");
    let mut e = with_prefixes(&axioms);
    let compared = e.program.compared_predicates().clone();
    let mut wrong = Vec::new();
    let wanted = ["p0", "c1", "c2"]
        .map(str::to_owned)
        .into_iter()
        .chain((1..=LINKS).map(|i| format!("r{i}")));
    let missing: Vec<String> = wanted
        .filter(|local| !compared.contains(&ex(&mut e.table, local)))
        .collect();
    if !missing.is_empty() {
        wrong.push(format!(
            "not compared ({} of them): {:?}",
            missing.len(),
            &missing[..missing.len().min(5)]
        ));
    }
    for local in ["s", "q1", "q2"] {
        if compared.contains(&ex(&mut e.table, local)) {
            wrong.push(format!("{local} compared"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec ([`nrese_dl::bounds::Program::leaves_room`]): the exact engines count the map's values
/// alone, so their proofs hold beside values outside it while the ranges, and their complements,
/// leave plenty of the map untouched together. Two unrelated tails of `xsd:integer` do, however
/// far apart they end; every datatype of the map doesn't, nor does its complement.
#[test]
fn the_ranges_leave_room_unless_they_take_the_whole_map() {
    let tail = |facet: &str, end: &str| {
        format!(
            "[ a rdfs:Datatype ; owl:onDatatype xsd:integer ; \
             owl:withRestrictions ( [ xsd:{facet} \"{end}\"^^xsd:integer ] ) ]"
        )
    };
    let far = "100000000000000000000000000000000000000";
    let largest = i128::MAX.to_string();
    let outside =
        format!("[ a rdfs:Datatype ; owl:datatypeComplementOf {EVERY_DATATYPE_OF_THE_MAP} ]");
    let mut wrong = Vec::new();
    for (ranges, room) in [
        (
            vec!["xsd:integer".to_owned(), "xsd:string".to_owned()],
            true,
        ),
        (
            vec![
                tail("maxExclusive", &format!("-{far}")),
                tail("minExclusive", far),
            ],
            true,
        ),
        (vec![tail("minExclusive", &largest)], true),
        (vec![EVERY_DATATYPE_OF_THE_MAP.to_owned()], false),
        (vec![outside], false),
    ] {
        let axioms = ranges
            .iter()
            .enumerate()
            .map(|(i, range)| format!(":p{i} a owl:DatatypeProperty ; rdfs:range {range} . "));
        let e = with_prefixes(&axioms.collect::<String>());
        if e.program.leaves_room != room {
            wrong.push(format!("{ranges:?}: {}", e.program.leaves_room));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (the module docs of `bounds::tables`): the bound says once what many definitions over a
/// role say, so its work grows with their number and not with its square or cube. A circle of
/// `n` classes `Cᵢ ≡ ∃p.Dᵢ`, `Dᵢ ⊑ ∃p.Dᵢ₊₁` over a transitive `p`, an individual in each `Dᵢ`:
/// twice the classes take at most two and a half times the work.
#[test]
fn many_definitions_over_one_role_take_work_in_proportion_to_their_number() {
    let work = |n: usize| {
        let mut text = String::from(
            "@prefix : <http://example.org/kex#> .
             @prefix owl: <http://www.w3.org/2002/07/owl#> .
             @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
             :p a owl:ObjectProperty , owl:TransitiveProperty .\n",
        );
        let part = |i: usize| {
            format!("[ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :D{i} ]")
        };
        for i in 0..n {
            text.push_str(&format!(
                ":C{i} a owl:Class ; owl:equivalentClass {} .
                 :D{i} a owl:Class ; rdfs:subClassOf {} . :a{i} a :D{i} .\n",
                part(i),
                part((i + 1) % n)
            ));
        }
        let mut table = Table::default();
        let input = table.parse(RdfFormat::Turtle, text.as_bytes());
        let (ontology, normalised) = support::read(&mut table, &input);
        let program = support::compile(&mut table, &ontology, &normalised);
        support::upper_work(&mut table, &program, &input)
    };
    let (half, whole) = (work(100), work(200));
    assert!(
        2 * whole <= 5 * half,
        "work {half} for 100 definitions, {whole} for 200"
    );
}

/// Spec (the module docs of `bounds::tables`): the parts two classes ask for over one role with
/// one filler are one constant where nothing flows from who asks into the part, and stay two
/// where something does, so that the bound says of `:b` only what holds of it. `:a` is an `:A`,
/// `:b` a `:B`, and each class asks for an `:r` that is a `:D`; twenty classes are defined by an
/// `:r`, enough for a table.
#[test]
fn two_parts_are_one_constant_only_where_nothing_flows_into_them() {
    const ASKED: &str = ":r a owl:ObjectProperty . :s a owl:ObjectProperty .
        :q a owl:ObjectProperty . :t a owl:ObjectProperty .
        :A a owl:Class . :B a owl:Class . :D a owl:Class . :K a owl:Class . :W a owl:Class .
        :X a owl:Class . :a a :A . :b a :B . :a owl:differentFrom :b .
        :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :D ] .
        :B rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :D ] .
        [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :X ] rdfs:subClassOf :W .";
    const SELF: &str = "[ a owl:Restriction ; owl:onProperty :r ; owl:hasSelf true ] \
                        rdfs:subClassOf :X .";
    let others: String = (0..20)
        .map(|i| {
            format!(
                ":X{i} a owl:Class . :W{i} a owl:Class .
                 [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :X{i} ]
                   rdfs:subClassOf :W{i} .\n"
            )
        })
        .collect();
    let only = |class: &str, role: &str| {
        format!(
            "{class} rdfs:subClassOf \
             [ a owl:Restriction ; owl:onProperty {role} ; owl:allValuesFrom :X ] ."
        )
    };
    let mut wrong = Vec::new();
    for (case, axioms, one) in [
        ("nothing more", String::new(), true),
        (
            "a transitive role",
            ":r a owl:TransitiveProperty .".into(),
            true,
        ),
        ("what every part is", ":r rdfs:range :X .".into(), true),
        (
            "what the part says of who asks",
            only(":D", "[ owl:inverseOf :r ]"),
            true,
        ),
        ("a universal of one of the two", only(":A", ":r"), false),
        (
            "a universal over a role above",
            format!(":r rdfs:subPropertyOf :s . {}", only(":A", ":s")),
            false,
        ),
        (
            "a universal along a transitive role",
            format!(":r a owl:TransitiveProperty . {}", only(":A", ":r")),
            false,
        ),
        (
            "a role above, transitive and read both ways",
            ":r rdfs:subPropertyOf :s . :s a owl:TransitiveProperty , owl:SymmetricProperty ."
                .into(),
            false,
        ),
        (
            "a number",
            ":r a owl:InverseFunctionalProperty .".into(),
            false,
        ),
        (
            "a chain through the part",
            ":s owl:propertyChainAxiom ( :r [ owl:inverseOf :r ] ) .".into(),
            false,
        ),
        (
            "a key",
            ":A rdfs:subClassOf :K . :B rdfs:subClassOf :K . :K owl:hasKey ( :r ) .".into(),
            false,
        ),
        (
            "a key over a transitive role",
            ":r a owl:TransitiveProperty . :A rdfs:subClassOf :K . :B rdfs:subClassOf :K .
             :K owl:hasKey ( :r ) ."
                .into(),
            false,
        ),
        (
            "a chain that ends in the part, below another through it",
            ":a :q :a . :b :q :b . :t owl:propertyChainAxiom ( :q :r ) .
             :s owl:propertyChainAxiom ( :t [ owl:inverseOf :t ] ) ."
                .into(),
            false,
        ),
        (
            "a chain that stays at the part by a reflexive role, below another through it",
            ":q a owl:ReflexiveProperty . :t owl:propertyChainAxiom ( :r :q ) .
             :s owl:propertyChainAxiom ( :t [ owl:inverseOf :t ] ) ."
                .into(),
            false,
        ),
        (
            "a clash of what the two askers are",
            "[ a owl:Restriction ; owl:onProperty [ owl:inverseOf :r ] ; owl:someValuesFrom :A ]
               owl:disjointWith
             [ a owl:Restriction ; owl:onProperty [ owl:inverseOf :r ] ; owl:someValuesFrom :B ] ."
                .into(),
            false,
        ),
        (
            "a part that asks for its like",
            format!(
                ":D rdfs:subClassOf \
                   [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :D ] . {SELF}"
            ),
            false,
        ),
    ] {
        let mut e = with_prefixes(&format!("{ASKED} {others} {axioms}"));
        let [a, b, r, s, w] = ["a", "b", "r", "s", "W"].map(|t| ex(&mut e.table, t));
        let names = &e.program.names;
        let (ty, clash) = (names.rdf_type, names.clash);
        let holds = |fact: Triple| e.upper.facts.binary_search(&fact).is_ok();
        // Nothing here makes `:b` a `:W` unless every part is an `:X`, no case leads from `:a` to
        // `:b`, and every case has a model.
        let every = case == "what every part is";
        if holds([b, ty, w]) != every
            || holds([a, r, b])
            || holds([a, s, b])
            || e.upper.facts.iter().any(|f| f[1] == clash)
        {
            wrong.push(format!("{case}: the bound says too much of `:b`"));
        }
        let parts = |of: u64| -> BTreeSet<u64> {
            let facts = e.upper.facts.iter();
            facts
                .filter(|f| f[0] == of && f[1] == r)
                .map(|f| f[2])
                .collect()
        };
        if parts(a).is_empty() || (parts(a) == parts(b)) != one {
            wrong.push(format!(
                "{case}: one part {}, wanted {one}",
                parts(a) == parts(b)
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (*OWL 2 Direct Semantics* §2.3: `owl:topObjectProperty` relates every two individuals,
/// so a property above it does too): `:a` is an `:A`, whose every `:r` is a `:C`, so `:b` is a
/// `:C`, which its class `:B` excludes. There is no model, and the bound proves none, though the
/// ontology states no `:r` edge.
#[test]
fn a_property_above_the_universal_one_carries_a_universal_to_everything() {
    let mut proved = Vec::new();
    for (case, axioms, role) in [
        (
            "above it",
            "owl:topObjectProperty rdfs:subPropertyOf :r .",
            ":r",
        ),
        (
            "equivalent to it",
            ":r owl:equivalentProperty owl:topObjectProperty .",
            ":r",
        ),
        (
            "an inverse of it",
            ":r owl:inverseOf owl:topObjectProperty .",
            ":r",
        ),
        (
            "above a chain with it inside",
            ":r owl:propertyChainAxiom ( :s owl:topObjectProperty ) . :a :s :c .",
            ":r",
        ),
        (
            "above such a property",
            "owl:topObjectProperty rdfs:subPropertyOf :r . :r rdfs:subPropertyOf :t .
             :t a owl:ObjectProperty , owl:TransitiveProperty .",
            ":t",
        ),
    ] {
        let e = with_prefixes(&format!(
            ":r a owl:ObjectProperty . :s a owl:ObjectProperty .
             :A a owl:Class . :B a owl:Class . :C a owl:Class . :B owl:disjointWith :C .
             :A rdfs:subClassOf
               [ a owl:Restriction ; owl:onProperty {role} ; owl:allValuesFrom :C ] .
             :a a :A . :b a :B . {axioms}"
        ));
        if upper_proves_consistency(&e) {
            proved.push(case);
        }
    }
    assert!(
        proved.is_empty(),
        "proved consistent without a model: {proved:?}"
    );
}

/// Spec (`by_inclusions` of a clause's flags): the bound leaves out a step of a role's automaton
/// only where the role's own step is kept beside it, which a minimal automaton needn't have. A
/// universal over a transitive role above another holds at the end of the lower one's steps, in
/// the bound of either form of the clauses.
#[test]
fn a_universal_reaches_along_a_lower_transitive_role_whichever_automaton_is_compiled() {
    let some = |role: &str, class: &str| {
        format!("[ a owl:Restriction ; owl:onProperty {role} ; owl:someValuesFrom {class} ]")
    };
    let text = format!(
        "@prefix : <http://example.org/kex#> .
         @prefix owl: <http://www.w3.org/2002/07/owl#> .
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         :r a owl:ObjectProperty , owl:TransitiveProperty .
         :s a owl:ObjectProperty , owl:TransitiveProperty ; rdfs:subPropertyOf :r .
         :A a owl:Class ; rdfs:subClassOf {} ,
           [ a owl:Restriction ; owl:onProperty :r ; owl:allValuesFrom :B ] .
         :E a owl:Class ; rdfs:subClassOf {} . :F a owl:Class . :B a owl:Class .
         [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom
           [ a owl:Class ; owl:intersectionOf ( :F :B ) ] ] rdfs:subClassOf :G .
         :G a owl:Class . :a a :A .",
        some(":s", ":E"),
        some(":s", ":F"),
    );
    for exact_provenance in [true, false] {
        let mut table = Table::default();
        let input = table.parse(RdfFormat::Turtle, text.as_bytes());
        let (ontology, _) = support::read(&mut table, &input);
        let options = nrese_owl::Options {
            exact_provenance,
            ..nrese_owl::Options::default()
        };
        let normalised = nrese_owl::normalise_with(&ontology, options);
        let program = support::compile(&mut table, &ontology, &normalised);
        let upper = support::upper(&mut table, &program, &input);
        let (a, g) = (ex(&mut table, "a"), ex(&mut table, "G"));
        let fact = [a, program.names.rdf_type, g];
        assert!(
            upper.facts.binary_search(&fact).is_ok(),
            "exact provenance {exact_provenance}: `:a` is a `:G`"
        );
    }
}
