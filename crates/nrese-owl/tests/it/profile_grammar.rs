//! The OWL 2 profiles' grammars per axiom (`nrese_owl::profile::of`).

use nrese_owl::{Axiom, read_functional};

use super::Table;

/// Spec (OWL 2 Profiles §3.2.3: QL's `subClassExpression` may be a `DataSomeValuesFrom` over
/// a `DataRange`, as its `superClassExpression` may; §3.2.4: a `DataRange` is one of QL's
/// datatypes or an intersection of them; §3.2.1: `xsd:double` isn't one): a data existential is
/// admitted on the left of an axiom over the ranges it is admitted over on its right.
#[test]
fn a_data_existential_is_in_ql_on_either_side_by_its_range() {
    let mut wrong = Vec::new();
    for (range, ql) in [
        ("rdfs:Literal", true),
        ("xsd:integer", true),
        ("DataIntersectionOf(xsd:integer xsd:decimal)", true),
        ("xsd:double", false),
        ("DataIntersectionOf(xsd:integer xsd:double)", false),
        ("DataOneOf(\"1\"^^xsd:integer)", false),
        (
            "DatatypeRestriction(xsd:integer xsd:minInclusive \"1\"^^xsd:integer)",
            false,
        ),
    ] {
        let some = format!("DataSomeValuesFrom(:d {range})");
        for axiom in [
            format!("SubClassOf({some} :A)"),
            format!("DisjointClasses({some} :A)"),
            format!("SubClassOf(:A {some})"),
        ] {
            let text = format!(
                "Prefix(:=<http://example.com/>)\n\
                 Prefix(xsd:=<http://www.w3.org/2001/XMLSchema#>)\n\
                 Prefix(rdfs:=<http://www.w3.org/2000/01/rdf-schema#>)\n\
                 Ontology(Declaration(DataProperty(:d)) {axiom})"
            );
            let mut table = Table::default();
            let (ontology, _) = read_functional(&text, &mut table);
            let mut read = ontology.axioms.iter();
            let read = read.find(|a| !matches!(a, Axiom::Declaration(..)));
            let read = read.unwrap_or_else(|| panic!("{axiom}: {:?}", ontology.diagnostics));
            if nrese_owl::profile::of(&ontology, read).ql != ql {
                wrong.push(format!("{axiom}: must be {ql}"));
            }
        }
    }
    assert!(wrong.is_empty(), "in QL or not:\n{}", wrong.join("\n"));
}
