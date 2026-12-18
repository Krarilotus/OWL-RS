//! Inputs outside OWL 2 DL (`nrese_dl::beyond`, docs/design/owl2-dl.md §16): DL-safe rules
//! decided by grounding their instances, each answer by a certified model or by
//! monotonicity; cases small enough to check by hand.

use nrese_dl::beyond::{Options, Verdict, consistency};
use nrese_dl::scope::{answer_beyond, read_with_rules};

#[path = "../../examples/support/read.rs"]
mod read;

const PREFIXES: &str = "Prefix(:=<http://example.org/scope#>) \
    Prefix(owl:=<http://www.w3.org/2002/07/owl#>) \
    Prefix(xsd:=<http://www.w3.org/2001/XMLSchema#>) \
    Prefix(swrlb:=<http://www.w3.org/2003/11/swrlb#>) ";

fn decide(axioms: &str) -> nrese_dl::beyond::Decision {
    let (o, _) = read_with_rules(&format!("{PREFIXES}Ontology({axioms})")).expect("reads");
    consistency(&o, &Options::default())
}

fn is_consistent(d: &nrese_dl::beyond::Decision) -> bool {
    match &d.verdict {
        Verdict::Consistent { .. } => true,
        Verdict::Inconsistent { .. } => false,
        Verdict::Undecided(why) => panic!("undecided: {why}\n{:#?}", d.tried),
    }
}

/// A name declared an object and a data property is a name of two kinds an axiom reads
/// (Structural Specification §5.8.1), which the DL engines read as one name: no model of
/// theirs speaks of the input, which is undecided, never certified consistent. Read as
/// the reader gives it, diagnostic and all, to `consistency` itself (`decide`'s reading
/// refuses any diagnostic but the rules').
#[test]
fn a_name_declared_two_kinds_is_never_certified() {
    let mut table = read::Table::default();
    let text = format!(
        "{PREFIXES}Ontology(Declaration(ObjectProperty(:p)) Declaration(DataProperty(:p)) \
         ObjectPropertyAssertion(:p :a :b))"
    );
    let (o, _) = nrese_owl::read_functional(&text, &mut table);
    assert!(
        o.diagnostics.iter().any(|x| x.joins_kinds()),
        "{:?}",
        o.diagnostics
    );
    let d = consistency(&o, &Options::default());
    assert!(
        matches!(d.verdict, Verdict::Undecided(_)),
        "{:?}\n{:#?}",
        d.verdict,
        d.tried
    );
}

/// A chain into an inverse target, `p∘q ⊑ p⁻`, is outside OWL 2 DL's role regularity, and the
/// report names the restriction it breaks. Read with a role name on the right (Horrocks, Kutz and
/// Sattler 2006, Def. 2) it is `q⁻∘p⁻ ⊑ p`, which needs `p⁻ ≺ p`; their order makes `Inv(R) ≺ S`
/// iff `R ≺ S`, so `p ≺ p`. The language of p, `q⁻ⁿ(p | q⁻p⁻)qⁿ`, is not regular. §11.2 as
/// printed admits this hierarchy (it orders inverse uppers apart from their names); under the
/// SROIQ reading it is irregular, so it is reported as a structural violation, not only an
/// engine limit.
#[test]
fn role_regularity_a_chain_into_an_inverse_upper_is_a_structural_violation() {
    let mut table = read::Table::default();
    let text = format!(
        "{PREFIXES}Ontology(Declaration(ObjectProperty(:p)) Declaration(ObjectProperty(:q))
         Declaration(Class(:C)) Declaration(Class(:D))
         SubObjectPropertyOf(ObjectPropertyChain(:p :q) ObjectInverseOf(:p))
         SubClassOf(:C ObjectAllValuesFrom(:p :D)))"
    );
    let (o, _) = nrese_owl::read_functional(&text, &mut table);
    assert!(
        o.diagnostics.iter().any(|d| matches!(
            d,
            nrese_owl::Diagnostic::IrregularPropertyHierarchy { lower, upper } if lower == upper
        )),
        "the irregular hierarchy reported, a property below itself: {:?}",
        o.diagnostics
    );
    let d = consistency(&o, &Options::default());
    let left_out: Vec<_> = d.left_out.iter().map(|item| item.restriction).collect();
    assert!(
        left_out.contains(&"OWL 2 Structural Specification §11.2: a regular property hierarchy"),
        "{left_out:?}"
    );
}

