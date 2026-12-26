//! The functional-syntax reader (`nrese_owl::ofn`): every construct of the grammar read
//! into the model the RDF reader builds, unreadable text reported with its line and
//! column (and the rest still read), documents the writer makes read back to the same
//! model, and the model of a document going to triples and back.

use std::collections::BTreeMap;

use nrese_owl::{
    Axiom, Diagnostic, Intern, Ontology, Statement, Term, iri_text, literal_text, read,
    read_functional, write,
};
use nrese_rdf::{BlankNode, Literal, NamedNode, Term as RdfTerm};

use super::{Table, assert_round_trip, load, rendered};

impl Intern for Table {
    fn iri_id(&mut self, iri: &str) -> Term {
        Table::iri_id(self, iri)
    }

    fn literal_id(&mut self, lexical: &str, datatype: &str, language: Option<&str>) -> Term {
        let literal = match language {
            Some(tag) => Literal::new_language_tagged_literal(lexical, tag).unwrap_or_else(|_| {
                Literal::new_language_tagged_literal_unchecked(lexical, tag.to_lowercase())
            }),
            None => {
                let datatype = nrese_rdf::Datatype::new(NamedNode::new_unchecked(datatype));
                Literal::new_typed_literal(lexical, datatype.expect("a datatype without a tag"))
            }
        };
        self.id(literal.into())
    }

    fn blank_id(&mut self, label: &str, document: u32) -> Term {
        let label = if document == 0 {
            label.to_owned()
        } else {
            format!("{label}d{document}")
        };
        self.id(BlankNode::new_unchecked(label).into())
    }
}

/// A term as the functional syntax writes it.
pub fn ofn_name(table: &Table, t: Term) -> String {
    match &table.terms[t as usize] {
        RdfTerm::NamedNode(n) => iri_text(n.as_str()),
        RdfTerm::BlankNode(b) => format!("_:{}", b.as_str()),
        RdfTerm::Literal(l) => literal_text(l.value(), Some(l.datatype().as_str()), l.language()),
        other => panic!("not an OWL term: {other}"),
    }
}

/// The ontology written as a document and read back: the same model, no diagnostic of the
/// syntax.
pub fn assert_functional_round_trip(o: &Ontology, table: &mut Table, what: &str) {
    let text = o.functional_document(Some("http://example.com/o"), &|t| ofn_name(table, t));
    let (back, header) = read_functional(&text, table);
    let syntax: Vec<&Diagnostic> = back
        .diagnostics
        .iter()
        .filter(|d| matches!(d, Diagnostic::Syntax { .. }))
        .collect();
    assert!(syntax.is_empty(), "{what}: {syntax:?}\n{text}");
    assert_eq!(header.iri.as_deref(), Some("http://example.com/o"));
    let (before, after) = (rendered(o, table), rendered(&back, table));
    if before != after {
        let missing: Vec<&String> = before.iter().filter(|l| !after.contains(l)).collect();
        let extra: Vec<&String> = after.iter().filter(|l| !before.contains(l)).collect();
        panic!(
            "{what}: the functional round trip differs\nmissing: {missing:#?}\nextra: {extra:#?}\n{text}"
        );
    }
    assert_eq!(o.anonymous, back.anonymous, "{what}");
}

/// The model with each n-ary equivalence (classes, properties, individuals) as the
/// binary ones of its RDF form (the first operand with each other one), which is what
/// the triples read back give.
pub fn binary(o: &Ontology) -> Ontology {
    let mut out = o.clone();
    let mut axioms: Vec<Axiom> = Vec::new();
    for a in &o.axioms {
        match a {
            Axiom::EquivalentClasses(xs) if xs.len() > 2 => axioms.extend(
                xs[1..]
                    .iter()
                    .map(|&x| Axiom::EquivalentClasses(sorted(vec![xs[0], x]))),
            ),
            Axiom::EquivalentObjectProperties(xs) if xs.len() > 2 => axioms.extend(
                xs[1..]
                    .iter()
                    .map(|&x| Axiom::EquivalentObjectProperties(sorted(vec![xs[0], x]))),
            ),
            Axiom::EquivalentDataProperties(xs) if xs.len() > 2 => axioms.extend(
                xs[1..]
                    .iter()
                    .map(|&x| Axiom::EquivalentDataProperties(sorted(vec![xs[0], x]))),
            ),
            Axiom::SameIndividual(xs) if xs.len() > 2 => axioms.extend(
                xs[1..]
                    .iter()
                    .map(|&x| Axiom::SameIndividual(sorted(vec![xs[0], x]))),
            ),
            other => axioms.push(other.clone()),
        }
    }
    axioms.sort();
    axioms.dedup();
    out.sources = vec![Vec::new(); axioms.len()];
    out.axioms = axioms;
    out
}

fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort();
    v.dedup();
    v
}

/// The model of a document to triples and back: the same (n-ary equivalences as their
/// binary RDF forms): the way a store takes a functional-syntax ontology.
pub fn assert_triples_round_trip(o: &Ontology, table: &mut Table) {
    assert_round_trip(&binary(o), table);
}

pub const EVERYTHING: &str = r#"Prefix(:=<http://example.com/>)
Prefix(ex:=<http://example.com/>)
# A comment; every construct of the grammar once.
Ontology(<http://example.com/o> <http://example.com/o/1>
Import(<http://example.com/other>)
Annotation(rdfs:label "an ontology"@en)
Declaration(Class(:A)) Declaration(Class(:B)) Declaration(Class(:C))
Declaration(ObjectProperty(:r)) Declaration(ObjectProperty(:s)) Declaration(ObjectProperty(:t)) Declaration(ObjectProperty(:u))
Declaration(DataProperty(:d)) Declaration(DataProperty(:e)) Declaration(Datatype(:D))
Declaration(NamedIndividual(:a)) Declaration(NamedIndividual(:b))
Declaration(Annotation(:note "declared") AnnotationProperty(:note))
SubClassOf(Annotation(:note "why") :A ObjectIntersectionOf(:B ObjectUnionOf(:C ObjectComplementOf(:A))))
EquivalentClasses(:A ObjectSomeValuesFrom(ObjectInverseOf(:r) owl:Thing) ObjectAllValuesFrom(:s owl:Nothing))
DisjointClasses(:A :B :C)
DisjointUnion(:A :C :B)
SubClassOf(:B ObjectOneOf(:a _:x))
SubClassOf(:B ObjectHasValue(:r :a))
SubClassOf(:B ObjectHasSelf(:r))
SubClassOf(:B ObjectMinCardinality(2 :r :C))
SubClassOf(:B ObjectMaxCardinality(1 :r))
SubClassOf(:B ObjectExactCardinality(3 :s :A))
SubClassOf(:C DataSomeValuesFrom(:d DataIntersectionOf(xsd:integer DatatypeRestriction(xsd:integer xsd:minInclusive "1"^^xsd:integer xsd:maxExclusive "9"^^xsd:integer))))
SubClassOf(:C DataAllValuesFrom(:d DataUnionOf(xsd:string DataComplementOf(rdfs:Literal))))
SubClassOf(:C DataHasValue(:e "q\"uote\\d"))
SubClassOf(:C DataMinCardinality(1 :d))
SubClassOf(:C DataMaxCardinality(2 :d DataOneOf("1"^^xsd:integer "x"@EN "y@de"^^rdf:PlainLiteral)))
SubClassOf(:C DataExactCardinality(1 :e xsd:boolean))
SubObjectPropertyOf(:r :s)
SubObjectPropertyOf(ObjectPropertyChain(:r ObjectInverseOf(:s)) :t)
EquivalentObjectProperties(:r :s)
DisjointObjectProperties(:r ObjectInverseOf(:s))
InverseObjectProperties(:u :t)
ObjectPropertyDomain(:r :A) ObjectPropertyRange(ObjectInverseOf(:r) :B)
FunctionalObjectProperty(:r) InverseFunctionalObjectProperty(:r) ReflexiveObjectProperty(:r)
IrreflexiveObjectProperty(:s) SymmetricObjectProperty(:r) AsymmetricObjectProperty(:s)
TransitiveObjectProperty(:t)
SubDataPropertyOf(:d :e) EquivalentDataProperties(:d :e) DisjointDataProperties(:d :e)
DataPropertyDomain(:d :A) DataPropertyRange(:d xsd:integer) FunctionalDataProperty(:d)
DatatypeDefinition(:D DatatypeRestriction(xsd:string xsd:maxLength "3"^^xsd:integer))
HasKey(:A (:r ObjectInverseOf(:s)) (:d))
HasKey(:B () (:e))
SameIndividual(:a :b) DifferentIndividuals(:a :b _:x)
ClassAssertion(:A :a)
ObjectPropertyAssertion(:r :a :b) ObjectPropertyAssertion(ObjectInverseOf(:r) :a _:x)
NegativeObjectPropertyAssertion(:s :a :b)
DataPropertyAssertion(:d :a "5"^^xsd:integer) NegativeDataPropertyAssertion(:d :b "6"^^<http://www.w3.org/2001/XMLSchema#integer>)
AnnotationAssertion(:note :a "a note")
AnnotationAssertion(Annotation(:note "nested") :note _:x <http://example.com/x>)
SubAnnotationPropertyOf(:note rdfs:comment) AnnotationPropertyDomain(:note :A)
AnnotationPropertyRange(:note xsd:string)
)
"#;

/// Every construct of the functional syntax, read as the RDF reader reads its RDF form.
/// `_:x` in a nominal is the syntax's, and breaks a global restriction of OWL 2 DL
/// (*OWL 2 Structural Specification* §11.2): its one diagnostic.
#[test]
fn every_functional_construct_is_read() {
    let mut table = Table::default();
    let (o, header) = read_functional(EVERYTHING, &mut table);
    let x = table.ids[&RdfTerm::BlankNode(BlankNode::new_unchecked("x"))];
    assert_eq!(
        o.diagnostics,
        [Diagnostic::AnonymousIndividual {
            node: x,
            what: "a blank node in oneOf or hasValue",
            axioms: [None; 2],
        }]
    );
    assert_eq!(header.iri.as_deref(), Some("http://example.com/o"));
    assert_eq!(header.version.as_deref(), Some("http://example.com/o/1"));
    assert_eq!(header.imports, vec!["http://example.com/other".to_owned()]);
    // One on the ontology, two on axioms (one in a declaration), one nested, and five
    // annotation axioms.
    assert_eq!(o.annotations, 9);
    let lines = rendered(&o, &table);
    let declarations = lines
        .iter()
        .filter(|l| l.starts_with("Declaration"))
        .count();
    assert_eq!(declarations, 13);
    assert_eq!(lines.len() - declarations, 47, "{}", lines.join("\n"));
    for expected in [
        "SubClassOf(ex:A ObjectIntersectionOf(ObjectUnionOf(ObjectComplementOf(ex:A) ex:C) ex:B))",
        "EquivalentClasses(ObjectAllValuesFrom(ex:s owl:Nothing) ObjectSomeValuesFrom(ObjectInverseOf(ex:r) owl:Thing) ex:A)",
        "DisjointUnion(ex:A ex:B ex:C)",
        "SubClassOf(ex:B ObjectMaxCardinality(1 ex:r owl:Thing))",
        "SubClassOf(ex:C DataMinCardinality(1 ex:d rdfs:Literal))",
        "SubObjectPropertyOf(ObjectPropertyChain(ex:r ObjectInverseOf(ex:s)) ex:t)",
        "InverseObjectProperties(ex:t ex:u)",
        "HasKey(ex:B () (ex:e))",
        "ObjectPropertyAssertion(ex:r ex:a ex:b)",
    ] {
        assert!(
            lines.contains(&expected.to_owned()),
            "missing {expected}\n{}",
            lines.join("\n")
        );
    }
    // The inverse's assertion is stored swapped, over the anonymous individual.
    let r = table.iri_id("http://example.com/r");
    let a = table.iri_id("http://example.com/a");
    assert!(o.axioms.contains(&Axiom::ObjectPropertyAssertion(r, x, a)));
    assert!(o.anonymous.contains(&x));
    // Literals: the escapes, the language tags (in lower case), rdf:PlainLiteral's form.
    let literals: BTreeMap<String, (Option<String>, Option<String>)> = o
        .data
        .literals
        .values()
        .map(|l| (l.lexical.clone(), (l.datatype.clone(), l.language.clone())))
        .collect();
    assert_eq!(
        literals["q\"uote\\d"].0.as_deref(),
        Some("http://www.w3.org/2001/XMLSchema#string")
    );
    assert_eq!(literals["x"].1.as_deref(), Some("en"));
    assert_eq!(literals["y"].1.as_deref(), Some("de"));
    assert_functional_round_trip(&o, &mut table, "everything");
    assert_triples_round_trip(&o, &mut table);
}

/// What can't be read is a diagnostic at its line and column; the axiom it is in is left
/// out, and the rest is read.
/// A diagnostic that names no term (text not read, a DL-safe rule) is told in words with
/// where it is, the line and column or the rule's place among the rules (from 1), never in
/// a debug form.
#[test]
fn a_diagnostic_without_terms_is_told_in_words_where_it_is() {
    let text = "Prefix(:=<http://example.com/>)\nOntology(\nFrobnicate(:A)\n\
                DLSafeRule(Body(ClassAtom(:A Variable(:x))) Head())\n)";
    let (o, _) = read_functional(text, &mut Table::default());
    let told = |kind: fn(&Diagnostic) -> bool| -> Vec<String> {
        let found = o.diagnostics.iter().filter(|d| kind(d));
        found.map(|d| d.describe(&|t| format!("#{t}"))).collect()
    };
    let syntax = told(|d| matches!(d, Diagnostic::Syntax { .. }));
    let rules = told(|d| matches!(d, Diagnostic::Rule { .. }));
    let in_words = |t: &String, at: &str| t.contains(at) && !t.contains('{') && !t.contains('#');
    assert!(
        matches!(&syntax[..], [t] if in_words(t, "line 3, column 1")),
        "{syntax:?}"
    );
    assert!(
        matches!(&rules[..], [t] if in_words(t, "rule 1,")),
        "{rules:?}"
    );
}

#[test]
fn unreadable_functional_text_is_reported_where_it_is() {
    let text = "Prefix(:=<http://example.com/>)
Ontology(
SubClassOf(:A :B)
SubClassOf(:A nowhere:B)
Frobnicate(:A)
SubClassOf(:A :B :C)
ClassAssertion(ObjectSomeValuesFrom(:r) :a)
DLSafeRule(Body(ClassAtom(:A Variable(:x))) Head())
SubClassOf(:A DataSomeValuesFrom(:d :e xsd:integer))
SubClassOf(:A ObjectMinCardinality(-1 :r))
ClassAssertion(:C :c)
DataPropertyAssertion(:d :c \"open)
";
    let mut table = Table::default();
    let (o, _) = read_functional(text, &mut table);
    let positions: Vec<(u32, u32, &str)> = o
        .diagnostics
        .iter()
        .filter_map(|d| match *d {
            Diagnostic::Syntax { line, column, what } => Some((line, column, what)),
            _ => None,
        })
        .collect();
    let expected = [
        (4, 15, "a prefix no Prefix(…) declares"),
        (5, 1, "an axiom expected"),
        (6, 18, "')' expected"),
        (7, 39, "an IRI expected"),
        (
            9,
            40,
            "a data restriction over several properties (OWL 2's datatypes are unary)",
        ),
        (10, 36, "a cardinality that isn't a non-negative integer"),
        (12, 29, "a string without its closing quote"),
        (13, 1, "the ontology's ')' is missing"),
    ];
    assert_eq!(positions, expected);
    // The DL-safe rule is read, with its diagnostic (`nrese_owl::rules`).
    assert_eq!(o.rules.len(), 1);
    assert!(o.diagnostics.contains(&Diagnostic::Rule { rule: 0 }));
    assert!(o.diagnostics.iter().all(Diagnostic::is_fatal));
    let lines = rendered(&o, &table);
    assert_eq!(
        lines,
        vec![
            "ClassAssertion(ex:C ex:c)".to_owned(),
            "SubClassOf(ex:A ex:B)".to_owned()
        ]
    );
}

/// A property chain of no property (review A-1101) is no axiom: the functional syntax
/// reports a syntax error, RDF (`owl:propertyChainAxiom rdf:nil`) a malformed structure,
/// and both read what follows.
#[test]
fn an_empty_property_chain_is_reported_and_left_out() {
    let what = "a property chain without a property";
    let mut table = Table::default();
    let (o, _) = read_functional(
        "Prefix(:=<http://example.com/>)
Ontology(
SubObjectPropertyOf(ObjectPropertyChain() :p)
SubClassOf(:A :B)
)",
        &mut table,
    );
    let syntax = |d: &Diagnostic| matches!(d, Diagnostic::Syntax { what: w, .. } if *w == what);
    let malformed =
        |d: &Diagnostic| matches!(d, Diagnostic::Malformed { what: w, .. } if *w == what);
    let mut wrong = Vec::new();
    if !o.diagnostics.iter().any(syntax) {
        wrong.push(format!("functional: {:?}", o.diagnostics));
    }
    if rendered(&o, &table) != ["SubClassOf(ex:A ex:B)"] {
        wrong.push(format!("functional: {:?}", rendered(&o, &table)));
    }
    let mut table = Table::default();
    let statements = load(
        &mut table,
        "ex:p owl:propertyChainAxiom () . ex:A rdfs:subClassOf ex:B .",
    );
    let o = read(&statements, &table);
    if !o.diagnostics.iter().any(malformed) {
        wrong.push(format!("RDF: {:?}", o.diagnostics));
    }
    if rendered(&o, &table) != ["SubClassOf(ex:A ex:B)"] {
        wrong.push(format!("RDF: {:?}", rendered(&o, &table)));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (*OWL 2 Structural Specification* §9.1.4: `disjointClassExpressions` is two class
/// expressions at least): `DisjointUnion(:C)` and `DisjointUnion(:C :A)` are no axiom: a syntax
/// error, and what follows is read; `DisjointUnion(:C :A :B)` is read without a report. Each
/// case's reading printed.
#[test]
fn a_functional_disjoint_union_of_fewer_than_two_classes_is_a_syntax_error() {
    let mut wrong = Vec::new();
    for (axiom, error) in [
        ("DisjointUnion(:C)", true),
        ("DisjointUnion(:C :A)", true),
        ("DisjointUnion(:C :A :B)", false),
    ] {
        let mut table = Table::default();
        let (o, _) = read_functional(
            &format!("Prefix(:=<http://example.com/>) Ontology({axiom} SubClassOf(:A :B))"),
            &mut table,
        );
        let lines = rendered(&o, &table);
        let diagnostics = &o.diagnostics;
        eprintln!("SHORT DISJOINT UNION {axiom}: read {lines:?}; {diagnostics:?}");
        let syntax = (diagnostics.iter()).any(|d| matches!(d, Diagnostic::Syntax { .. }));
        let kept = lines.iter().any(|l| l.starts_with("DisjointUnion"));
        let read_on = lines.contains(&"SubClassOf(ex:A ex:B)".to_owned());
        let expected = if error { (true, false) } else { (false, true) };
        if (syntax, kept) != expected || o.diagnostics.len() != usize::from(error) || !read_on {
            wrong.push(format!("{axiom}: {lines:?}; {:?}", o.diagnostics));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (*Structural Specification* §9.1.4 gives no rule against two operands that read as one;
/// *Mapping to RDF* Table 16): a disjoint union repeating `:A`, or of `≥ 1 :p` and `≥ 1 :p.⊤`,
/// read from RDF and written back as RDF, or from the functional syntax and written back so,
/// is read as the class equal to that operand and the operand empty (`Disjoint::axioms`), and
/// reads back as the same axioms, with no fatal report on either reading. Each case's readings
/// printed.
#[test]
fn a_disjoint_union_whose_operands_read_as_one_round_trips() {
    let min = |q: &str| {
        format!(
            "[ a owl:Restriction ; owl:onProperty ex:p ; owl:{q}Cardinality \
             \"1\"^^xsd:nonNegativeInteger {} ]",
            if q == "min" {
                ""
            } else {
                "; owl:onClass owl:Thing"
            }
        )
    };
    let mut wrong = Vec::new();
    for (functional, turtle, expected) in [
        (
            "DisjointUnion(ex:C ex:A ex:A)".to_owned(),
            "ex:C owl:disjointUnionOf ( ex:A ex:A ) .".to_owned(),
            &[
                "EquivalentClasses(ex:A ex:C)",
                "SubClassOf(ex:A owl:Nothing)",
            ][..],
        ),
        (
            "Declaration(ObjectProperty(ex:p)) DisjointUnion(ex:C ObjectMinCardinality(1 ex:p) \
             ObjectMinCardinality(1 ex:p owl:Thing))"
                .to_owned(),
            format!(
                "ex:p a owl:ObjectProperty . ex:C owl:disjointUnionOf ( {} {} ) .",
                min("min"),
                min("minQualified")
            ),
            &[
                "Declaration(ObjectProperty(ex:p))",
                "EquivalentClasses(ObjectMinCardinality(1 ex:p owl:Thing) ex:C)",
                "SubClassOf(ObjectMinCardinality(1 ex:p owl:Thing) owl:Nothing)",
            ][..],
        ),
    ] {
        let fatal = |o: &Ontology| o.diagnostics.iter().any(Diagnostic::is_fatal);
        let mut table = Table::default();
        let (o, _) = read_functional(
            &format!("Prefix(ex:=<http://example.com/>) Ontology({functional})"),
            &mut table,
        );
        let text = o.functional_document(None, &|t| ofn_name(&table, t));
        let (back, _) = read_functional(&text, &mut table);
        let (before, after) = (rendered(&o, &table), rendered(&back, &table));
        eprintln!("REPEATED DISJOINT UNION functional {functional}: {before:?}, back {after:?}");
        if before != expected || before != after || fatal(&o) || fatal(&back) {
            wrong.push(format!(
                "functional {functional}: {before:?}, back {after:?}; {:?}",
                back.diagnostics
            ));
        }
        let mut table = Table::default();
        let o = read(&load(&mut table, &turtle), &table);
        let vocabulary = table.vocabulary();
        let statements: Vec<Statement> = (write(&o, &vocabulary, &mut table).into_iter())
            .map(|triple| Statement { triple, graph: 0 })
            .collect();
        let back = read(&statements, &table);
        let (before, after) = (rendered(&o, &table), rendered(&back, &table));
        eprintln!("REPEATED DISJOINT UNION RDF {turtle}: {before:?}, back {after:?}");
        if before != expected || before != after || fatal(&o) || fatal(&back) {
            wrong.push(format!(
                "RDF {turtle}: {before:?}, back {after:?}; {:?}",
                back.diagnostics
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (Structural Specification §2.4, §5.6.1: no IRI of the reserved vocabulary is an
/// individual): a reserved name in a nominal or a `hasValue` whose axiom isn't read (a disjoint
/// union of one class, a syntax error) is no named individual, which the DL engines realise;
/// the data's own individual is.
#[test]
fn a_reserved_name_in_a_nominal_not_read_is_no_named_individual() {
    let mut wrong = Vec::new();
    for expression in ["ObjectOneOf(owl:Thing)", "ObjectHasValue(:r owl:Nothing)"] {
        let mut table = Table::default();
        let (o, _) = read_functional(
            &format!(
                "Prefix(:=<http://example.com/>)
Ontology(
DisjointUnion(:C {expression})
ClassAssertion(:C :a)
)"
            ),
            &mut table,
        );
        let named: Vec<String> = (o.named_individuals().into_iter())
            .map(|t| table.name(t))
            .collect();
        if named != ["ex:a"] {
            wrong.push(format!("{expression}: {named:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An anonymous individual only in a nominal or a `hasValue` (review A-1102) stays
/// anonymous: not among the named individuals (so no key or rule binds it), and reported,
/// since OWL 2 DL takes named individuals there (*OWL 2 Structural Specification* §11.2).
#[test]
fn an_anonymous_individual_in_a_nominal_stays_anonymous() {
    let mut table = Table::default();
    let (o, _) = read_functional(
        "Prefix(:=<http://example.com/>)
Ontology(
SubClassOf(:C ObjectOneOf(_:x))
SubClassOf(:D ObjectHasValue(:r _:y))
ClassAssertion(:C :a)
)",
        &mut table,
    );
    let named: Vec<String> = (o.named_individuals().into_iter())
        .map(|t| table.name(t))
        .collect();
    assert_eq!(named, ["ex:a"]);
    assert_eq!(o.anonymous.len(), 2, "{:?}", o.anonymous);
    let reported: Vec<Term> = (o.diagnostics.iter())
        .filter_map(|d| match d {
            Diagnostic::AnonymousIndividual { node, .. } => Some(*node),
            _ => None,
        })
        .collect();
    assert!(
        reported.len() == 2 && reported.iter().all(|t| o.anonymous.contains(t)),
        "{:?}",
        o.diagnostics
    );
}

/// Fuzzed ontologies of every profile (`nrese_owl::fuzz`) written as documents read back
/// to the same model, and from there to triples and back. `NRESE_FUZZ_CASES` widens it
/// (5,000 for the reader's gate).
#[test]
fn fuzzed_ontologies_round_trip_through_the_functional_syntax() {
    use nrese_owl::fuzz::{self, Name, Profile, Rng, Signature, Sizes};
    let cases = std::env::var("NRESE_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300u64);
    let mut rng = Rng::new(0x2026_1005_0f17);
    for case in 0..cases {
        let mut table = Table::default();
        let mut intern = |name: &Name| match name {
            Name::Iri(iri) => table.iri_id(iri),
            Name::Integer(n) => nrese_owl::Make::literal(
                &mut table,
                &n.to_string(),
                "http://www.w3.org/2001/XMLSchema#integer",
            ),
        };
        let sig = Signature::new(Sizes::default(), &mut intern);
        let profile = match case % 4 {
            0 => Profile::el(),
            1 => Profile {
                data: false,
                ..Profile::sroiq()
            },
            2 => Profile {
                nominals: false,
                chains: false,
                ..Profile::sroiq()
            },
            _ => Profile::sroiq(),
        };
        let o = fuzz::ontology(&mut rng, &sig, profile);
        assert_functional_round_trip(&o, &mut table, &format!("case {case}"));
        let text = o.functional_document(None, &|t| ofn_name(&table, t));
        let (back, _) = read_functional(&text, &mut table);
        let vocabulary = table.vocabulary();
        let statements: Vec<Statement> = write(&back, &vocabulary, &mut table)
            .into_iter()
            .map(|triple| Statement { triple, graph: 0 })
            .collect();
        let again = read(&statements, &table);
        assert_eq!(
            rendered(&binary(&back), &table),
            rendered(&again, &table),
            "case {case}: document → model → triples → model"
        );
    }
}

/// Spec (*OWL 2 Structural Specification* §5.1 and §9.1.4: `owl:Thing` and `owl:Nothing` are
/// classes, and a disjoint union's first argument is a class; *Mapping to RDF* Table 16): a
/// disjoint union on either is read as that class from the functional syntax and from RDF, and
/// written back as the same one statement in both. The model's lines and the written subjects
/// printed.
#[test]
fn a_disjoint_union_on_the_top_or_bottom_class_round_trips() {
    const OWL: &str = "http://www.w3.org/2002/07/owl#";
    let expected = [
        "DisjointUnion(owl:Nothing ex:C ex:D)",
        "DisjointUnion(owl:Thing ex:A ex:B)",
    ];
    let mut table = Table::default();
    let (o, _) = read_functional(
        "Prefix(ex:=<http://example.com/>) Ontology(DisjointUnion(owl:Thing ex:A ex:B) \
         DisjointUnion(owl:Nothing ex:C ex:D))",
        &mut table,
    );
    let from_rdf = read(
        &load(
            &mut table,
            "owl:Thing owl:disjointUnionOf ( ex:A ex:B ) . \
             owl:Nothing owl:disjointUnionOf ( ex:C ex:D ) .",
        ),
        &table,
    );
    let vocabulary = table.vocabulary();
    let union_of = table.iri_id(&format!("{OWL}disjointUnionOf"));
    let mut subjects: Vec<String> = (write(&o, &vocabulary, &mut table).into_iter())
        .filter(|t| t[1] == union_of)
        .map(|t| table.name(t[0]))
        .collect();
    subjects.sort();
    let lines = [rendered(&o, &table), rendered(&from_rdf, &table)];
    eprintln!("DISJOINT UNION read {lines:?}; written on {subjects:?}");
    assert!(o.diagnostics.is_empty(), "{:?}", o.diagnostics);
    assert_eq!(lines, [expected, expected]);
    assert_eq!(
        subjects,
        [format!("<{OWL}Nothing>"), format!("<{OWL}Thing>")]
    );
    assert_functional_round_trip(&o, &mut table, "top and bottom");
    assert_triples_round_trip(&o, &mut table);
}
