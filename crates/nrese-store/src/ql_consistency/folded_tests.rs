use super::tests::PREFIXES;
use super::*;
use nrese_rdf_io::{RdfFormat, RdfParser};

#[test]
fn remote_inputs_and_graph_copies_match_the_stored_read() {
    let cases = [
        (":p rdfs:domain owl:Nothing . :a :p \"x\" .", ":b :p :c ."),
        (
            "@prefix sh: <http://www.w3.org/ns/shacl#> . :a sh:path :b .",
            "@prefix sh: <http://www.w3.org/ns/shacl#> . :c :q sh:path .",
        ),
        (
            ":A a owl:Class ; rdfs:subClassOf owl:Nothing . :a a :A .",
            ":b owl:someValuesFrom :A .",
        ),
        (
            ":A a owl:Class ; rdfs:subClassOf owl:Nothing .
             :detail a owl:Ontology ; owl:imports :imported .
             [ a owl:Axiom ; owl:annotatedSource :a ; owl:annotatedProperty rdf:type ;
               owl:annotatedTarget :A ] .
             :g1 { :a a :A . }",
            ":g2 { :a a :A . } :imported a owl:Ontology .",
        ),
        (
            ":C a owl:Class . :a a :C . _:x owl:complementOf :C .",
            ":a a [ owl:complementOf :C ] .",
        ),
        (
            ":d a owl:DatatypeProperty ; owl:propertyDisjointWith :e .
             :e a owl:DatatypeProperty . :g1 { :a :d \"x\"^^:opaque . }",
            ":g2 { :a :e \"x\"^^:opaque . }",
        ),
        (
            ":p a owl:DatatypeProperty ; rdfs:subPropertyOf :d .
             :d a owl:DatatypeProperty ; rdfs:range xsd:integer .
             :a a [ owl:onProperty :d ; owl:maxCardinality 3 ] .
             :a :p 1, 2 . :b :d 3 .",
            ":c :p 4 . :g { :a :p 1 . }",
        ),
        (
            ":A a owl:Class . :a a :A .",
            ":note rdfs:label \"no\"^^xsd:boolean .",
        ),
    ];
    let cfg = crate::StoreConfig::in_memory();
    let budget = Budget::unlimited();
    for (initial, edited) in cases {
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let parse = |body: &str| {
            RdfParser::from_format(RdfFormat::TriG)
                .for_reader(format!("{PREFIXES} {body}").as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let initial = parse(initial);
        let edited = parse(edited);
        for (insert, rows) in [(true, &initial), (true, &edited), (false, &edited)] {
            let mut tx = engine.transaction();
            for quad in rows {
                if insert {
                    tx.insert(quad.as_ref());
                } else {
                    tx.remove(quad.as_ref());
                }
            }
            let at = tx.pending_snapshot();
            let unresolved = query::unread_imports(&at, None, &|| false).collect();
            let binding = || Binding {
                budget: &budget,
                unresolved: &unresolved,
                custom_rules: false,
            };
            let actual = decide_with_config(&at, binding(), &cfg, None).unwrap();
            let expected = stored::reference(&at, binding(), &cfg, None).unwrap();
            actual.assert_reference(&expected, &at);
            for question in parse(":a a :A, :C . :a :d 2 . :a :p :c .") {
                let triple = nrese_rdf::Triple::from(question);
                assert_eq!(
                    actual.named_class(&at, &triple, &|| false).unwrap(),
                    expected.named_class(&at, &triple, &|| false).unwrap(),
                    "positive answer for {triple}"
                );
                assert_eq!(
                    actual.refute(&at, &triple, &|| false).unwrap(),
                    expected.refute(&at, &triple, &|| false).unwrap(),
                    "refutation for {triple}"
                );
            }
            tx.commit().unwrap();
        }
    }
}