/// A rule whose body the assertions state: its head is added outright (the chase), and
/// contradicts the DL part.
#[test]
fn the_chase_adds_what_the_assertions_entail() {
    let d = decide(
        "ClassAssertion(:A :a) SubClassOf(:B owl:Nothing) \
         DLSafeRule(Body(ClassAtom(:A Variable(:x))) Head(ClassAtom(:B Variable(:x))))",
    );
    assert!(!is_consistent(&d));
    assert_eq!(d.chased, 1);
}

/// A body that holds only by a choice of the model: each model breaks one instance, its
/// axiom goes in, and the next round refutes.
#[test]
fn instances_the_models_break_are_grounded_until_none_is() {
    let d = decide(
        "Declaration(Class(:C)) Declaration(Class(:D)) \
         ClassAssertion(:A :a) SubClassOf(:A ObjectUnionOf(:C :D)) SubClassOf(:B owl:Nothing) \
         DLSafeRule(Body(ClassAtom(:C Variable(:x))) Head(ClassAtom(:B Variable(:x)))) \
         DLSafeRule(Body(ClassAtom(:D Variable(:x))) Head(ClassAtom(:B Variable(:x))))",
    );
    assert!(!is_consistent(&d));
    assert!(d.grounded >= 2, "{d:#?}");
}

/// DL-safety: a rule binds named individuals only. Elements the axioms make anonymous may
/// be in `A` though `A(x) → ⊥` is a rule (under first-order rules the input would be
/// inconsistent).
#[test]
fn rules_bind_named_individuals_only() {
    let d = decide(
        "Declaration(ObjectProperty(:r)) ClassAssertion(owl:Thing :a) \
         SubClassOf(owl:Thing ObjectSomeValuesFrom(:r :A)) \
         DLSafeRule(Body(ClassAtom(:A Variable(:x))) Head())",
    );
    assert!(is_consistent(&d));
    // But the named individual can't be one.
    let d = decide(
        "Declaration(ObjectProperty(:r)) ClassAssertion(owl:Thing :a) \
         SubClassOf(owl:Thing :A) \
         DLSafeRule(Body(ClassAtom(:A Variable(:x))) Head())",
    );
    assert!(!is_consistent(&d));
}

/// `x ≠ x` is false and binds every named individual, a declared one too (the random
/// campaign's case 1:106 wrote it as a vacuous `DifferentIndividuals(a)`).
#[test]
fn an_inequality_of_one_individual_is_false() {
    let d = decide(
        "Declaration(NamedIndividual(:a)) \
         DLSafeRule(Body(SameIndividualAtom(Variable(:x) Variable(:x))) \
         Head(DifferentIndividualsAtom(Variable(:x) Variable(:x))))",
    );
    assert!(!is_consistent(&d));
    // Without a named individual the rule binds nothing.
    let d = decide(
        "Declaration(Class(:C)) \
         DLSafeRule(Body(SameIndividualAtom(Variable(:x) Variable(:x))) \
         Head(DifferentIndividualsAtom(Variable(:x) Variable(:x))))",
    );
    assert!(is_consistent(&d));
}

/// The instance budget limits how many rule instances a round grounds, not which rules
/// are checked: `⊤(x) → x ≠ x` over the named `a` is false in every model, so a round that
/// may ground none can't certify one (A-1701).
#[test]
fn a_zero_instance_budget_certifies_no_model() {
    let (o, _) = read_with_rules(&format!(
        "{PREFIXES}Ontology(Declaration(NamedIndividual(:a)) ClassAssertion(owl:Thing :a) \
         DLSafeRule(Body(ClassAtom(owl:Thing Variable(:x))) \
         Head(DifferentIndividualsAtom(Variable(:x) Variable(:x)))))"
    ))
    .expect("reads");
    let options = Options {
        max_instances: Some(0),
        ..Options::default()
    };
    let d = consistency(&o, &options);
    assert!(
        !matches!(d.verdict, Verdict::Consistent { .. }),
        "certified consistent: {:?}\n{:#?}",
        d.verdict,
        d.tried
    );
}

