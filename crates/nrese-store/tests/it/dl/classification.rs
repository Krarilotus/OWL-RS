//! Step 6: classification and realisation through the DL engines (`nrese_dl::classify`),
//! on the store's asserted statements. Each test names the engine that must classify
//! (the dispatch is a performance choice), and the fuzzed differential checks the store's
//! path (reading the ontology over its term ids, the dispatch) against the hypertableau
//! driver run directly on the generated ontology.

use std::collections::{BTreeSet, HashMap};

use nrese_dl::classify;
use nrese_owl::fuzz::{self, Name, Profile, Rng, Signature, Sizes};
use nrese_owl::{Make, Term, Vocabulary};
use nrese_reasoner::{ReasonerConfig, ReasonerService};
use nrese_store::catalog::{Catalog, RepositorySettings};
use nrese_store::{ReadScope, Refusal, StoreError};

use super::{insert, pipeline, pipeline_with};

const EX: &str = "http://example.com/";

fn has(pairs: &[(String, String)], sub: &str, sup: &str) -> bool {
    pairs.contains(&(format!("{EX}{sub}"), format!("{EX}{sup}")))
}

#[test]
fn a_subsumption_through_a_union_is_found_by_the_tableau_driver() {
    let dl = pipeline();
    insert(
        &dl,
        ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D . \
         :C rdfs:subClassOf :D . :E rdfs:subClassOf :B . :x a :A .",
    )
    .expect("ontology");
    let report = dl
        .store()
        .classify(&ReadScope::All)
        .expect("classification");
    assert_eq!(report.engine, "tableau");
    assert!(report.complete(), "{:?}", report.incomplete);
    assert_eq!(report.consistency, nrese_store::dl::Verdict::Consistent);
    assert!(has(&report.subsumptions, "A", "D"));
    assert!(has(&report.subsumptions, "E", "D"));
    assert!(!has(&report.subsumptions, "A", "B"));
    // Realisation: x is a D, which the RL closure doesn't know (queries prove it).
    let inferred = dl
        .store()
        .execute_query(&nrese_store::SparqlQueryRequest {
            read_model: Some(nrese_store::ReadModel::Inferred),
            ..nrese_store::SparqlQueryRequest::all(format!("{}ASK {{ :x a :D }}", super::PREFIXES))
        })
        .expect("ask the inferred stack");
    assert!(
        String::from_utf8(inferred.payload)
            .unwrap()
            .contains("false")
    );
    assert!(super::ask(&dl, ":x a :D"));
    let real = dl.store().realise(&ReadScope::All).expect("realisation");
    assert!(real.complete(), "{:?}", real.incomplete);
    let types = &real
        .types
        .iter()
        .find(|(a, _)| a == &format!("{EX}x"))
        .expect("x is realised")
        .1;
    assert!(types.contains(&format!("{EX}D")) && types.contains(&format!("{EX}A")));
    assert!(!types.contains(&format!("{EX}B")));
}

