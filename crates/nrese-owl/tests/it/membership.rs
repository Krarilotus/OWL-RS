use nrese_owl::{Axiom, DataRange, Diagnostic, EntityKind, Terms, read};

use super::{Table, load};

/// OWL 2 Structural Specification §11.2 requires each datatype to be built in
/// or defined once without cycles, and restricts the top data property to a
/// superproperty position. Diagnostics identify the restriction that broke.
#[test]
fn datatype_rules_outside_owl2_dl_are_named() {
    let cases = [
        (
            "two definitions",
            "ex:dt a rdfs:Datatype ; owl:equivalentClass xsd:integer, xsd:string .",
            "multiple definitions of a datatype",
        ),
        (
            "cycle",
            "ex:d1 a rdfs:Datatype ; owl:equivalentClass ex:d2 .
             ex:d2 a rdfs:Datatype ; owl:equivalentClass
                 [ a rdfs:Datatype ; owl:unionOf ( ex:d1 xsd:string ) ] .",
            "cyclic datatype definition",
        ),
        (
            "undefined range",
            "ex:d a owl:DatatypeProperty ; rdfs:range ex:dt . ex:dt a rdfs:Datatype .",
            "undefined datatype",
        ),
        (
            "definition of a built-in",
            "rdf:type a owl:Class .
             xsd:integer a rdfs:Datatype ; owl:equivalentClass xsd:string .",
            "definition of a built-in datatype",
        ),
        (
            "top data assertion",
            "ex:x owl:topDataProperty \"v\" .",
            "owl:topDataProperty outside the superproperty position",
        ),
        (
            "undefined declaration",
            "ex:dt a rdfs:Datatype .",
            "undefined datatype",
        ),
        ("built-in declaration", "xsd:integer a rdfs:Datatype .", ""),
        (
            "RDF 1.1 language-tagged string outside the OWL 2 datatype map",
            "rdf:langString a rdfs:Datatype . ex:d a owl:DatatypeProperty ;
             rdfs:range rdf:langString .",
            "undefined datatype",
        ),
        (
            "OWL 2 plain literal in the datatype map",
            "rdf:PlainLiteral a rdfs:Datatype . ex:d a owl:DatatypeProperty ;
             rdfs:range rdf:PlainLiteral .",
            "",
        ),
        (
            "top data superproperty",
            "ex:d a owl:DatatypeProperty ; rdfs:subPropertyOf owl:topDataProperty .",
            "",
        ),
    ];
    let mut wrong = Vec::new();
    for (name, data, expected) in cases {
        let mut terms = Table::default();
        let input = load(&mut terms, data);
        let ontology = read(&input, &terms);
        let fatal: Vec<_> = ontology
            .diagnostics
            .iter()
            .filter(|d| d.is_fatal())
            .map(|d| d.describe(&|t| terms.name(t)))
            .collect();
        let correct = if expected.is_empty() {
            fatal.is_empty()
        } else {
            fatal.iter().any(|d| d.contains(expected))
        };
        if !correct {
            wrong.push(format!("{name}: expected {expected:?}, got {fatal:?}"));
        } else if name == "definition of a built-in" {
            let axiom = ontology
                .diagnostics
                .iter()
                .find_map(|diagnostic| match *diagnostic {
                    Diagnostic::GlobalRestriction { term, axiom, what } if what == expected => {
                        Some((&ontology.axioms[axiom], term))
                    }
                    _ => None,
                });
            assert!(
                matches!(
                    axiom,
                    Some((Axiom::DatatypeDefinition(datatype, _), term)) if *datatype == term
                ),
                "{axiom:?}"
            );
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (§11.2: the top data property only in the superproperty position; each axiom that
/// breaks it is a finding of its own): three assertions of `owl:topDataProperty` are three
/// findings, each naming its own assertion of that property.
#[test]
fn each_top_data_assertion_is_a_finding_of_its_own() {
    const WHAT: &str = "owl:topDataProperty outside the superproperty position";
    let mut terms = Table::default();
    let input = load(
        &mut terms,
        "ex:x owl:topDataProperty \"a\" . ex:y owl:topDataProperty \"b\" .
         ex:z owl:topDataProperty \"c\" .",
    );
    let ontology = read(&input, &terms);
    let mut axioms: Vec<usize> = (ontology.diagnostics.iter())
        .filter_map(|d| match *d {
            Diagnostic::GlobalRestriction { term, axiom, what } if what == WHAT => {
                let named = &ontology.axioms[axiom];
                assert!(
                    matches!(named, Axiom::DataPropertyAssertion(p, _, _) if *p == term),
                    "{named:?}"
                );
                Some(axiom)
            }
            _ => None,
        })
        .collect();
    assert_eq!(axioms.len(), 3, "{:?}", ontology.diagnostics);
    axioms.sort_unstable();
    axioms.dedup();
    assert_eq!(axioms.len(), 3, "each its own assertion");
}

/// Spec (§11.2: each datatype is built in or defined): an undefined datatype that several
/// axioms use, two ranges and its declaration, is one finding, named at the first axiom read
/// that uses it.
#[test]
fn an_undefined_datatype_is_named_at_its_first_use() {
    let mut terms = Table::default();
    let input = load(
        &mut terms,
        "ex:d1 a owl:DatatypeProperty ; rdfs:range ex:dt .
         ex:d2 a owl:DatatypeProperty ; rdfs:range ex:dt . ex:dt a rdfs:Datatype .",
    );
    let ontology = read(&input, &terms);
    let dt = terms.iri("http://example.com/dt").expect("read");
    let uses: Vec<usize> = (ontology.axioms.iter().enumerate())
        .filter(|(_, axiom)| match axiom {
            Axiom::Declaration(EntityKind::Datatype, t) => *t == dt,
            Axiom::DataPropertyRange(_, r) => {
                matches!(ontology.range(*r), DataRange::Datatype(t) if *t == dt)
            }
            _ => false,
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(uses.len(), 3, "setup: {:?}", ontology.axioms);
    let found: Vec<usize> = (ontology.diagnostics.iter())
        .filter_map(|d| match *d {
            Diagnostic::GlobalRestriction { term, axiom, what }
                if term == dt && what == "undefined datatype" =>
            {
                Some(axiom)
            }
            _ => None,
        })
        .collect();
    assert_eq!(found, [uses[0]], "{:?}", ontology.diagnostics);
}