/// An exact classification settles each class's place, not only its pairs (A-1702):
/// - `A ⊑ {a}` and `A(x) → ⊥`: an element of `A` is `a`, which the rule keeps out of `A`, so
///   `A` is unsatisfiable though it has no pair of classes to test; with no test budget it
///   is listed so;
/// - `⊤ ⊑ {a}`, `⊤ ⊑ A ⊔ B` and `B(x) → ⊥`: every element is `a`, which the rule keeps out of
///   `B`, so `A` is `⊤`;
/// - the same with `a : ∀U.{a}` (`U` the universal property) in place of `⊤ ⊑ {a}`, asserted
///   or concluded by a rule (PR #32): it reaches every element, so no model of the
///   TBox alone joins the input's.
///
/// A classification that doesn't list it isn't exact.
#[test]
fn an_exact_classification_settles_each_class() {
    let only_a = "ObjectAllValuesFrom(owl:topObjectProperty ObjectOneOf(:a))";
    let asserted = format!("ClassAssertion({only_a} :a)");
    let concluded = format!(
        "ClassAssertion(owl:Thing :a) \
         DLSafeRule(Body(ClassAtom(owl:Thing :a)) Head(ClassAtom({only_a} :a)))"
    );
    let empty_a = "Declaration(Class(:A)) Declaration(NamedIndividual(:a)) \
                   DLSafeRule(Body(ClassAtom(:A Variable(:x))) Head())";
    let top_a = "Declaration(Class(:A)) Declaration(Class(:B)) Declaration(NamedIndividual(:a)) \
                 SubClassOf(owl:Thing ObjectUnionOf(:A :B)) \
                 DLSafeRule(Body(ClassAtom(:B Variable(:x))) Head())";
    // (case, axioms, whether A is unsatisfiable rather than ⊤)
    let cases = [
        (
            "A ⊑ {a}",
            format!("{empty_a} SubClassOf(:A ObjectOneOf(:a))"),
            true,
        ),
        (
            "⊤ ⊑ {a}, ⊤ ⊑ A ⊔ B",
            format!("{top_a} SubClassOf(owl:Thing ObjectOneOf(:a))"),
            false,
        ),
        ("a : ∀U.{a}", format!("{empty_a} {asserted}"), true),
        (
            "a : ∀U.{a} by a rule",
            format!("{empty_a} {concluded}"),
            true,
        ),
        (
            "a : ∀U.{a}, ⊤ ⊑ A ⊔ B",
            format!("{top_a} {asserted}"),
            false,
        ),
    ];
    let mut wrong = Vec::new();
    for (case, axioms, unsatisfiable) in cases {
        let (o, names) = read_with_rules(&format!("{PREFIXES}Ontology({axioms})")).expect("reads");
        let a = names.classes[0];
        for max_tests in [None, Some(0)] {
            let options = Options {
                max_tests,
                ..Options::default()
            };
            let c = nrese_dl::beyond::classify::classify(
                &o,
                &options,
                &nrese_dl::classify::Options::default(),
            );
            let listed = if unsatisfiable {
                c.classification.unsatisfiable.contains(&a)
            } else {
                c.classification.top.contains(&a)
            };
            if !listed && c.exact {
                wrong.push(format!(
                    "{case}, max_tests {max_tests:?}: A not listed, and exact"
                ));
            }
            if unsatisfiable && max_tests.is_none() && !listed {
                wrong.push(format!("{case}: A not unsatisfiable"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// SWRL's comparisons (SWRL §8.1): an inclusive one holds for equal values of any type, so
/// `lessThanOrEqual(true, true) → a ≠ a` has no model (review A-1607); a strict one on equal
/// values doesn't hold, so its rule never fires; `lessThan(false, true)` holds, so its rule
/// has no model either, and where the order isn't evaluated nothing is certified. Floats and
/// doubles compare as numbers, not by identity (XQuery's `op:numeric-equal`, PR #38):
/// NaN equals nothing, itself included, and `0` equals `-0`. Numbers of two types
/// compare as XPath promotes them: an integer or decimal to the nearest float (`0.1` is
/// `0.1f`; `16777217` ties to even, `16777216f`), a float exactly to a double (`0.1f` is
/// above `0.1d`); `1/3` (`owl:rational`) has no XPath type, so nothing is certified. One
/// instant at two offsets is one date-time to XPath (`op:dateTime-equal`), not to identity:
/// nothing is certified there either.
#[test]
fn comparisons_hold_as_swrl_defines_them() {
    let mut wrong = Vec::new();
    for (body, consistent) in [
        (
            "equal \"2020-01-01T00:00:00Z\"^^xsd:dateTime \
             \"2020-01-01T01:00:00+01:00\"^^xsd:dateTime",
            false,
        ),
        ("lessThan \"1\"^^xsd:integer \"2.5\"^^xsd:float", false),
        ("equal \"0.1\"^^xsd:decimal \"0.1\"^^xsd:float", false),
        (
            "equal \"16777217\"^^xsd:integer \"16777216\"^^xsd:float",
            false,
        ),
        ("greaterThan \"0.1\"^^xsd:float \"0.1\"^^xsd:double", false),
        ("lessThan \"1/3\"^^owl:rational \"0.5\"^^xsd:float", false),
        (
            "lessThanOrEqual \"NaN\"^^xsd:float \"NaN\"^^xsd:float",
            true,
        ),
        ("equal \"NaN\"^^xsd:double \"NaN\"^^xsd:double", true),
        ("equal \"0\"^^xsd:float \"-0\"^^xsd:float", false),
        (
            "lessThanOrEqual \"true\"^^xsd:boolean \"true\"^^xsd:boolean",
            false,
        ),
        (
            "greaterThanOrEqual \"true\"^^xsd:boolean \"true\"^^xsd:boolean",
            false,
        ),
        ("lessThan \"true\"^^xsd:boolean \"true\"^^xsd:boolean", true),
        (
            "lessThan \"false\"^^xsd:boolean \"true\"^^xsd:boolean",
            false,
        ),
    ] {
        let (o, _) = read_with_rules(&format!(
            "{PREFIXES}Ontology(Declaration(NamedIndividual(:a)) ClassAssertion(owl:Thing :a) \
             DLSafeRule(Body(BuiltInAtom(swrlb:{body})) \
             Head(DifferentIndividualsAtom(:a :a))))"
        ))
        .expect("reads");
        let verdict = consistency(&o, &Options::default()).verdict;
        if matches!(verdict, Verdict::Consistent { .. }) != consistent {
            wrong.push(format!("{body}: {verdict:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A built-in outside SWRL's (SWRLTab's `abox:hasClass` in ORE's 10860) has no meaning
/// NRESE knows: its rule is left out and named; "inconsistent" from the rest still holds,
/// "consistent" isn't claimed.
#[test]
fn a_foreign_built_in_is_left_out_and_named() {
    let rule = "DLSafeRule(Body(ClassAtom(:A Variable(:x)) \
        BuiltInAtom(<http://example.org/hasClass> Variable(:x) Variable(:c))) \
        Head(ClassAtom(:B Variable(:x))))";
    let d = decide(&format!("ClassAssertion(:A :a) {rule}"));
    match &d.verdict {
        Verdict::Undecided(why) => assert!(why.contains("example.org/hasClass"), "{why}"),
        other => panic!("{other:?}"),
    }
    let d = decide(&format!(
        "ClassAssertion(:A :a) SubClassOf(:A owl:Nothing) {rule}"
    ));
    assert!(!is_consistent(&d));
}

/// A rule with a SQWRL built-in is a query: it asserts nothing (ORE's 3726, 7278, 15753),
/// and the answer says it read it so.
#[test]
fn sqwrl_queries_assert_nothing() {
    let d = decide(
        "ClassAssertion(:A :a) SubClassOf(:B owl:Nothing) \
         DLSafeRule(Body(ClassAtom(:A Variable(:x))) Head(ClassAtom(:B Variable(:x)) \
         BuiltInAtom(<http://sqwrl.stanford.edu/ontologies/built-ins/3.4/sqwrl.owl#select> Variable(:x))))",
    );
    assert!(is_consistent(&d));
    assert!(
        d.repairs.iter().any(|r| r.contains("SQWRL")),
        "{:?}",
        d.repairs
    );
}

/// A built-in computes a value along a chain of individuals: `index(y) = index(x) + 1`.
#[test]
fn built_ins_compute_values() {
    let rule = "DLSafeRule(Body(ObjectPropertyAtom(:next Variable(:x) Variable(:y)) \
        DataPropertyAtom(:index Variable(:x) Variable(:w)) \
        BuiltInAtom(swrlb:add Variable(:v) Variable(:w) \"1\"^^xsd:integer)) \
        Head(DataPropertyAtom(:index Variable(:y) Variable(:v))))";
    let base = format!(
        "Declaration(ObjectProperty(:next)) Declaration(DataProperty(:index)) \
         FunctionalDataProperty(:index) ObjectPropertyAssertion(:next :a :b) \
         ObjectPropertyAssertion(:next :b :c) \
         DataPropertyAssertion(:index :a \"1\"^^xsd:integer) {rule}"
    );
    let d = decide(&base);
    assert!(is_consistent(&d));
    // The model has index 3 at c, and the input entails it: 4 contradicts.
    let model = d.model.as_ref().expect("a model");
    let three = nrese_xsd::owl::Value::Real(nrese_xsd::owl::Rational::integer(3).expect("small"));
    assert!(
        model.data.values().flatten().any(|(_, v)| *v == three),
        "{model:?}"
    );
    let d = decide(&format!(
        "{base} DataPropertyAssertion(:index :c \"4\"^^xsd:integer)"
    ));
    assert!(!is_consistent(&d));
}

/// A built-in NRESE doesn't evaluate is no answer, and says which.
#[test]
fn an_unknown_built_in_is_named() {
    let d = decide(
        "Declaration(DataProperty(:d)) DataPropertyAssertion(:d :a \"1\"^^xsd:integer) \
         DLSafeRule(Body(DataPropertyAtom(:d Variable(:x) Variable(:w)) \
         BuiltInAtom(swrlb:tan Variable(:v) Variable(:w))) Head(ClassAtom(:A Variable(:x))))",
    );
    match d.verdict {
        Verdict::Undecided(why) => assert!(why.contains("tan"), "{why}"),
        other => panic!("{other:?}"),
    }
}

/// Entailments: `r(x, y) ∧ A(y) → A(x)` with `r(a, b)`, `b : A` entails `a : A` (by
/// monotonicity: `a : ¬A` is refuted); `b : B` isn't entailed (a model shows it).
#[test]
fn entailments_of_the_whole_input() {
    let (o, names) = read_with_rules(&format!(
        "{PREFIXES}Ontology(Declaration(Class(:B)) Declaration(ObjectProperty(:r)) \
         ObjectPropertyAssertion(:r :a :b) ClassAssertion(:A :b) \
         DLSafeRule(Body(ObjectPropertyAtom(:r Variable(:x) Variable(:y)) \
         ClassAtom(:A Variable(:y))) Head(ClassAtom(:A Variable(:x)))))"
    ))
    .expect("reads");
    let a = answer_beyond(&o, &names, &Options::default());
    // A sat, B sat, A ⊑ B, B ⊑ A, ⊤ ⊑ A, ⊤ ⊑ B, a:A, a:B, b:A, b:B.
    assert_eq!(a.code, "c1100001010");
    assert_eq!(a.certified, "mmmmmmmgmgm");
}
