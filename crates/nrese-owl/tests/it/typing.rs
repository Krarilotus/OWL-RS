//! OWL 2 DL's typing constraints (*Structural Specification* §5.8.1): an IRI used as an
//! object, a data or an annotation property is used as no other of the three, and a class
//! is no datatype (`nrese_owl::typing`). Every slot an axiom, a class expression, a data
//! range or a rule atom has gives its name a kind; so does a statement read past as an
//! annotation (*Mapping to RDF* Table 10). A name with two kinds is reported, with whether
//! more than an assertion names it.
//!
//! And the reader's account of a structure no axiom uses ([`Diagnostic::Unused`]): whether
//! the OWL 2 RL rules may read more of it than one structure says.

use nrese_owl::typing::{TwoKinds, two_kinds};
use nrese_owl::{Diagnostic, EntityKind, Ontology, Term, Terms, read, read_functional};

use super::functional::EVERYTHING;
use super::{Table, load};

const OBJECT_DATA: [EntityKind; 2] = [EntityKind::ObjectProperty, EntityKind::DataProperty];
const OBJECT_ANNOTATION: [EntityKind; 2] =
    [EntityKind::ObjectProperty, EntityKind::AnnotationProperty];
const DATA_ANNOTATION: [EntityKind; 2] = [EntityKind::DataProperty, EntityKind::AnnotationProperty];
const CLASS_DATATYPE: [EntityKind; 2] = [EntityKind::Class, EntityKind::Datatype];

/// A name used as two kinds: its local name in `ex:`, the kinds, whether an axiom names it.
type Report = (String, [EntityKind; 2], bool);

/// `ontology`'s names used as two kinds.
fn reported(ontology: &Ontology, table: &Table) -> Vec<Report> {
    let local = |t: Term| {
        let iri = table.iri_text(t).unwrap_or_else(|| format!("#{t}"));
        iri.strip_prefix(super::EX)
            .map_or(iri.clone(), str::to_owned)
    };
    (two_kinds(ontology).into_iter())
        .map(|t: TwoKinds| (local(t.term), t.kinds, t.by_axiom))
        .collect()
}

/// The names used as two kinds in a functional-syntax document of `annotations`, `:x`
/// declared `kind`, and `axiom`.
fn functional(annotations: &str, kind: &str, axiom: &str) -> Vec<Report> {
    let text = format!(
        "Prefix(:=<http://example.com/>)\nPrefix(xsd:=<http://www.w3.org/2001/XMLSchema#>)\n\
         Ontology({annotations}\nDeclaration({kind}(:x))\n{axiom}\n)"
    );
    let mut table = Table::default();
    let (ontology, _) = read_functional(&text, &mut table);
    reported(&ontology, &table)
}

/// The names used as two kinds in Turtle statements.
fn turtle(statements: &str) -> Vec<Report> {
    let mut table = Table::default();
    let read_from = load(&mut table, statements);
    reported(&read(&read_from, &table), &table)
}

