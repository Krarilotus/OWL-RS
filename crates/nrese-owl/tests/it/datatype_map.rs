//! The reader against the OWL 2 datatype map, its names written out here from the standard's text.

use std::collections::BTreeSet;

use nrese_owl::vocab::DATA_IRIS;
use nrese_owl::{Axiom, DataRange, Term, TermKind, Terms, read};

use super::{Table, load};

/// Structural Specification §4.1 to §4.8, `rdfs:Literal` (§11.2) and `rdf:langString` (RDF 1.1).
const DATATYPES: &str = "owl:real owl:rational xsd:decimal xsd:integer xsd:nonNegativeInteger \
    xsd:nonPositiveInteger xsd:positiveInteger xsd:negativeInteger xsd:long xsd:int xsd:short xsd:byte \
    xsd:unsignedLong xsd:unsignedInt xsd:unsignedShort xsd:unsignedByte xsd:double xsd:float \
    rdf:PlainLiteral xsd:string xsd:normalizedString xsd:token xsd:language xsd:Name xsd:NCName \
    xsd:NMTOKEN xsd:boolean xsd:hexBinary xsd:base64Binary xsd:anyURI xsd:dateTime xsd:dateTimeStamp \
    rdf:XMLLiteral rdfs:Literal rdf:langString";

/// The constraining facets of §4.1 to §4.7.
const FACETS: &str = "xsd:minInclusive xsd:maxInclusive xsd:minExclusive xsd:maxExclusive xsd:length \
    xsd:minLength xsd:maxLength xsd:pattern rdf:langRange";

fn iri(name: &str) -> String {
    let (prefix, local) = name.split_once(':').expect("a prefixed name");
    let namespace = match prefix {
        "owl" => "http://www.w3.org/2002/07/owl#",
        "rdf" => "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
        "rdfs" => "http://www.w3.org/2000/01/rdf-schema#",
        _ => super::XSD,
    };
    format!("{namespace}{local}")
}

/// A source that finds an IRI's id but can't give an id's text.
struct Wordless<'a>(&'a Table);

impl Terms for Wordless<'_> {
    fn kind(&self, term: Term) -> TermKind {
        self.0.kind(term)
    }
    fn lexical(&self, term: Term) -> Option<String> {
        self.0.lexical(term)
    }
    fn iri(&self, iri: &str) -> Option<Term> {
        self.0.iri(iri)
    }
    fn datatype(&self, term: Term) -> Option<String> {
        self.0.datatype(term)
    }
    fn iri_text(&self, _: Term) -> Option<String> {
        None
    }
}

/// A range of each datatype with each facet is read as that restriction, without a declaration of
/// the datatype, and the reader knows both names by itself where the source can't give them. A
/// facet of XML Schema's that OWL 2 doesn't have (`xsd:totalDigits`) makes no restriction.
#[test]
fn each_datatype_and_facet_of_the_map_is_read_by_name() {
    let range = |datatype: &str, facet: &str| {
        let mut table = Table::default();
        let statements = load(
            &mut table,
            &format!(
                "ex:p a owl:DatatypeProperty ; rdfs:range [ a rdfs:Datatype ;
                    owl:onDatatype {datatype} ; owl:withRestrictions ( [ {facet} \"1\" ] ) ] ."
            ),
        );
        let ontology = read(&statements, &Wordless(&table));
        ontology.axioms.iter().find_map(|axiom| match axiom {
            Axiom::DataPropertyRange(_, range) => match ontology.range(*range) {
                DataRange::Restriction(datatype, facets) => {
                    let name = |term: &Term| ontology.data.iris.get(term).cloned();
                    Some((
                        name(datatype),
                        facets.iter().map(|(f, _)| name(f)).collect::<Vec<_>>(),
                    ))
                }
                _ => None,
            },
            _ => None,
        })
    };
    let (datatypes, facets): (Vec<&str>, Vec<&str>) = (
        DATATYPES.split_whitespace().collect(),
        FACETS.split_whitespace().collect(),
    );
    assert_eq!((datatypes.len(), facets.len()), (35, 9));
    for datatype in &datatypes {
        for facet in &facets {
            let read = range(datatype, facet);
            assert_eq!(
                read,
                Some((Some(iri(datatype)), vec![Some(iri(facet))])),
                "{datatype} {facet}"
            );
        }
    }
    assert_eq!(range("xsd:integer", "xsd:totalDigits"), None);
    let known: BTreeSet<String> = DATA_IRIS.iter().map(|&iri| iri.to_owned()).collect();
    let named: BTreeSet<String> = datatypes.iter().chain(&facets).map(|n| iri(n)).collect();
    assert_eq!(known, named);
    assert_eq!(DATA_IRIS.len(), named.len(), "one twice");
}