/// A property no individual has a value of holds its range in every model, whatever the range's
/// datatype means, so it changes no answer: a class hierarchy, the individuals' types and a
/// read are as complete with it as without. `:x` is a `:B` or a `:C`, so a `:D` but no `:B`
/// for sure, which only the engines tell.
#[test]
fn a_range_no_value_reaches_leaves_every_dl_answer_complete() {
    const UNION: &str = ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D .
         :C rdfs:subClassOf :D . :x a :A . :y a :B .";
    let mut wrong = Vec::new();
    for range in ["xsd:date", ":myType"] {
        let named = format!(
            ":birth a owl:DatatypeProperty ; rdfs:range {range} . :age a owl:DatatypeProperty ."
        );
        let mut answers = |data: &str, expected: &[(&str, &[&str])], pairs: &[(&str, &str)]| {
            let dl = pipeline();
            insert(&dl, &format!("{named} {data}")).expect("a store with a model");
            let real = dl.store().realise(&ReadScope::All).expect("realisation");
            let types: Vec<(String, Vec<String>)> = expected
                .iter()
                .map(|(a, classes)| {
                    let classes = classes.iter().map(|c| format!("{EX}{c}")).collect();
                    (format!("{EX}{a}"), classes)
                })
                .collect();
            if !real.complete() || real.types != types {
                wrong.push(format!(
                    "{range}: types {:?}, {:?}",
                    real.types, real.incomplete
                ));
            }
            let classes = dl
                .store()
                .classify(&ReadScope::All)
                .expect("classification");
            if !classes.complete() || !pairs.iter().all(|(a, b)| has(&classes.subsumptions, a, b)) {
                wrong.push(format!(
                    "{range}: classes {:?}, {:?}",
                    classes.subsumptions, classes.incomplete
                ));
            }
            let (rows, status) = super::queries::query(&dl, "SELECT ?x { ?x a :B }");
            let own = expected
                .iter()
                .filter(|(_, classes)| classes.contains(&"B"));
            if !status.is_complete() || rows.len() != own.count() {
                wrong.push(format!("{range}: read {rows:?}, {status:?}"));
            }
        };
        answers(":p a :Person ; :age 5 .", &[("p", &["Person"])], &[]);
        answers(
            &format!("{UNION} :x :age 5 ."),
            &[("x", &["A", "D"]), ("y", &["B", "D"])],
            &[("A", "D"), ("B", "D"), ("C", "D")],
        );
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Where an answer rests on what a datatype means that the engines have no values for, on one
/// whose impossible literals nothing notices, or on a literal that denotes nothing, neither the
/// class hierarchy nor the individuals' types are told complete.
#[test]
fn no_dl_answer_is_complete_that_rests_on_a_datatype_the_engines_cant_judge() {
    let some = |range: &str| {
        format!(
            ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :born ;
             owl:someValuesFrom {range} ] ."
        )
    };
    let mut wrong = Vec::new();
    for (name, data) in [
        (
            "a member needs a value",
            format!("{} :a a :A .", some(":myType")),
        ),
        ("a class needs a value", some(":myType")),
        (
            "a date under the range",
            r#":born rdfs:range xsd:date . :a a :A ; :born "2001-01-01"^^xsd:date ."#.to_owned(),
        ),
        (
            "a value of its own under the range",
            r#":born rdfs:range :myType . :a a :A ; :born "x"^^:myType ."#.to_owned(),
        ),
        (
            "two values under a functional property",
            r#":born a owl:FunctionalProperty . :a a :A ; :born "x"^^:myType , "y"^^:myType ."#
                .to_owned(),
        ),
        ("JSON", ":born rdfs:range rdf:JSON . :a a :A .".to_owned()),
        (
            "any simple type",
            ":born rdfs:range xsd:anySimpleType . :a a :A .".to_owned(),
        ),
        (
            "an impossible date",
            r#":a a :A ; :born "2001-02-29"^^xsd:date ."#.to_owned(),
        ),
    ] {
        let dl = pipeline();
        insert(&dl, &format!(":born a owl:DatatypeProperty . {data}")).expect("a store");
        let real = dl.store().realise(&ReadScope::All).expect("realisation");
        let classes = dl
            .store()
            .classify(&ReadScope::All)
            .expect("classification");
        if real.complete() || classes.complete() {
            let told = (real.complete(), classes.complete());
            wrong.push(format!("{name}: types and classes complete {told:?}"));
        }
    }
    // Beside an irregular role hierarchy, which the EL classifier answers, it reads a datatype
    // it doesn't know as a class: no member of `:Q` can have a value of `xsd:error`.
    let report = irregular(
        ":Q rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ;
         owl:someValuesFrom xsd:error ] .",
    );
    if report.complete() {
        wrong.push(format!(
            "an irregular hierarchy: complete by {}",
            report.engine
        ));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_horn_ontology_is_classified_by_the_context_core_and_follows_commits() {
    let dl = pipeline();
    insert(
        &dl,
        ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :B ] . \
         :Rb owl:equivalentClass [ a owl:Restriction ; owl:onProperty :r ; \
           owl:someValuesFrom :B ] .",
    )
    .expect("ontology");
    let report = dl
        .store()
        .classify(&ReadScope::All)
        .expect("classification");
    assert_eq!(report.engine, "context-core");
    assert!(report.complete());
    assert!(has(&report.subsumptions, "A", "Rb"));
    assert!(!has(&report.subsumptions, "Rb", "A"));
    // The result is kept per revision: a commit gives a new one.
    insert(&dl, ":B owl:disjointWith :B2 . :B rdfs:subClassOf :B2 .").expect("commit");
    let report = dl
        .store()
        .classify(&ReadScope::All)
        .expect("classification");
    let unsat: BTreeSet<&str> = report.unsatisfiable.iter().map(String::as_str).collect();
    assert!(unsat.contains("http://example.com/B") && unsat.contains("http://example.com/A"));
}

/// Beside a restriction of OWL 2 DL the source breaks for a datatype (§11.2: one nothing defines
/// or judges, one defined twice), every axiom is still read, and what the engines prove holds: a
/// stated type, a superclass's, one through a value a class says there is, and one that every
/// choice gives. The class hierarchy lists the same. Neither is complete, and both name the
/// datatype: a model of the axioms read doesn't settle whether the source has one. A type only
/// one choice gives is never listed.
#[test]
fn the_reports_list_what_is_proved_beside_a_datatype_in_doubt() {
    const HIERARCHY: &str = ":Student rdfs:subClassOf :Person . :p a :Student . :Person
         rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :has ; owl:someValuesFrom :Heart ] ,
         [ owl:unionOf ( :Woman :Man ) ] . :Woman rdfs:subClassOf :Adult . :Man rdfs:subClassOf
         :Adult . [ a owl:Restriction ; owl:onProperty :has ; owl:someValuesFrom :Heart ]
         rdfs:subClassOf :Living . :has a owl:ObjectProperty . :born a owl:DatatypeProperty .";
    let mut wrong = Vec::new();
    for (extra, named) in [
        (":born rdfs:range rdf:JSON .", "rdf-syntax-ns#JSON"),
        (
            ":born rdfs:range xsd:anySimpleType .",
            "XMLSchema#anySimpleType",
        ),
        (
            ":T a rdfs:Datatype ; owl:equivalentClass xsd:integer , xsd:string .
             :born rdfs:range :T .",
            "example.com/T",
        ),
    ] {
        let dl = pipeline();
        insert(&dl, &format!("{HIERARCHY} {extra}")).expect("a store with a model");
        let real = dl.store().realise(&ReadScope::All).expect("realisation");
        let types = ["Adult", "Living", "Person", "Student"].map(|c| format!("{EX}{c}"));
        if !real.types.contains(&(format!("{EX}p"), types.to_vec())) {
            wrong.push(format!("{extra}: types {:?}", real.types));
        }
        let classes = dl
            .store()
            .classify(&ReadScope::All)
            .expect("classification");
        let pairs = [
            ("Student", "Person"),
            ("Student", "Adult"),
            ("Person", "Living"),
        ];
        if !pairs.iter().all(|(a, b)| has(&classes.subsumptions, a, b))
            || has(&classes.subsumptions, "Person", "Woman")
        {
            wrong.push(format!("{extra}: pairs {:?}", classes.subsumptions));
        }
        for (claim, verdict) in [
            (&real.claim, &real.consistency),
            (&classes.claim, &classes.consistency),
        ] {
            let names = claim.reasons.iter().any(|r| r.text.contains(named));
            if claim.as_str() != "sound-only" || verdict.as_str() != "unknown" || !names {
                wrong.push(format!("{extra}: {verdict:?}, {:?}", claim.reasons));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An inconsistency the engines find beside such a datatype stands: the axioms that clash are
/// the source's. Nothing is listed then.
#[test]
fn a_clash_beside_a_datatype_in_doubt_stands() {
    let dl = pipeline_with(nrese_store::DlConfig {
        consistency: nrese_store::DlConsistency::Off,
        ..Default::default()
    });
    let clash = ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :A owl:disjointWith :B , :C .
         :a a :A . :born a owl:DatatypeProperty ; rdfs:range rdf:JSON .";
    insert(&dl, clash).expect("an unchecked commit");
    let real = dl.store().realise(&ReadScope::All).expect("realisation");
    assert_eq!(
        real.consistency.as_str(),
        "inconsistent",
        "{:?}",
        real.incomplete
    );
    assert!(real.types.is_empty(), "{:?}", real.types);
}

/// Spec (OWL 2 Structural Specification §5.7: a literal's form is in its datatype's lexical
/// space): a store with a literal that denotes nothing isn't known consistent, whether an axiom
/// reaches the literal or not, so neither report is complete, and both say so as the store's own
/// verdict does. What they list stands. A valid literal in its place changes nothing.
#[test]
fn no_report_beside_a_literal_of_no_value_is_complete() {
    let in_a_label = |form: &str| format!(r#":p rdfs:label "{form}"^^xsd:integer ."#);
    let in_a_range = |form: &str| {
        format!(
            r#":born a owl:DatatypeProperty ; rdfs:range xsd:date , [ a rdfs:Datatype ;
             owl:oneOf ( "{form}"^^xsd:date ) ] ."#
        )
    };
    let mut wrong = Vec::new();
    for (literal, valid) in [
        (in_a_label("x"), false),
        (in_a_label("1"), true),
        (in_a_range("2001-02-29"), false),
        (in_a_range("2000-02-29"), true),
    ] {
        let dl = pipeline();
        let store = format!(":Student rdfs:subClassOf :Person . :p a :Student . {literal}");
        insert(&dl, &store).expect("a commit");
        let real = dl.store().realise(&ReadScope::All).expect("realisation");
        let classes = dl
            .store()
            .classify(&ReadScope::All)
            .expect("classification");
        let told = &dl
            .store()
            .dl()
            .status()
            .expect("a status")
            .consistency
            .verdict;
        let types = [("p", ["Person", "Student"])].map(|(a, classes)| {
            (
                format!("{EX}{a}"),
                classes.map(|c| format!("{EX}{c}")).to_vec(),
            )
        });
        if real.types != types
            || real.complete() != valid
            || real.consistency.as_str() != told.as_str()
            || (real.claim.as_str() == "sound-only") == valid
            || classes.complete() != valid
            || classes.consistency != real.consistency
            || !has(&classes.subsumptions, "Student", "Person")
        {
            wrong.push(format!(
                "{literal} {:?}, {}, {:?}, the classes' {:?}, the store's {told:?}",
                real.types,
                real.claim.as_str(),
                real.consistency,
                classes.consistency
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// *OWL 2 Direct Semantics* §2.2: the data domain holds the values of the datatype map and may
/// hold more. A range that shuts out every datatype of the map leaves room for a date, so a class
/// whose members need one can have an instance.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_class_that_needs_a_value_outside_the_map_is_not_told_unsatisfiable() {
    let dl = pipeline();
    insert(
        &dl,
        ":A a owl:Class . :d a owl:DatatypeProperty .
         :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ;
             owl:someValuesFrom xsd:date ] .
         :d rdfs:range [ a rdfs:Datatype ; owl:datatypeComplementOf
             [ a rdfs:Datatype ; owl:unionOf
               ( owl:real xsd:float xsd:double rdf:PlainLiteral xsd:boolean
                 xsd:hexBinary xsd:base64Binary xsd:anyURI xsd:dateTime rdf:XMLLiteral ) ] ] .",
    )
    .expect("a store with a model");
    let report = dl
        .store()
        .classify(&ReadScope::All)
        .expect("classification");
    let none: Vec<String> = Vec::new();
    assert_eq!(report.unsatisfiable, none, "{:?}", report.incomplete);
}

#[test]
fn classification_needs_a_scope_that_reads_everything() {
    let dl = pipeline();
    insert(&dl, ":A rdfs:subClassOf :B . :x a :A .").expect("ontology");
    let restricted = ReadScope::Graphs(std::sync::Arc::new(Default::default()));
    type Operation = fn(&nrese_store::StoreService, &ReadScope) -> Result<(), StoreError>;
    let operations: [(&str, Operation); 2] = [
        ("classification", |store, scope| {
            store.classify(scope).map(drop)
        }),
        ("realisation", |store, scope| store.realise(scope).map(drop)),
    ];
    for (name, operation) in operations {
        operation(dl.store(), &ReadScope::All).expect(name);
        match operation(dl.store(), &restricted) {
            Err(StoreError::Forbidden(refusal)) => {
                assert_eq!(refusal, Refusal::ReadAll(name.to_owned()))
            }
            other => panic!("{name}: not refused: {other:?}"),
        }
    }
}

/// Term ids for a generated ontology, with their N-Triples text (the DL-oracle
/// differential's cases too).
#[derive(Default)]
pub(crate) struct Table {
    pub(crate) text: Vec<String>,
    pub(crate) ids: HashMap<String, Term>,
}

impl Table {
    pub(crate) fn id(&mut self, text: String) -> Term {
        if let Some(&id) = self.ids.get(&text) {
            return id;
        }
        let id = self.text.len() as Term;
        self.ids.insert(text.clone(), id);
        self.text.push(text);
        id
    }
}

impl Make for Table {
    fn blank(&mut self) -> Term {
        let n = self.text.len();
        self.id(format!("_:w{n}"))
    }

    fn literal(&mut self, lexical: &str, datatype: &str) -> Term {
        self.id(format!("\"{lexical}\"^^<{datatype}>"))
    }
}

/// The store's classification against the tableau driver on the same ontology, over
/// random ALCHI-with-ABox ontologies.
#[test]
fn the_store_classifies_as_the_tableau_driver_on_random_ontologies() {
    let mut compared = 0;
    for seed in 0..40u64 {
        let mut table = Table::default();
        for (_, iri) in Vocabulary::iris() {
            table.id(format!("<{iri}>"));
        }
        let sig = Signature::new(Sizes::default(), &mut |name| match name {
            Name::Iri(iri) => table.id(format!("<{iri}>")),
            Name::Integer(i) => table.id(format!(
                "\"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer>"
            )),
        });
        let profile = Profile {
            data: false,
            nominals: false,
            numbers: false,
            chains: false,
            ..Profile::sroiq()
        };
        let mut ontology = fuzz::ontology(&mut Rng::new(seed), &sig, profile);
        ontology.axioms.extend(sig.declarations());
        ontology.axioms.sort();
        ontology.axioms.dedup();
        ontology.sources = vec![Vec::new(); ontology.axioms.len()];
        let vocabulary = Vocabulary::new(&|iri| table.ids.get(&format!("<{iri}>")).copied());
        let triples = nrese_owl::write(&ontology, &vocabulary, &mut table);
        let reference = classify::classify(
            &ontology,
            &classify::Options {
                context_core: false,
                ..classify::Options::default()
            },
        );
        let dl = pipeline_without_gate();
        let data: String = triples
            .iter()
            .map(|t| t.map(|x| table.text[x as usize].clone()).join(" ") + " .\n")
            .collect();
        crate::support::load_past_the_pipeline(dl.store(), &data);
        let report = dl
            .store()
            .classify(&ReadScope::All)
            .expect("classification");
        if !reference.complete() || !report.complete() {
            continue;
        }
        compared += 1;
        assert_eq!(
            report.consistency, reference.classification.consistency,
            "seed {seed}: consistency"
        );
        // An inconsistent ontology's report lists no class (every one is unsatisfiable).
        let listed = report.consistency != nrese_store::dl::Verdict::Inconsistent;
        let iri = |t: Term| table.text[t as usize].trim_matches(['<', '>']).to_owned();
        let expected: BTreeSet<(String, String)> = reference
            .classification
            .subsumptions
            .iter()
            .filter(|_| listed)
            .map(|&(a, b)| (iri(a), iri(b)))
            .collect();
        let got: BTreeSet<(String, String)> = report.subsumptions.iter().cloned().collect();
        assert_eq!(got, expected, "seed {seed}: subsumptions");
        let expected: BTreeSet<String> = reference
            .classification
            .unsatisfiable
            .iter()
            .filter(|_| listed)
            .map(|&c| iri(c))
            .collect();
        let got: BTreeSet<String> = report.unsatisfiable.iter().cloned().collect();
        assert_eq!(got, expected, "seed {seed}: unsatisfiable classes");
    }
    assert!(compared >= 30, "only {compared} seeds compared");
}

/// A store in the mode whose commit gate is off (random ontologies may be inconsistent).
fn pipeline_without_gate() -> nrese_store::MutationPipeline {
    super::pipeline_with(nrese_store::DlConfig {
        consistency: nrese_store::DlConsistency::Off,
        ..nrese_store::DlConfig::default()
    })
}

/// [`pipeline_without_gate`], answering outside OWL 2 DL by a proven procedure (the EL route).
fn pipeline_proven() -> nrese_store::MutationPipeline {
    super::pipeline_with(nrese_store::DlConfig {
        consistency: nrese_store::DlConsistency::Off,
        outside_profile: nrese_store::OutsideProfile::Proven,
        ..nrese_store::DlConfig::default()
    })
}

/// An EL ontology whose role hierarchy is irregular (`r1 ∘ r2 ⊑ r3` with `r3 ⊑ r1`,
/// *OWL 2 Structural Specification* §11.2): outside OWL 2 DL and OWL 2 EL, so the DL
/// engines leave its chain out; the EL classifier's completion rules (CR6) need no
/// regular hierarchy.
const IRREGULAR: &str = ":r1 a owl:ObjectProperty . :r2 a owl:ObjectProperty . \
     :r3 a owl:ObjectProperty . :r3 owl:propertyChainAxiom ( :r1 :r2 ) . \
     :r3 rdfs:subPropertyOf :r1 . \
     :A a owl:Class . :B a owl:Class . :C a owl:Class . :D a owl:Class . \
     :E a owl:Class . :F a owl:Class . :G a owl:Class . \
     :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r1 ; owl:someValuesFrom :B ] . \
     :B rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r2 ; owl:someValuesFrom :C ] . \
     :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r2 ; owl:someValuesFrom :F ] . \
     [ a owl:Restriction ; owl:onProperty :r3 ; owl:someValuesFrom :C ] rdfs:subClassOf :D . \
     [ a owl:Restriction ; owl:onProperty :r1 ; owl:someValuesFrom :C ] rdfs:subClassOf :E . \
     [ a owl:Restriction ; owl:onProperty :r3 ; owl:someValuesFrom :F ] rdfs:subClassOf :G .";

/// The reason the DL engines give for leaving the irregular chain out: the automaton they
/// could not build for it (the reader's finding is counted beside it).
const LEFT_OUT: &str = "axioms left out: a role automaton the engine could not build";

fn irregular(extra: &str) -> nrese_store::ClassificationReport {
    let dl = pipeline_proven();
    insert(&dl, &format!("{IRREGULAR} {extra}")).expect("ontology");
    dl.store()
        .classify(&ReadScope::All)
        .expect("classification")
}

/// Where the irregular hierarchy is the only part the DL engines leave out, and the EL
/// classifier reads the whole ontology, the EL classifier's answer is the report's: complete,
/// and saying it gave it.
#[test]
fn an_irregular_el_ontology_is_answered_completely_by_the_el_classifier() {
    let report = irregular("");
    assert_eq!(report.engine, "el");
    assert!(report.complete(), "{:?}", report.incomplete);
    assert_eq!(report.consistency, nrese_store::dl::Verdict::Consistent);
    let expected: Vec<(String, String)> = [
        // A r1 B, B r2 C: the chain gives A r3 C, and ∃r3.C ⊑ D.
        ("A", "D"),
        // A r3 C with r3 ⊑ r1 is an r1 edge, and ∃r1.C ⊑ E.
        ("A", "E"),
        // That r1 edge chains again with C r2 F: A r3 F, and ∃r3.F ⊑ G (irregularity's step).
        ("A", "G"),
    ]
    .iter()
    .map(|(sub, sup)| (format!("{EX}{sub}"), format!("{EX}{sup}")))
    .collect();
    // B, C and F have no r1 edge: nothing else holds.
    assert_eq!(report.subsumptions, expected);
    assert!(
        report.unsatisfiable.is_empty(),
        "{:?}",
        report.unsatisfiable
    );
    assert!(report.equivalent_to_thing.is_empty());
}

/// A range nothing judges, on a data property no class uses, takes no subsumption away: the EL
/// classifier's answer is the report's, never complete, and names the datatype; asked again, the
/// kept answer says the same. An inconsistency it finds stands.
#[test]
fn an_irregular_el_ontology_beside_a_datatype_in_doubt_keeps_the_el_answer() {
    const JSON: &str = ":born a owl:DatatypeProperty ; rdfs:range rdf:JSON .";
    let dl = pipeline_proven();
    insert(&dl, &format!("{IRREGULAR} {JSON}")).expect("ontology");
    for asked in ["first", "again"] {
        let report = dl
            .store()
            .classify(&ReadScope::All)
            .expect("classification");
        assert_eq!(report.engine, "el", "{asked}: {:?}", report.incomplete);
        for sup in ["D", "E", "G"] {
            assert!(has(&report.subsumptions, "A", sup), "{asked}: {report:?}");
        }
        assert_eq!(report.consistency.as_str(), "unknown", "{asked}");
        let named = |r: &String| r.contains("rdf-syntax-ns#JSON");
        assert!(report.incomplete.iter().any(named), "{asked}: {report:?}");
    }
    let nothing = irregular(&format!(
        "{JSON} owl:Thing rdfs:subClassOf :A . :D rdfs:subClassOf owl:Nothing ."
    ));
    assert_eq!(nothing.engine, "el", "{:?}", nothing.incomplete);
    assert_eq!(nothing.consistency.as_str(), "inconsistent");
}

/// Of a name used as two kinds (*OWL 2 Structural Specification* §5.8.1) the engines read one:
/// a property with literals and individuals, and no declaration; a class also declared a
/// datatype. Both reports list what the engines find, told `unsound` for the reason that names
/// it, and say of no such store that it is consistent or not. Where the engines find no model,
/// nothing is listed. The EL classifier, which reads one name too, doesn't answer.
#[test]
fn the_reports_list_what_is_found_beside_a_name_of_two_kinds() {
    const HIERARCHY: &str = ":A rdfs:subClassOf :B . :B rdfs:subClassOf :C ,
         [ owl:unionOf ( :D :E ) ] . :D rdfs:subClassOf :F . :E rdfs:subClassOf :F . :a a :A .";
    let both_ways = r#":r rdfs:domain :C . :a :r "x" . :a :r :b ."#;
    let clash = format!("{both_ways} :A owl:disjointWith :D , :E .");
    let pairs = ["AB", "AC", "AF", "BC", "BF", "DF", "EF"]
        .map(|p| (format!("{EX}{}", &p[..1]), format!("{EX}{}", &p[1..])))
        .to_vec();
    let types = ["A", "B", "C", "F"].map(|c| format!("{EX}{c}")).to_vec();
    let mut wrong = Vec::new();
    for (kinds, named, listed) in [
        (both_ways, "example.com/r", true),
        (":C a rdfs:Datatype .", "example.com/C", true),
        (clash.as_str(), "example.com/r", false),
    ] {
        let dl = pipeline_without_gate();
        insert(&dl, &format!("{HIERARCHY} {kinds}")).expect("a commit");
        let classes = dl
            .store()
            .classify(&ReadScope::All)
            .expect("classification");
        let real = dl.store().realise(&ReadScope::All).expect("realisation");
        let of_a = real.types.iter().find(|(a, _)| *a == format!("{EX}a"));
        let of_a = of_a.map_or_else(Vec::new, |(_, types)| types.clone());
        let (pairs, types) = match listed {
            true => (pairs.clone(), types.clone()),
            false => (Vec::new(), Vec::new()),
        };
        if classes.subsumptions != pairs || of_a != types {
            wrong.push(format!("{kinds}: {:?}, {of_a:?}", classes.subsumptions));
        }
        for (claim, verdict) in [
            (&classes.claim, &classes.consistency),
            (&real.claim, &real.consistency),
        ] {
            let names = claim.reasons.iter().any(|r| r.text.contains(named));
            if claim.as_str() != "unsound" || verdict.as_str() != "unknown" || !names {
                wrong.push(format!("{kinds}: {verdict:?}, {:?}", claim.reasons));
            }
        }
    }
    let by_el = irregular(":C a rdfs:Datatype .");
    if by_el.engine == "el" || by_el.claim.as_str() != "unsound" {
        wrong.push(format!("{}, {:?}", by_el.engine, by_el.claim.reasons));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A name of two kinds makes the verdict unknown, whatever the engines find, so every reason why it
/// is open is given: here also a datatype nothing judges, beside a clash of the engines'. Asked
/// again, both reports say the same.
#[test]
fn the_reports_name_every_reason_beside_a_name_of_two_kinds() {
    let kinds = ":C a owl:Class , rdfs:Datatype . rdf:JSON a rdfs:Datatype .";
    let clash =
        ":x a :A . :A rdfs:subClassOf [ owl:unionOf ( :D :E ) ] ; owl:disjointWith :D , :E .";
    let mut wrong = Vec::new();
    for more in ["", clash] {
        let dl = pipeline_without_gate();
        insert(&dl, &format!("{kinds} {more}")).expect("a commit");
        for asked in ["first", "again"] {
            let classes = dl
                .store()
                .classify(&ReadScope::All)
                .expect("classification");
            let real = dl.store().realise(&ReadScope::All).expect("realisation");
            for (claim, verdict) in [
                (&classes.claim, &classes.consistency),
                (&real.claim, &real.consistency),
            ] {
                let names = |n: &str| claim.reasons.iter().any(|r| r.text.contains(n));
                let both = names("example.com/C") && names("rdf-syntax-ns#JSON");
                if claim.as_str() != "unsound" || verdict.as_str() != "unknown" || !both {
                    wrong.push(format!("{more} {asked}: {verdict:?}, {:?}", claim.reasons));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Structural Specification §11.2 rejects the hierarchy, while EL++ completion
/// proves the subsumptions without a regular role order.
#[test]
fn role_regularity_diagnostics_do_not_prevent_a_complete_el_classification() {
    let diagnostic_only = ":r1 a owl:ObjectProperty . :r2 a owl:ObjectProperty .
        :r3 a owl:ObjectProperty ; owl:propertyChainAxiom ( :r1 :r2 ) ; rdfs:subPropertyOf :r1 .
        :A a owl:Class . :B a owl:Class . :C a owl:Class .
        :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r1 ; owl:someValuesFrom :B ] .
        :B rdfs:subClassOf :C .";
    for (data, sub, sup) in [(IRREGULAR, "A", "G"), (diagnostic_only, "B", "C")] {
        let dl = pipeline();
        insert(&dl, data).expect("ontology committed");
        let store = dl.store();
        let report = store.classify(&ReadScope::All).expect("classification");
        assert_eq!(report.engine, "el", "classification of {sub} ⊑ {sup}");
        assert!(report.complete(), "{:?}", report.incomplete);
        assert!(has(&report.subsumptions, sub, sup));
        let verdict = store
            .dl()
            .status()
            .expect("consistency status")
            .consistency
            .verdict;
        let reason = verdict.reason().unwrap_or_default();
        assert!(
            reason.contains("irregular") && reason.contains(" < "),
            "{verdict:?}"
        );
    }
}

/// Without assertions, the ontology has a model iff `owl:Thing` is satisfiable: where the
/// chain makes it unsatisfiable, the EL classifier's answer is "inconsistent", complete,
/// listing nothing (the DL engines' Horn part, without the chain, can't find it).
#[test]
fn an_irregular_el_ontology_whose_thing_is_unsatisfiable_is_inconsistent() {
    let dl = pipeline_proven();
    insert(
        &dl,
        ":r1 a owl:ObjectProperty . :r2 a owl:ObjectProperty . :r3 a owl:ObjectProperty . \
         :r3 owl:propertyChainAxiom ( :r1 :r2 ) . :r3 rdfs:subPropertyOf :r1 . \
         :B a owl:Class . :C a owl:Class . \
         owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r1 ; owl:someValuesFrom :B ] . \
         :B rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r2 ; owl:someValuesFrom :C ] . \
         [ a owl:Restriction ; owl:onProperty :r3 ; owl:someValuesFrom :C ] rdfs:subClassOf owl:Nothing .",
    )
    .expect("ontology");
    let report = dl
        .store()
        .classify(&ReadScope::All)
        .expect("classification");
    assert_eq!(report.engine, "el");
    assert!(report.complete(), "{:?}", report.incomplete);
    assert_eq!(report.consistency, nrese_store::dl::Verdict::Inconsistent);
    assert!(
        report.claim.consistency_reason().is_some(),
        "{}",
        report.claim.header()
    );
    assert!(report.subsumptions.is_empty() && report.unsatisfiable.is_empty());
}

/// The answer the DL engines give when they leave the irregular chain out: their lower
/// bound, marked incomplete for that reason (the EL classifier didn't answer).
fn assert_lower_bound(report: &nrese_store::ClassificationReport) {
    assert_eq!(report.engine, "tableau");
    assert!(!report.complete());
    assert!(
        report
            .incomplete
            .iter()
            .any(|reason| reason.starts_with(&format!(
                "consistency not decided (unsupported): {LEFT_OUT}"
            )) && reason.contains("reader diagnostics")),
        "{:?}",
        report.incomplete
    );
}

/// By default (`dl.outside_profile = proven`) the store answers outside OWL 2 DL by a proven
/// procedure: the irregular ontology gets the EL classifier's answer.
#[test]
fn by_default_an_irregular_el_ontology_is_answered_by_the_el_classifier() {
    let dl = pipeline_without_gate();
    insert(&dl, IRREGULAR).expect("ontology");
    let report = dl
        .store()
        .classify(&ReadScope::All)
        .expect("classification");
    assert_eq!(report.engine, "el");
    assert!(
        has(&report.subsumptions, "A", "D"),
        "{:?}",
        report.subsumptions
    );
}

/// Under `dl.outside_profile = dl-part` no procedure outside OWL 2 DL runs: the irregular
/// ontology gets the DL engines' lower bound, marked incomplete, the axioms left out named.
#[test]
fn under_dl_part_an_irregular_el_ontology_gets_the_dl_engines_lower_bound() {
    let dl = super::pipeline_with(nrese_store::DlConfig {
        consistency: nrese_store::DlConsistency::Off,
        outside_profile: nrese_store::OutsideProfile::DlPart,
        ..nrese_store::DlConfig::default()
    });
    insert(&dl, IRREGULAR).expect("ontology");
    let report = dl
        .store()
        .classify(&ReadScope::All)
        .expect("classification");
    assert!(
        !has(&report.subsumptions, "A", "D"),
        "{:?}",
        report.subsumptions
    );
    assert_lower_bound(&report);
}

/// A catalogue whose stores' commit gate is off (as [`pipeline_without_gate`]), with the
/// server's default `dl.outside_profile`.
fn catalog(dir: &std::path::Path) -> Catalog {
    let config = nrese_store::StoreConfig {
        dl: nrese_store::DlConfig {
            consistency: nrese_store::DlConsistency::Off,
            ..nrese_store::DlConfig::default()
        },
        ..nrese_store::StoreConfig::on_disk(dir)
    };
    let store = nrese_store::StoreService::new(config).expect("store");
    Catalog::open(store, ReasonerService::new(ReasonerConfig::default())).expect("catalogue")
}

/// Creates repository `id` under `owl2-dl` with `outside_profile` (`None`: the server's),
/// holding [`IRREGULAR`].
fn irregular_repository(catalog: &Catalog, id: &str, outside_profile: Option<&str>) {
    let settings = RepositorySettings {
        reasoning: Some("owl2-dl".to_owned()),
        outside_profile: outside_profile.map(str::to_owned),
        ..RepositorySettings::default()
    };
    catalog.create(id, settings).expect("created");
    insert(
        &catalog.get(id).expect("created").pipeline.read(),
        IRREGULAR,
    )
    .expect("ontology");
}

fn classify_in(catalog: &Catalog, id: &str) -> nrese_store::ClassificationReport {
    let store = std::sync::Arc::clone(catalog.get(id).expect("repository").pipeline.read().store());
    store.classify(&ReadScope::All).expect("classification")
}

/// A repository's `outside_profile` overrides the server's: `dl-part` under the server's
/// `proven` gets the DL engines' marked lower bound; a repository that names none gets the
/// EL classifier's answer.
#[test]
fn a_repository_answers_outside_owl2_dl_as_its_setting_says() {
    let dir = tempfile::tempdir().expect("temp dir");
    let catalog = catalog(dir.path());
    irregular_repository(&catalog, "own", Some("dl-part"));
    irregular_repository(&catalog, "server", None);
    assert_lower_bound(&classify_in(&catalog, "own"));
    assert_eq!(classify_in(&catalog, "server").engine, "el");
}

/// A change of a repository's `outside_profile` applies to the next classification and
/// never serves the other value's answer: the EL classifier's answer, kept for the
/// revision, is not the answer under `dl-part`; back under `proven`, it is again.
#[test]
fn a_change_of_the_outside_profile_never_serves_the_other_values_answer() {
    let dir = tempfile::tempdir().expect("temp dir");
    let catalog = catalog(dir.path());
    irregular_repository(&catalog, "r", None);
    assert_eq!(classify_in(&catalog, "r").engine, "el");
    let set = |profile: Option<&str>| {
        let profile = profile.map(str::to_owned);
        catalog
            .patch("r", |current| {
                Ok(RepositorySettings {
                    outside_profile: profile,
                    ..current.clone()
                })
            })
            .expect("changed");
    };
    set(Some("dl-part"));
    assert_lower_bound(&classify_in(&catalog, "r"));
    set(None);
    assert_eq!(classify_in(&catalog, "r").engine, "el");
}

/// A range on a property above a chain's (`r3 ⊑ r4`) needs applying on the edges the
/// chain composes, which the EL classifier doesn't (the EL++ update's condition): the
/// answer stays the DL engines' marked lower bound.
#[test]
fn an_irregular_ontology_with_a_range_above_a_chain_is_not_answered_by_the_el_classifier() {
    assert_lower_bound(&irregular(
        ":r4 a owl:ObjectProperty . :X a owl:Class . :r3 rdfs:subPropertyOf :r4 . \
         :r4 rdfs:range :X .",
    ));
}

/// The EL classifier's completeness with an object-property range is not proven outside
/// OWL 2 DL (the cited calculus has no ranges): with a range away from the chain, it
/// answers, marked incomplete, the reason naming the range's property.
#[test]
fn an_irregular_el_answer_where_the_input_states_a_range_is_marked_incomplete() {
    let report = irregular(":r4 a owl:ObjectProperty . :X a owl:Class . :r4 rdfs:range :X .");
    assert_eq!(report.engine, "el");
    assert!(
        has(&report.subsumptions, "A", "D"),
        "{:?}",
        report.subsumptions
    );
    assert!(!report.complete());
    assert!(
        report
            .incomplete
            .iter()
            .any(|why| why.contains("object-property range") && why.contains(&format!("<{EX}r4>"))),
        "{:?}",
        report.incomplete
    );
}

/// The EL classifier doesn't read assertions: with one, the answer stays the DL engines'
/// marked lower bound.
#[test]
fn an_irregular_ontology_with_an_assertion_is_not_answered_by_the_el_classifier() {
    assert_lower_bound(&irregular(":a a :A ."));
}

/// An axiom the EL classifier skips (a single-individual nominal) leaves its answer
/// incomplete: the answer stays the DL engines' marked lower bound.
#[test]
fn an_irregular_ontology_with_an_axiom_the_el_classifier_skips_is_not_answered_by_it() {
    assert_lower_bound(&irregular(":F owl:equivalentClass [ owl:oneOf ( :o ) ] ."));
}

/// [`irregular`] with `extra`, its time left out: two reports of the same ontology are equal.
fn irregular_untimed(extra: &str) -> nrese_store::ClassificationReport {
    let mut report = irregular(extra);
    report.micros = 0;
    report
}

/// Spec (Structural Specification §5.5: of the reserved vocabulary only the nine built-in
/// annotation properties are annotation properties, so `owl:bottomObjectProperty` declared one,
/// in either spelling (Mapping to RDF Graphs, Table 6), is none, and `:r4 rdfs:subPropertyOf
/// owl:bottomObjectProperty` stays a property inclusion: with `:H ⊑ ∃r4.B` it makes `:H`
/// unsatisfiable (Direct Semantics: the bottom property's extension is empty)): the irregular
/// ontology with that inclusion and the declaration classifies as one without the
/// declaration: the same engine, the same answer and the same reasons.
#[test]
fn owl_bottom_object_property_declared_an_annotation_property_classifies_as_without_the_declaration()
 {
    let rest = ":r4 a owl:ObjectProperty . :r4 rdfs:subPropertyOf owl:bottomObjectProperty . \
                :H a owl:Class . \
                :H rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r4 ; owl:someValuesFrom :B ] .";
    let without = irregular_untimed(rest);
    let mut wrong = Vec::new();
    for spelling in super::reserved_names::SPELLINGS {
        let declared =
            irregular_untimed(&format!("owl:bottomObjectProperty a {spelling} . {rest}"));
        if declared != without {
            wrong.push(format!("{spelling}: {declared:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}\nwithout: {without:?}");
}

/// Spec (Structural Specification §5.5 and §10: a user IRI declared an annotation property, in
/// either spelling (Mapping to RDF Graphs, Table 6), is one; its assertions, its range and its
/// sub-property axioms are annotation axioms, which OWL 2 Direct Semantics gives no meaning):
/// the irregular ontology with such a property, an annotation of a class, a range and a
/// sub-property of `rdfs:comment` keeps the EL classifier's answer, as without them: the same
/// engine, the same answer and the same reasons.
#[test]
fn an_irregular_el_ontology_with_a_declared_annotation_property_keeps_the_el_classifiers_answer() {
    let plain = irregular_untimed("");
    assert_eq!(plain.engine, "el");
    let mut wrong = Vec::new();
    for spelling in super::reserved_names::SPELLINGS {
        let annotated = irregular_untimed(&format!(
            ":note a {spelling} . :A :note \"a note\" . :note rdfs:range xsd:string . \
             :note rdfs:subPropertyOf rdfs:comment ."
        ));
        if annotated != plain {
            wrong.push(format!("{spelling}: {annotated:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}\nwithout: {plain:?}");
}

/// A class the EL classifier reads nothing about (named only as a data property's domain)
/// is still classified: below a class equivalent to `owl:Thing`, as every class is.
#[test]
fn an_irregular_el_answer_classifies_a_class_named_only_where_the_el_classifier_reads_nothing() {
    let report = irregular(
        ":dp a owl:DatatypeProperty ; rdfs:domain :X . :T a owl:Class . \
         owl:Thing rdfs:subClassOf :T .",
    );
    assert_eq!(report.engine, "el");
    assert!(report.complete(), "{:?}", report.incomplete);
    assert_eq!(report.equivalent_to_thing, [format!("{EX}T")]);
    assert!(
        has(&report.subsumptions, "X", "T"),
        "{:?}",
        report.subsumptions
    );
}

/// A range on a property below one equivalent to a chain's (`r5 ⊑ r4 ≡ r3`) is below the
/// chain's too: the answer stays the DL engines' marked lower bound.
#[test]
fn an_irregular_ontology_with_a_range_below_a_chains_equivalent_is_not_answered_by_the_el_classifier()
 {
    assert_lower_bound(&irregular(
        ":r4 a owl:ObjectProperty . :r5 a owl:ObjectProperty . :X a owl:Class . \
         :r3 owl:equivalentProperty :r4 . :r5 rdfs:subPropertyOf :r4 ; rdfs:range :X .",
    ));
}

/// An annotation property's domain says nothing about classes, and neither reader reads it:
/// the EL classifier answers, complete, and the domain is no class in its answer.
#[test]
fn an_irregular_el_answer_leaves_an_annotation_propertys_domain_out() {
    let report = irregular(
        ":ap a owl:AnnotationProperty ; rdfs:domain :X . :T a owl:Class . \
         owl:Thing rdfs:subClassOf :T .",
    );
    assert_eq!(report.engine, "el");
    assert!(report.complete(), "{:?}", report.incomplete);
    assert!(
        !has(&report.subsumptions, "X", "T"),
        "{:?}",
        report.subsumptions
    );
}

/// Spec (Direct Semantics: a class's subsumers follow from the axioms on it, and an
/// irregular chain on other names adds none): `:X` is answered alike without the irregular
/// chain, by the DL engines, and beside it, by the EL classifier. A disjointness's operands
/// are a set (*Structural Specification* §2.1): one that names `:X` twice leaves it
/// satisfiable; one of two different expressions that both contain `:X` doesn't, though both
/// describe the same class.
#[test]
fn an_unrelated_irregular_chain_changes_no_disjointness() {
    let names = ":X a owl:Class ; rdfs:subClassOf :Y . :Y a owl:Class . :Z a owl:Class .";
    let nested = "[ a owl:Class ; owl:intersectionOf ( :X :Y owl:Thing ) ] \
                  [ a owl:Class ; owl:intersectionOf ( \
                      [ a owl:Class ; owl:intersectionOf ( :X :Y ) ] owl:Thing ) ]";
    let mut wrong = Vec::new();
    for (members, empty) in [
        (":X :X :Z", false),
        (&format!("{nested} owl:Nothing"), true),
    ] {
        let extra = format!("{names} [] a owl:AllDisjointClasses ; owl:members ( {members} ) .");
        let alone = pipeline_proven();
        insert(&alone, &extra).expect("ontology");
        let alone = (alone.store().classify(&ReadScope::All)).expect("classification");
        let beside = irregular(&extra);
        // The chain's own consequence: the EL classifier answered, and read it.
        assert_eq!(beside.engine, "el", "{members}");
        assert!(has(&beside.subsumptions, "A", "D"), "{beside:?}");
        for (chain, report) in [("alone", alone), ("beside the chain", beside)] {
            let told = report.unsatisfiable.contains(&format!("{EX}X"));
            let consistent = report.consistency == nrese_store::dl::Verdict::Consistent;
            if told != empty || !report.complete() || !consistent {
                wrong.push(format!("{members} {chain}: {report:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An axiom's reification (`owl:Axiom`) states no axiom for the DL engines, but the EL
/// classifier reads the class axiom its node carries (`X ⊓ Y ⊑ Z`): its answer names
/// classes the DL engines' signature lacks, so neither reading is trusted, and the answer
/// stays the DL engines' marked lower bound. The reification has no main triple
/// (*Mapping to RDF* Table 17). The bound counts the reader's diagnostic for that
/// reification and the one for the irregular role hierarchy.
#[test]
fn an_irregular_ontology_whose_classes_the_two_readers_read_differently_is_not_answered_by_the_el_classifier()
 {
    let report = irregular(
        ":T a owl:Class . owl:Thing rdfs:subClassOf :T . \
         _:ax a owl:Axiom ; owl:intersectionOf ( :X :Y ) ; rdfs:subClassOf :Z .",
    );
    // X is no class to the DL engines: the reification asserts nothing.
    assert!(
        !has(&report.subsumptions, "X", "T"),
        "{:?}",
        report.subsumptions
    );
    assert_eq!(report.engine, "tableau");
    assert!(!report.complete());
    assert!(
        report.incomplete.contains(&format!(
            "consistency not decided (unsupported): {LEFT_OUT}; \
             2 reader diagnostics (not OWL 2 DL, left out)"
        )),
        "{:?}",
        report.incomplete
    );
}

/// The EL classifier skips a datatype declared `owl:DataRange` where it reads a class (a
/// data range): it skipped part of the ontology, so the answer stays the DL engines' marked
/// lower bound.
#[test]
fn an_irregular_ontology_whose_data_ranges_the_el_classifier_skips_is_not_answered_by_it() {
    let report =
        irregular(":Dt a owl:DataRange . :Et a owl:DataRange . :Dt owl:equivalentClass :Et .");
    // Dt and Et are datatypes, no classes: no pair between them.
    assert!(
        !has(&report.subsumptions, "Dt", "Et") && !has(&report.subsumptions, "Et", "Dt"),
        "{:?}",
        report.subsumptions
    );
    assert_lower_bound(&report);
}

/// A sub-property of an annotation property OWL 2 builds in (`rdfs:label`) is an annotation
/// axiom, as the ontology reader reads it, a blank subject's included: it says nothing about
/// classes, and the EL classifier's answer stays complete.
#[test]
fn a_sub_property_of_a_built_in_annotation_property_leaves_the_el_answer_complete() {
    let report = irregular("_:x a owl:AnnotationProperty ; rdfs:subPropertyOf rdfs:label .");
    assert_eq!(report.engine, "el");
    assert!(report.complete(), "{:?}", report.incomplete);
}

/// Spec (Structural Specification §2.4, §5.6.1: no IRI of the reserved vocabulary is an
/// individual): a realisation names no reserved name as an individual where the data puts one
/// in a nominal or a `hasValue` the reader leaves out (`owl:Thing` and `owl:Nothing` included),
/// with its axiom or with a structure it rejects, and still names the data's own individuals.
#[test]
fn a_realisation_names_no_reserved_name_as_an_individual() {
    let mut wrong = Vec::new();
    for data in [
        ":C owl:equivalentClass [ owl:oneOf ( owl:Thing ) ] . :a a :C .",
        ":p a owl:ObjectProperty . :a :p :b . \
         :C owl:equivalentClass [ a owl:Restriction ; owl:onProperty :p ; owl:hasValue owl:Nothing ] .",
        ":C owl:equivalentClass [ owl:oneOf ( <http://www.w3.org/1999/02/22-rdf-syntax-ns#nil> ) ] . \
         :a a :C .",
        // A nominal read before its structure is rejected (a disjoint union of one class).
        ":C owl:disjointUnionOf ( [ owl:oneOf ( owl:Thing ) ] ) . :a a :C .",
    ] {
        let dl = pipeline();
        insert(&dl, data).expect("committed");
        let real = dl.store().realise(&ReadScope::All).expect("realisation");
        let named: Vec<&str> = real.types.iter().map(|(a, _)| a.as_str()).collect();
        let own = format!("{EX}a");
        if named.iter().any(|a| a.starts_with("http://www.w3.org/"))
            || !named.contains(&own.as_str())
        {
            wrong.push(format!("{data}: {named:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (OWL 2 Direct Semantics: `{o}` is the class of `o` alone, and `hasValue o` is
/// `someValuesFrom {o}`): an ontology of OWL 2 EL whose class expressions name one individual is
/// classified, complete, by the store's classification.
#[test]
fn a_nominal_of_one_individual_is_classified() {
    let dl = pipeline();
    insert(
        &dl,
        ":o a owl:NamedIndividual . :p a owl:ObjectProperty . \
         :Only owl:equivalentClass [ a owl:Class ; owl:oneOf ( :o ) ] . \
         :A rdfs:subClassOf [ a owl:Class ; owl:oneOf ( :o ) ] . \
         :B rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:hasValue :o ] . \
         :Some owl:equivalentClass [ a owl:Restriction ; owl:onProperty :p ; \
           owl:someValuesFrom [ a owl:Class ; owl:oneOf ( :o ) ] ] .",
    )
    .expect("ontology");
    let report = dl
        .store()
        .classify(&ReadScope::All)
        .expect("classification");
    assert!(report.complete(), "{:?}", report.incomplete);
    let found = &report.subsumptions;
    assert!(
        has(found, "A", "Only") && has(found, "B", "Some"),
        "{found:?}"
    );
    assert!(
        !has(found, "Only", "A") && !has(found, "A", "Some"),
        "{found:?}"
    );
}

/// Spec (OWL 2 Structural Specification §5.7: a literal's form is in its datatype's lexical
/// space), without reasoning and under `owl2-rl` as under `owl2-dl`: beside an integer `"abc"` the
/// store is not known to be consistent, so no list is complete and no statement is shown not to
/// follow, also where an axiom names the literal and no value is ever compared with it. As a label
/// it takes nothing away: the Direct Semantics gives annotations no meaning.
#[test]
fn without_owl2_dl_too_nothing_is_complete_or_refuted_beside_a_literal_of_no_value() {
    use nrese_reasoner::ReasoningMode;
    use nrese_store::dl::entailment::Entailed;
    let mut wrong = Vec::new();
    for mode in [ReasoningMode::Disabled, ReasoningMode::Owl2Rl] {
        for (stated, sure_of_it) in [
            (r#":a :born "29"^^xsd:integer ."#, true),
            (r#":a :born "abc"^^xsd:integer ."#, false),
            (r#":a rdfs:label "abc"^^xsd:integer ."#, true),
            (
                r#":born rdfs:range [ a rdfs:Datatype ; owl:oneOf ( "29"^^xsd:integer ) ] ."#,
                true,
            ),
            (
                r#":born rdfs:range [ a rdfs:Datatype ; owl:oneOf ( "abc"^^xsd:integer ) ] ."#,
                false,
            ),
        ] {
            let store = nrese_store::StoreService::new(crate::support::in_memory_store_config());
            let store = nrese_store::MutationPipeline::new(
                std::sync::Arc::new(store.expect("store")),
                std::sync::Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode))),
            );
            let data = format!(
                ":A a owl:Class . :B a owl:Class . :born a owl:DatatypeProperty . :a a :A . {stated}"
            );
            insert(&store, &data).expect("a commit");
            let store = store.store();
            let classes = store.classify(&ReadScope::All).expect("classes");
            let types = store.realise(&ReadScope::All).expect("types");
            let other =
                (store.entails_dl(&super::entailment::turtle(":a a :B ."))).expect("entails");
            let told = [
                ("the classes", classes.complete(), classes.consistency),
                ("the types", types.complete(), types.consistency),
                (
                    "a refuted type",
                    other.answer == Entailed::No,
                    other.premise,
                ),
            ];
            for (what, sure, consistency) in told {
                let consistent = consistency.as_str() == "consistent";
                if (sure, consistent) != (sure_of_it, sure_of_it) {
                    wrong.push(format!(
                        "{mode:?}, {stated}, {what}: sure {sure}, {consistency:?}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