/// Spec (§5.8.1, with *Structural Specification* §§8-10 for where each kind stands): every
/// slot of every axiom, class expression, data range and rule atom that holds an object
/// property, a data property, a class or a datatype, and every place of an annotation, gives
/// its name that kind. `:x`, declared one kind, in a slot of the other kind of its pair, is
/// one name used as two kinds, named by an axiom (its declaration at least); no other name
/// is reported.
#[test]
fn every_slot_of_every_axiom_is_typed() {
    let object_slots = [
        "SubObjectPropertyOf(:x :q)",
        "SubObjectPropertyOf(:q :x)",
        "SubObjectPropertyOf(ObjectPropertyChain(:q :x) :q)",
        "EquivalentObjectProperties(:x :q)",
        "DisjointObjectProperties(:x :q)",
        "InverseObjectProperties(:x :q)",
        "ObjectPropertyDomain(:x :C)",
        "ObjectPropertyRange(ObjectInverseOf(:x) :C)",
        "FunctionalObjectProperty(:x)",
        "TransitiveObjectProperty(:x)",
        "HasKey(:C (:x) ())",
        "ObjectPropertyAssertion(:x :a :b)",
        "NegativeObjectPropertyAssertion(:x :a :b)",
        "SubClassOf(:C ObjectSomeValuesFrom(:x :C))",
        "SubClassOf(:C ObjectAllValuesFrom(:x :C))",
        "SubClassOf(:C ObjectMinCardinality(1 :x :C))",
        "SubClassOf(:C ObjectMaxCardinality(1 :x))",
        "SubClassOf(:C ObjectExactCardinality(1 :x :C))",
        "SubClassOf(:C ObjectHasValue(:x :a))",
        "SubClassOf(:C ObjectHasSelf(:x))",
        "ClassAssertion(ObjectSomeValuesFrom(:x :C) :a)",
        "DLSafeRule(Body(ObjectPropertyAtom(:x Variable(:v) Variable(:w))) Head())",
    ];
    let data_slots = [
        "SubDataPropertyOf(:x :d)",
        "SubDataPropertyOf(:d :x)",
        "EquivalentDataProperties(:x :d)",
        "DisjointDataProperties(:x :d)",
        "DataPropertyDomain(:x :C)",
        "DataPropertyRange(:x xsd:string)",
        "FunctionalDataProperty(:x)",
        "HasKey(:C () (:x))",
        "DataPropertyAssertion(:x :a \"v\")",
        "NegativeDataPropertyAssertion(:x :a \"v\")",
        "SubClassOf(:C DataSomeValuesFrom(:x xsd:string))",
        "SubClassOf(:C DataAllValuesFrom(:x xsd:string))",
        "SubClassOf(:C DataMinCardinality(1 :x))",
        "SubClassOf(:C DataMaxCardinality(1 :x xsd:string))",
        "SubClassOf(:C DataExactCardinality(1 :x))",
        "SubClassOf(:C DataHasValue(:x \"v\"))",
        "DLSafeRule(Body(DataPropertyAtom(:x Variable(:v) Variable(:w))) Head())",
    ];
    let class_slots = [
        "SubClassOf(:x :C)",
        "SubClassOf(:C :x)",
        "EquivalentClasses(:x :C)",
        "DisjointClasses(:x :C)",
        "DisjointUnion(:C :x :D)",
        "ClassAssertion(:x :a)",
        "ClassAssertion(ObjectComplementOf(:x) :a)",
        "ObjectPropertyDomain(:q :x)",
        "ObjectPropertyRange(:q :x)",
        "DataPropertyDomain(:d :x)",
        "HasKey(:x (:q) ())",
        "SubClassOf(:C ObjectIntersectionOf(:x :D))",
        "SubClassOf(:C ObjectUnionOf(:x :D))",
        "SubClassOf(:C ObjectComplementOf(:x))",
        "SubClassOf(:C ObjectSomeValuesFrom(:q :x))",
        "SubClassOf(:C ObjectAllValuesFrom(:q :x))",
        "SubClassOf(:C ObjectMinCardinality(1 :q :x))",
        "SubClassOf(:C ObjectMaxCardinality(1 :q :x))",
        "SubClassOf(:C ObjectExactCardinality(1 :q :x))",
        "DLSafeRule(Body(ClassAtom(:x Variable(:v))) Head())",
    ];
    let datatype_slots = [
        "DataPropertyRange(:d :x)",
        "DatatypeDefinition(:x xsd:string)",
        "DataPropertyRange(:d DatatypeRestriction(:x xsd:minLength \"1\"^^xsd:integer))",
        "DataPropertyRange(:d DataIntersectionOf(:x xsd:string))",
        "DataPropertyRange(:d DataUnionOf(:x xsd:string))",
        "DataPropertyRange(:d DataComplementOf(:x))",
        "SubClassOf(:C DataSomeValuesFrom(:d :x))",
        "SubClassOf(:C DataAllValuesFrom(:d :x))",
        "SubClassOf(:C DataMaxCardinality(1 :d :x))",
        "DLSafeRule(Body(DataRangeAtom(:x Variable(:w))) Head())",
    ];
    let annotation_slots = [
        "AnnotationAssertion(:x :a \"v\")",
        "AnnotationAssertion(Annotation(:x \"v\") rdfs:label :a \"w\")",
        "SubClassOf(Annotation(:x \"v\") :C :D)",
        "Declaration(Annotation(:x \"v\") Class(:E))",
        "SubAnnotationPropertyOf(:x rdfs:comment)",
        "SubAnnotationPropertyOf(rdfs:comment :x)",
        "AnnotationPropertyDomain(:x :C)",
        "AnnotationPropertyRange(:x xsd:string)",
    ];
    let rows = [
        ("DataProperty", &object_slots[..], OBJECT_DATA),
        ("ObjectProperty", &data_slots[..], OBJECT_DATA),
        ("Datatype", &class_slots[..], CLASS_DATATYPE),
        ("Class", &datatype_slots[..], CLASS_DATATYPE),
        ("ObjectProperty", &annotation_slots[..], OBJECT_ANNOTATION),
    ];
    let mut wrong = Vec::new();
    for (kind, slots, pair) in rows {
        for axiom in slots {
            let found = functional("", kind, axiom);
            if found != [("x".to_owned(), pair, true)] {
                wrong.push(format!("{kind} :x in {axiom}: {found:?}"));
            }
        }
    }
    // The ontology's own annotation.
    let found = functional("Annotation(:x \"v\")", "ObjectProperty", "");
    if found != [("x".to_owned(), OBJECT_ANNOTATION, true)] {
        wrong.push(format!("ObjectProperty :x in the header: {found:?}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (*Mapping to RDF* Table 10: `x *:y xlt` is an annotation only where `*:y` is an
/// annotation property; Table 4: `owl:imports` and `owl:versionIRI` are the header's
/// vocabulary, no annotation): a statement on the ontology whose property is declared an object
/// or a data property is that property's assertion about the ontology's IRI, read as any
/// other; one of an annotation property, or of an undeclared one (as the W3C test cases read
/// it, FS2RDF-ontology-annotation-annotation-ar), is an annotation.
#[test]
fn a_header_statement_is_an_annotation_only_by_its_property() {
    let mut table = Table::default();
    let statements = load(
        &mut table,
        r#"
        ex:p a owl:ObjectProperty . ex:d a owl:DatatypeProperty .
        ex:ont a owl:Ontology ; ex:p ex:b ; ex:d "v" ; rdfs:label "o" ; ex:note "n" ;
            owl:imports ex:o2 ; owl:versionIRI ex:ont1 .
        "#,
    );
    let ontology = read(&statements, &table);
    let id = |local: &str| table.iri(&format!("{}{local}", super::EX)).expect("a term");
    let (p, d, ont, b) = (id("p"), id("d"), id("ont"), id("b"));
    let v = statements
        .iter()
        .find(|s| s.triple[1] == d)
        .expect("ex:d's statement")
        .triple[2];
    assert!(
        ontology
            .axioms
            .contains(&nrese_owl::Axiom::ObjectPropertyAssertion(p, ont, b)),
        "{:?}",
        ontology.axioms
    );
    assert!(
        ontology
            .axioms
            .contains(&nrese_owl::Axiom::DataPropertyAssertion(d, ont, v)),
        "{:?}",
        ontology.axioms
    );
    let label = table.iri("http://www.w3.org/2000/01/rdf-schema#label");
    let uses: Vec<Option<Term>> = ontology.annotation_uses.iter().copied().map(Some).collect();
    assert_eq!(uses, [label, Some(id("note"))], "rdfs:label and ex:note");
    let diagnostics = &ontology.diagnostics;
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

/// Spec (*Mapping to RDF* Tables 4 and 10, W3C FS2RDF-ontology-annotation-annotation-ar):
/// an anonymous ontology's undeclared header property reads as an annotation alongside
/// logical assertions with declared properties, even when its type statement comes last.
#[test]
fn an_anonymous_header_keeps_its_annotation_among_logical_statements() {
    let mut table = Table::default();
    let mut statements = load(
        &mut table,
        r#"
        ex:p a owl:ObjectProperty . ex:d a owl:DatatypeProperty .
        _:ont ex:note "n" ; ex:d "v" ; a owl:Ontology .
        "#,
    );
    let [header, note, _] = statements[2].triple;
    let [_, data, value] = statements[3].triple;
    let property = statements[0].triple[0];
    let mut typing = statements.pop().expect("ontology type");
    typing.graph = table.iri_id(&format!("{}header", super::EX));
    use nrese_owl::Axiom::{DataPropertyAssertion, Declaration, ObjectPropertyAssertion};
    let mut expected = vec![
        Declaration(EntityKind::ObjectProperty, property),
        Declaration(EntityKind::DataProperty, data),
        DataPropertyAssertion(data, header, value),
    ];
    for i in 0..512 {
        let object = table.iri_id(&format!("{}spoke{i}", super::EX));
        statements.push(super::Statement {
            triple: [header, property, object],
            graph: 0,
        });
        expected.push(ObjectPropertyAssertion(property, header, object));
    }
    statements.push(typing);
    expected.sort_unstable();

    let ontology = read(&statements, &table);
    assert_eq!(ontology.axioms, expected);
    assert_eq!(ontology.annotation_uses, [note].into());
    assert_eq!(ontology.annotations, 2);
}

/// Spec (*Mapping to RDF* Tables 10 and 17, §3.2.5): the properties of the statements read
/// past as annotations, of an annotated axiom's reification but its vocabulary, and of an
/// annotation property's sub-property axiom, are annotation properties' uses; the
/// reification's `rdf:type` and roles are not.
#[test]
fn the_statements_read_past_are_annotation_property_uses() {
    let mut table = Table::default();
    let statements = load(
        &mut table,
        r#"
        ex:note a owl:AnnotationProperty .
        ex:a ex:note "n" ; rdfs:comment "c" .
        ex:A rdfs:subClassOf ex:B .
        [] a owl:Axiom ; owl:annotatedSource ex:A ; owl:annotatedProperty rdfs:subClassOf ;
            owl:annotatedTarget ex:B ; ex:why "w" .
        ex:sub rdfs:subPropertyOf rdfs:label .
        "#,
    );
    let ontology = read(&statements, &table);
    let mut uses: Vec<String> = (ontology.annotation_uses.iter())
        .map(|&t| table.iri_text(t).expect("an IRI"))
        .collect();
    uses.sort();
    let ex = |l: &str| format!("{}{l}", super::EX);
    let rdfs = |l: &str| format!("http://www.w3.org/2000/01/rdf-schema#{l}");
    let mut expected = vec![
        ex("note"),
        ex("sub"),
        ex("why"),
        rdfs("comment"),
        rdfs("label"),
    ];
    expected.sort();
    assert_eq!(uses, expected);
}

/// Spec (§5.8.1; the D16-1034 runs at the line): a property read as an object property by an
/// axiom and as a data property by a literal value (prp-dom then types the literal's
/// subject); an annotation property made functional (prp-fp equates its values); one in a
/// restriction (cls-hv2 types its subjects): each named by an axiom. An undeclared property
/// with literal and IRI values and no axiom: used as two kinds by assertions alone.
#[test]
fn a_name_used_as_two_kinds_is_reported_with_whether_an_axiom_names_it() {
    for (what, statements, expected) in [
        (
            "a domain, a literal and a node",
            "ex:C a owl:Class . ex:p rdfs:domain ex:C . ex:a ex:p \"x\" . ex:b ex:p ex:c .",
            ("p", OBJECT_DATA, true),
        ),
        (
            "a functional annotation property",
            "ex:q a owl:AnnotationProperty , owl:FunctionalProperty . ex:a ex:q ex:x , ex:y .",
            ("q", OBJECT_ANNOTATION, true),
        ),
        (
            "an annotation property in a restriction",
            "ex:q a owl:AnnotationProperty . ex:C owl:equivalentClass \
             [ a owl:Restriction ; owl:onProperty ex:q ; owl:hasValue ex:b ] . ex:a ex:q ex:b .",
            ("q", OBJECT_ANNOTATION, true),
        ),
        (
            "literal and node values, no axiom",
            "ex:a ex:creator \"N\" . ex:b ex:creator ex:n .",
            ("creator", OBJECT_DATA, false),
        ),
        (
            "a declared class used as a datatype",
            "ex:T a owl:Class , rdfs:Datatype . ex:p a owl:DatatypeProperty ; rdfs:range ex:T .",
            ("T", CLASS_DATATYPE, true),
        ),
    ] {
        let (name, pair, by_axiom) = expected;
        assert_eq!(
            turtle(statements),
            [(name.to_owned(), pair, by_axiom)],
            "{what}"
        );
    }
}

/// Spec (§5.8.1; *Mapping to RDF* Table 17: `*:a rdfs:subPropertyOf *:b` of an annotation
/// property is `SubAnnotationPropertyOf(*:a *:b)`, its two operands annotation properties): an
/// annotation axiom names both its properties, so its super-property, an object property's
/// assertion's too, is a name of two kinds an axiom reads; in RDF and in the functional
/// syntax.
#[test]
fn an_annotation_axiom_names_both_its_properties() {
    let expected = [("p".to_owned(), OBJECT_ANNOTATION, true)];
    assert_eq!(
        turtle("ex:note a owl:AnnotationProperty ; rdfs:subPropertyOf ex:p . ex:a ex:p ex:b ."),
        expected,
        "RDF"
    );
    assert_eq!(
        functional(
            "",
            "AnnotationProperty",
            "SubAnnotationPropertyOf(:x :p) ObjectPropertyAssertion(:p :a :b)"
        ),
        expected,
        "the functional syntax"
    );
}

/// Spec (*Mapping to RDF* Table 10: a statement about the ontology is an annotation unless its
/// property is an object or data property; a characteristic such as `owl:TransitiveProperty`
/// reads its subject as an object property but declares nothing, Structural Specification
/// §5.8): a header statement of a property only made transitive is an annotation, so the
/// property is a name of two kinds, which its characteristic, an axiom, reads.
#[test]
fn a_characteristic_declares_no_property_for_the_header() {
    assert_eq!(
        turtle("ex:p a owl:TransitiveProperty . ex:ont a owl:Ontology ; ex:p ex:b ."),
        [("p".to_owned(), OBJECT_ANNOTATION, true)]
    );
}

/// Spec (Structural Specification §5.8, Table 5: OWL 2 declares `owl:topObjectProperty` an
/// object property; *Mapping to RDF* Table 10: a statement about the ontology whose property
/// is an object property is no annotation): a header statement of the built-in object
/// property is an assertion, and no name is of two kinds.
#[test]
fn a_built_in_property_on_the_header_is_no_annotation() {
    assert_eq!(
        turtle("ex:ont a owl:Ontology ; owl:topObjectProperty ex:b ."),
        Vec::<Report>::new()
    );
}

/// Spec (§5.8.1 constrains properties, classes and datatypes only; §5.9: a name may be an
/// individual and a class or a property, and a class and an object property): no name of a
/// valid OWL 2 DL ontology is reported. Every construct of the functional syntax; a class and
/// a property used as individuals and a class as a property; a declared object property's
/// statement on the ontology; annotations of an annotation property only.
#[test]
fn no_name_of_a_valid_ontology_is_reported() {
    let mut table = Table::default();
    let (everything, _) = read_functional(EVERYTHING, &mut table);
    assert_eq!(reported(&everything, &table), []);
    let found = turtle(
        r#"
        ex:C a owl:Class . ex:p a owl:ObjectProperty ; rdfs:domain ex:C .
        ex:a a ex:C ; ex:p ex:C , ex:p ; rdfs:label "a" .
        ex:C ex:p ex:b . ex:a ex:C ex:b .
        ex:ont a owl:Ontology ; ex:p ex:b ; rdfs:comment "o" .
        ex:note a owl:AnnotationProperty . ex:C ex:note "n" . ex:p ex:note ex:b .
        "#,
    );
    assert_eq!(found, []);
}

/// The reader's [`Diagnostic::Unused`] for the blank node that is the subject of
/// `property`'s statement, as `reads_more`.
fn unused(turtle: &str, property: &str) -> Option<bool> {
    let mut table = Table::default();
    let statements = load(&mut table, turtle);
    let ontology = read(&statements, &table);
    let p = table.iri(property).expect("the property");
    let node = statements
        .iter()
        .find(|s| s.triple[1] == p)
        .expect("its statement")
        .triple[0];
    ontology.diagnostics.iter().find_map(|d| match *d {
        Diagnostic::Unused {
            node: n,
            reads_more,
            ..
        } if n == node => Some(reads_more),
        _ => None,
    })
}

const OWL: &str = "http://www.w3.org/2002/07/owl#";

/// Spec (*Mapping to RDF* Tables 12 and 13: a blank node of a structure has one form; OWL 2
/// RL's rules read a node by each form it has, prp-npa1 and prp-npa2 a negative assertion's
/// three statements untyped, and eq-rep-s and eq-rep-o copy statements along an equality):
/// a structure no axiom uses may be read as more than one structure where it has two forms,
/// a structure property twice, two restriction fillers, a negative assertion's statements,
/// or where it is also an individual of a read axiom; one form alone reads as one.
#[test]
fn an_unused_structure_reads_more_by_its_forms_or_as_an_individual() {
    let on = format!("{OWL}onProperty");
    let intersection = format!("{OWL}intersectionOf");
    let source = format!("{OWL}sourceIndividual");
    for (what, statements, property, expected) in [
        (
            "two forms",
            "_:x owl:intersectionOf ( ex:A ex:B ) ; owl:onProperty ex:p ; \
             owl:allValuesFrom ex:D .",
            &intersection,
            true,
        ),
        (
            "two set operators",
            "_:x owl:intersectionOf ( ex:A ex:B ) ; owl:unionOf ( ex:C ex:D ) .",
            &intersection,
            true,
        ),
        (
            "two fillers",
            "_:r owl:onProperty ex:p ; owl:hasValue ex:b ; owl:allValuesFrom ex:D .",
            &on,
            true,
        ),
        (
            "a structure property twice",
            "_:r owl:onProperty ex:p , ex:q ; owl:someValuesFrom ex:C .",
            &on,
            true,
        ),
        (
            "a negative assertion untyped",
            "_:n owl:sourceIndividual ex:a ; owl:assertionProperty ex:p ; \
             owl:targetIndividual ex:b .",
            &source,
            true,
        ),
        (
            "an individual of an equality",
            "_:x owl:intersectionOf ( ex:A ex:B ) . _:z owl:onProperty ex:p ; \
             owl:allValuesFrom ex:D . _:x owl:sameAs _:z . ex:x a ex:A , ex:B . ex:x ex:p ex:y .",
            &on,
            true,
        ),
        (
            "one form",
            "ex:p a owl:ObjectProperty . _:r owl:onProperty ex:p ; owl:someValuesFrom ex:C .",
            &on,
            false,
        ),
        (
            "one set operator",
            "_:x owl:intersectionOf ( ex:A ex:B ) .",
            &intersection,
            false,
        ),
    ] {
        assert_eq!(unused(statements, property), Some(expected), "{what}");
    }
}

/// Each name of two kinds and each kind of unused structure of `ontology` (one that reads
/// more, one that doesn't): the name, whether an axiom names it (or the structure reads more),
/// whether it is fatal and whether the rules read it otherwise.
fn treated(ontology: &Ontology, table: &Table) -> Vec<(String, bool, bool, bool)> {
    let name = |t: Term| table.iri_text(t).unwrap_or_default().replace(super::EX, "");
    let mut found: Vec<_> = (ontology.diagnostics.iter())
        .filter_map(|d| {
            let (n, more) = match *d {
                Diagnostic::TwoKinds { term, by_axiom, .. } => (name(term), by_axiom),
                Diagnostic::Unused { reads_more, .. } => ("unused".to_owned(), reads_more),
                _ => return None,
            };
            Some((n, more, d.is_fatal(), d.reads_otherwise()))
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Spec (the treatment of each kind, `nrese_owl::Treatments`; theorem PR1 of OWL 2 Profiles
/// §4.3 needs the graph to be the mapping of the ontology read): by default a name of two kinds
/// an axiom names is fatal; one only assertions name is counted, neither fatal nor read
/// otherwise; a structure no axiom uses that reads more is read otherwise and not fatal, and
/// one that doesn't is counted. A setting gives each kind its own treatment.
#[test]
fn each_kind_takes_its_treatment() {
    use nrese_owl::{Strict, Treatment, Treatments};
    let mut table = Table::default();
    let statements = load(
        &mut table,
        "ex:C a owl:Class . ex:p rdfs:domain ex:C . ex:a ex:p \"x\" . ex:b ex:p ex:c . \
         ex:a ex:creator \"N\" . ex:b ex:creator ex:n . \
         _:x owl:intersectionOf ( ex:A ex:B ) ; owl:onProperty ex:p ; owl:allValuesFrom ex:D . \
         _:y owl:unionOf ( ex:A ex:B ) .",
    );
    let mut ontology = read(&statements, &table);
    assert_eq!(
        treated(&ontology, &table),
        [
            ("creator".to_owned(), false, false, false),
            ("p".to_owned(), true, true, true),
            ("unused".to_owned(), false, false, false),
            ("unused".to_owned(), true, false, true),
        ],
        "the defaults"
    );
    ontology.treat(&Treatments {
        two_kinds_by_axiom: Strict::OffRoute,
        two_kinds_bare: Treatment::Fatal,
        unused_reads_more: Strict::Fatal,
    });
    assert_eq!(
        treated(&ontology, &table),
        [
            ("creator".to_owned(), false, true, true),
            ("p".to_owned(), true, false, true),
            ("unused".to_owned(), false, false, false),
            ("unused".to_owned(), true, true, true),
        ],
        "as set"
    );
}

/// `n` object assertions of `:p`, each between fresh individuals, in the functional syntax.
fn object_assertions(n: usize) -> String {
    (0..n)
        .map(|i| format!("ObjectPropertyAssertion(:p :a{i} :b{i})\n"))
        .collect()
}

/// Spec (§5.8.1; [`TwoKinds::by_axiom`]: a name is named by an axiom where anything other
/// than an assertion gives it one of its two kinds): a property in 200 object assertions and
/// one data assertion is of two kinds; an object property domain makes the pair named by an
/// axiom, whether it comes before the assertions or after them, and without it the pair is
/// named by assertions alone. However often a kind repeats, the report is the same.
#[test]
fn repeated_assertions_keep_whether_an_axiom_names_a_name_of_two_kinds() {
    let objects = object_assertions(200);
    let data = "DataPropertyAssertion(:p :a0 \"v\")";
    let domain = "ObjectPropertyDomain(:p :C)";
    for (what, axioms, by_axiom) in [
        (
            "the domain after",
            format!("{objects}{data}\n{domain}"),
            true,
        ),
        (
            "the domain before",
            format!("{domain}\n{objects}{data}"),
            true,
        ),
        ("no domain", format!("{objects}{data}"), false),
    ] {
        assert_eq!(
            functional("", "Class", &axioms),
            [("p".to_owned(), OBJECT_DATA, by_axiom)],
            "{what}"
        );
    }
}

/// Spec (§5.8.1; a restriction or a set operator in an assertion's class is read as an axiom
/// reads it): a class in 200 class assertions, alone and inside an intersection, that is also
/// a data property's range is one report of a class used as a datatype, and without the range
/// there is none. A property in 200 assertions' restrictions and in one data assertion is of
/// two kinds named by an axiom: the restriction is read as an axiom's.
#[test]
fn repeated_class_assertions_keep_each_kind_of_their_names() {
    let classes: String = (0..200)
        .map(|i| {
            format!("ClassAssertion(:C :a{i}) ClassAssertion(ObjectIntersectionOf(:C :E) :b{i})\n")
        })
        .collect();
    assert_eq!(
        functional("", "Class", &format!("{classes}DataPropertyRange(:d :C)")),
        [("C".to_owned(), CLASS_DATATYPE, true)],
        "with the range"
    );
    assert_eq!(
        functional("", "Class", &classes),
        Vec::<Report>::new(),
        "without the range"
    );
    let restrictions: String = (0..200)
        .map(|i| format!("ClassAssertion(ObjectSomeValuesFrom(:p :D) :a{i})\n"))
        .collect();
    assert_eq!(
        functional(
            "",
            "Class",
            &format!("{restrictions}DataPropertyAssertion(:p :a0 \"v\")")
        ),
        [("p".to_owned(), OBJECT_DATA, true)],
        "a restriction's property"
    );
}

/// Spec (§5.8.1): a name used as two kinds by assertions alone is one report, named by no
/// axiom, however many assertions use it: 1,000 literal values and 1,000 IRI values of
/// `ex:creator`, interleaved.
#[test]
fn a_name_of_two_kinds_in_many_assertions_is_one_report() {
    let statements: String = (0..1000)
        .map(|i| format!("ex:a{i} ex:creator \"n{i}\" . ex:b{i} ex:creator ex:n{i} .\n"))
        .collect();
    assert_eq!(
        turtle(&statements),
        [("creator".to_owned(), OBJECT_DATA, false)]
    );
}

/// Spec ([`two_kinds`]: the report is by term, then pair, the pairs in the order of
/// [`nrese_owl::typing::PAIRS`]): 50 names each declared an object and a data property, and
/// one declared an object, a data and an annotation property, give one report each, in
/// ascending term order, and the third name its three pairs in the order of `PAIRS`
/// (object/data, object/annotation, data/annotation).
#[test]
fn the_report_is_by_term_then_by_pair() {
    let mut text = String::from("Prefix(:=<http://example.com/>)\nOntology(\n");
    for i in 0..50 {
        text.push_str(&format!(
            "Declaration(ObjectProperty(:p{i})) Declaration(DataProperty(:p{i}))\n"
        ));
    }
    text.push_str(
        "Declaration(ObjectProperty(:q)) Declaration(DataProperty(:q)) \
         Declaration(AnnotationProperty(:q))\n)",
    );
    let mut table = Table::default();
    let (ontology, _) = read_functional(&text, &mut table);
    let term = |name: &str| {
        table
            .iri(&format!("http://example.com/{name}"))
            .expect(name)
    };
    let q = term("q");
    let mut expected: Vec<(Term, [EntityKind; 2])> = (0..50)
        .map(|i| (term(&format!("p{i}")), OBJECT_DATA))
        .collect();
    expected.sort_by_key(|&(t, _)| t);
    let at = expected.partition_point(|&(t, _)| t < q);
    for (k, kinds) in [OBJECT_DATA, OBJECT_ANNOTATION, DATA_ANNOTATION]
        .into_iter()
        .enumerate()
    {
        expected.insert(at + k, (q, kinds));
    }
    let found: Vec<(Term, [EntityKind; 2])> = two_kinds(&ontology)
        .into_iter()
        .map(|t| (t.term, t.kinds))
        .collect();
    assert_eq!(found, expected);
}

/// Spec (§5.8.1: no IRI is both a class and a datatype; §5.1: `owl:Thing` and `owl:Nothing`
/// are classes): either one used as a datatype is a name of two kinds, named by an axiom,
/// whether anything else says it is a class or not; used as the classes they are, they have
/// one kind.
#[test]
fn a_built_in_class_used_as_a_datatype_has_two_kinds() {
    let owl = |local: &str| format!("http://www.w3.org/2002/07/owl#{local}");
    for (statements, name) in [
        ("owl:Thing a rdfs:Datatype .", "Thing"),
        ("owl:Nothing a rdfs:Datatype .", "Nothing"),
        (
            "ex:d a owl:DatatypeProperty ; rdfs:range owl:Thing .",
            "Thing",
        ),
    ] {
        assert_eq!(
            turtle(statements),
            [(owl(name), CLASS_DATATYPE, true)],
            "{statements}"
        );
    }
    assert_eq!(
        turtle("ex:C rdfs:subClassOf owl:Thing . owl:Nothing a owl:Class ; rdfs:subClassOf ex:C ."),
        Vec::<Report>::new(),
        "as classes"
    );
}

/// Spec (§2.4: of the reserved vocabulary only `owl:Thing` and `owl:Nothing` are classes; §5.2:
/// `rdfs:Literal` and the names of the datatype map are datatypes): one of these datatypes used
/// as a class is reported as a reserved name, in every place of a class, and the axiom that
/// uses it so is left out; no name of two kinds is left to report. Used as a data range, it is
/// no finding.
#[test]
fn a_built_in_datatype_used_as_a_class_is_reported_as_reserved() {
    let range = "ex:d a owl:DatatypeProperty ; rdfs:range";
    let mut wrong = Vec::new();
    for datatype in ["rdfs:Literal", "xsd:string"] {
        for (statement, reserved) in [
            (format!("{datatype} a owl:Class ."), true),
            (format!("ex:C rdfs:subClassOf {datatype} ."), true),
            (format!("{datatype} rdfs:subClassOf ex:C ."), true),
            (format!("ex:a a {datatype} ."), true),
            (
                format!(
                    "ex:q a owl:ObjectProperty . ex:C rdfs:subClassOf \
                     [ a owl:Restriction ; owl:onProperty ex:q ; owl:allValuesFrom {datatype} ] ."
                ),
                true,
            ),
            (String::new(), false),
        ] {
            let mut table = Table::default();
            let read_from = load(&mut table, &format!("{range} {datatype} . {statement}"));
            let ontology = read(&read_from, &table);
            let found: Vec<Option<String>> = (ontology.diagnostics.iter())
                .map(|d| match d {
                    Diagnostic::Reserved { term } => table.iri_text(*term),
                    _ => None,
                })
                .collect();
            let local = &datatype[datatype.find(':').expect("a prefix")..].replace(':', "#");
            let named = |iri: &Option<String>| iri.as_ref().is_some_and(|iri| iri.ends_with(local));
            let as_expected = found.len() == usize::from(reserved) && found.iter().all(named);
            let kinds = reported(&ontology, &table);
            let kept = (ontology.axioms.iter())
                .filter(|a| !matches!(a, nrese_owl::Axiom::Declaration(..)))
                .count();
            // The property's range alone.
            if !as_expected || !kinds.is_empty() || kept != 1 {
                wrong.push(format!(
                    "{datatype}, {statement:?}: {kept} axioms kept, {:?}, two kinds {kinds:?}",
                    ontology.diagnostics
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
