use nrese_rdf::Quad;
use nrese_rdf_io::{RdfFormat, RdfParser};

const PREFIXES: &str = "
    @prefix : <http://example.com/> .
    @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix sh: <http://www.w3.org/ns/shacl#> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .";

const SCHEMA: &str = "
    :A a owl:Class . :B a owl:Class . :C a owl:Class .
    :p a owl:ObjectProperty . :q a owl:ObjectProperty .
    :d a owl:DatatypeProperty . :e a owl:DatatypeProperty .
    :o a owl:Ontology .";

// Independent slots keep the generator's add/delete bookkeeping separate from
// the product. A slot can contain a small RDF form, including its blank nodes.
const CHANGES: &[&str] = &[
    ":x a :A .",
    ":x a :B .",
    ":y a :C .",
    ":x :p :y .",
    ":y :p :x .",
    ":x :p :x .",
    ":x :q :y .",
    ":g { :x :p :y . }",
    ":x owl:differentFrom :y .",
    ":x owl:sameAs :y .",
    ":d owl:propertyDisjointWith :e .",
    ":x :d 1 .",
    ":x :e \"01\"^^xsd:integer .",
    ":x :d \"2000-01-01T00:00:00.0000000000000000001Z\"^^xsd:dateTimeStamp .",
    ":x :d \"2000-01-01T00:00:00.0000000000000000002Z\"^^xsd:dateTimeStamp .",
    ":x :e \"2000-01-01T00:00:00.0000000000000000002Z\"^^xsd:dateTimeStamp .",
    ":y :e \"bad\"^^xsd:integer .",
    ":y :d \"raw\"^^:custom .",
    ":C rdfs:subClassOf :B .",
    ":A owl:disjointWith :B .",
    ":p rdfs:subPropertyOf :q .",
    ":p a owl:IrreflexiveProperty .",
    ":q a owl:AsymmetricProperty .",
    ":p owl:propertyDisjointWith :q .",
    ":d rdfs:range xsd:integer .",
    ":A rdfs:subClassOf _:r . _:r owl:onProperty :p ; owl:someValuesFrom :C .",
    ":C owl:equivalentClass _:union . _:union owl:unionOf _:first .
     _:first rdf:first :A ; rdf:rest _:last . _:last rdf:first :B ; rdf:rest rdf:nil .",
    "_:witness a :A, :B .",
    ":x rdfs:label \"reader\" .",
    ":S sh:path :q .",
    ":o :note sh:path .",
    ":x :q sh:path .",
    ":x a _:bound . _:bound owl:onProperty :d ; owl:maxCardinality 3 .",
    ":e rdfs:subPropertyOf :d .",
    ":y :e 2 . :z :d 3 .",
    ":w :d 4 .",
    ":values { :x :d 1 . }",
    ":D a rdfs:Datatype .",
    ":x a :D .",
];

fn quads(body: &str) -> Vec<Quad> {
    RdfParser::from_format(RdfFormat::TriG)
        .for_reader(format!("{PREFIXES}{body}").as_bytes())
        .map(Result::unwrap)
        .collect()
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut n = self.0;
        n = (n ^ (n >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        n = (n ^ (n >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        n ^ (n >> 31)
    }

    fn pick(&mut self, len: usize) -> usize {
        (self.next() % len as u64) as usize
    }
}

pub(super) struct Batch {
    pub changes: Vec<(bool, Quad)>,
    pub missing_import: bool,
}

pub(super) fn seed(stream: u64, index: usize) -> u64 {
    Random(
        1 ^ stream.wrapping_mul(0xA24B_AED4_963E_E407)
            ^ (index as u64).wrapping_mul(0x9FB2_1C65_1E98_DF25),
    )
    .next()
}

pub(super) fn positive_sequence(seed_value: u64) -> Vec<Batch> {
    let base = format!(
        "{SCHEMA} :e owl:equivalentProperty :d . :d a owl:FunctionalProperty ;
         rdfs:range xsd:integer . :x a :A ; :d 1 . :y a owl:NamedIndividual ."
    );
    let mut rng = Random(seed_value);
    let mut batches = vec![Batch {
        changes: quads(&base).into_iter().map(|quad| (true, quad)).collect(),
        missing_import: false,
    }];
    let mut slots = [
        r#":g1 { :y :e "01"^^xsd:integer . }"#,
        r#":g2 { :y :e "01"^^xsd:integer . }"#,
        r#":y :d "1.0"^^xsd:decimal ."#,
        ":y a :A .",
        r#":y rdfs:label "y" ."#,
    ]
    .map(|body| (false, quads(body)));
    for _ in 0..20 {
        let index = rng.pick(slots.len());
        let (active, quads) = &mut slots[index];
        *active = !*active;
        batches.push(Batch {
            changes: quads.iter().cloned().map(|quad| (*active, quad)).collect(),
            missing_import: false,
        });
    }
    batches
}

pub(super) fn sequence(seed: u64, deletion_only: bool) -> Vec<Batch> {
    let mut rng = Random(seed);
    let mut start = Batch {
        changes: quads(SCHEMA).into_iter().map(|quad| (true, quad)).collect(),
        missing_import: false,
    };
    let mut batches = Vec::with_capacity(21);
    if deletion_only {
        let mut facts: Vec<_> = (0..20)
            .flat_map(|i| quads(&format!(":i{i} a :A .")))
            .collect();
        start
            .changes
            .extend(facts.iter().cloned().map(|quad| (true, quad)));
        batches.push(start);
        while !facts.is_empty() {
            let index = rng.pick(facts.len());
            batches.push(Batch {
                changes: vec![(false, facts.swap_remove(index))],
                missing_import: false,
            });
        }
        return batches;
    }

    let mut slots: Vec<_> = CHANGES.iter().map(|body| (false, quads(body))).collect();
    // This slot represents a resolved import's asserted premises. Resolution
    // changes the missing-import binding together with those premises.
    start.changes.extend(
        quads(":o owl:imports :imported .")
            .into_iter()
            .map(|q| (true, q)),
    );
    let imported = if rng.pick(2) == 0 {
        quads(":imported a owl:Ontology . :A rdfs:subClassOf :C .")
    } else {
        quads(":header a owl:Ontology ; owl:versionIRI :imported . :A rdfs:subClassOf :C .")
    };
    start.missing_import = true;
    for (active, quads) in &mut slots {
        *active = rng.pick(4) == 0;
        if *active {
            start
                .changes
                .extend(quads.iter().cloned().map(|quad| (true, quad)));
        }
    }
    batches.push(start);
    let mut missing_import = true;
    for _ in 0..20 {
        let mut changes = Vec::new();
        if rng.pick(8) == 0 {
            missing_import = !missing_import;
            changes.extend(imported.iter().cloned().map(|quad| (!missing_import, quad)));
        } else {
            for _ in 0..=rng.pick(5) {
                let len = slots.len();
                let (active, quads) = &mut slots[rng.pick(len)];
                *active = !*active;
                changes.extend(quads.iter().cloned().map(|quad| (*active, quad)));
            }
        }
        batches.push(Batch {
            changes,
            missing_import,
        });
    }
    batches
}
