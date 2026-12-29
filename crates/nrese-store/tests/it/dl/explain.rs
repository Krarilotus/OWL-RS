//! Step 8: explanations of DL answers, as minimal sets of the ontology's axioms with the
//! triples each was read from (the black-box justification of design §10).

use std::collections::HashSet;
use std::sync::Arc;

use nrese_rdf::{NamedNode, TermRef};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    DatasetBackupFormat, DlConfig, DlConsistency, MutationError, ReadScope, StoreError,
};

use super::{insert, pipeline, pipeline_with};

const EX: &str = "http://example.com/";

/// w is a D through its assertion of a union; the rest is noise a justification must
/// leave out.
const DATA: &str = ":B rdfs:subClassOf :D . :C rdfs:subClassOf :D . \
     :w a [ owl:unionOf ( :B :C ) ] . \
     :Q rdfs:subClassOf :R . :x a :Q . :B rdfs:subClassOf :E . :x :knows :w .";

fn named(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

#[test]
fn a_dl_answer_is_explained_by_a_minimal_set_of_axioms() {
    let dl = pipeline();
    insert(&dl, DATA).expect("data");
    let (w, d) = (named("w"), named("D"));
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let statement: [TermRef<'_>; 3] = [
        w.as_ref().into(),
        rdf_type.as_ref().into(),
        d.as_ref().into(),
    ];
    let explained = dl
        .store()
        .explain_dl(&ReadScope::All, statement)
        .expect("decided")
        .expect("w a D holds under OWL 2 DL");
    assert!(explained.minimal && explained.verified, "{explained:?}");
    let axioms: Vec<&str> = explained.axioms.iter().map(|a| a.axiom.as_str()).collect();
    assert_eq!(axioms.len(), 3, "{axioms:#?}");
    assert!(
        axioms.iter().any(|a| a.contains("ObjectUnionOf")),
        "{axioms:#?}"
    );
    for noise in ["example.com/Q", "example.com/E", "example.com/knows"] {
        assert!(
            !axioms.iter().any(|a| a.contains(noise)),
            "{noise} in {axioms:#?}"
        );
    }
    // Each axiom with the triples it was read from.
    assert!(
        explained
            .axioms
            .iter()
            .all(|a| !a.sources.is_empty() && !a.sources[0].1.is_empty())
    );
    // A statement that doesn't hold has no explanation: a model puts w in C, outside E.
    let e = named("E");
    let statement: [TermRef<'_>; 3] = [
        w.as_ref().into(),
        rdf_type.as_ref().into(),
        e.as_ref().into(),
    ];
    assert!(matches!(
        dl.store().explain_dl(&ReadScope::All, statement),
        Ok(None)
    ));
    // A term the store doesn't hold is still in entailed statements (every individual is
    // an owl:Thing): undecided, never "doesn't hold".
    let (nowhere, thing) = (
        named("nowhere"),
        NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#Thing"),
    );
    let statement: [TermRef<'_>; 3] = [
        nowhere.as_ref().into(),
        rdf_type.as_ref().into(),
        thing.as_ref().into(),
    ];
    let answer = dl.store().explain_dl(&ReadScope::All, statement);
    assert!(
        matches!(answer, Err(StoreError::Incomplete(_))),
        "{answer:?}"
    );
    // DL answers, and so their explanations, are for readers of every graph only: the
    // others are refused.
    let restricted = ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        ..GraphAccess::default()
    }));
    let statement: [TermRef<'_>; 3] = [
        w.as_ref().into(),
        rdf_type.as_ref().into(),
        d.as_ref().into(),
    ];
    let answer = dl.store().explain_dl(&restricted, statement);
    assert_eq!(
        answer.unwrap_err().to_string(),
        crate::explanation_refusal_tests::DETAIL,
    );
}

/// Beside a datatype nothing judges, an explanation names what proves the statement and nothing
/// else. It is told `sound-only`, for the reason that names the datatype; that the engines find a
/// model without a statement doesn't show it isn't held, so that is undecided.
#[test]
fn an_explanation_beside_a_datatype_in_doubt_names_what_proves_it() {
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let named_in = |text: &str, datatype: &str| text.contains(datatype);
    for datatype in ["rdf-syntax-ns#JSON", "XMLSchema#anySimpleType"] {
        let dl = pipeline();
        let prefix = if datatype.starts_with("rdf") {
            "1999/02/22-"
        } else {
            "2001/"
        };
        insert(
            &dl,
            &format!(
                ":x a :A . :A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D .
                 :C rdfs:subClassOf :D . :p a :Student . :Student rdfs:subClassOf :Person .
                 :born a owl:DatatypeProperty ; rdfs:range <http://www.w3.org/{prefix}{datatype}> ."
            ),
        )
        .expect("data");
        let explain = |class: &str| {
            let (x, class) = (named("x"), named(class));
            let terms = [
                x.as_ref().into(),
                rdf_type.as_ref().into(),
                class.as_ref().into(),
            ];
            dl.store().explain_dl(&ReadScope::All, terms)
        };
        let explained = explain("D").expect("decided").expect("x a D holds");
        let mut axioms: Vec<String> = (explained.axioms.iter())
            .map(|a| a.axiom.replace(EX, ":"))
            .collect();
        axioms.sort();
        let four = [
            "ClassAssertion(<:A> <:x>)",
            "SubClassOf(<:A> ObjectUnionOf(<:B> <:C>))",
            "SubClassOf(<:B> <:D>)",
            "SubClassOf(<:C> <:D>)",
        ];
        assert_eq!(axioms, four, "{datatype}");
        let reasons = &explained.claim.reasons;
        assert_eq!(explained.claim.as_str(), "sound-only", "{reasons:?}");
        assert!(
            reasons.iter().any(|r| named_in(&r.text, datatype)),
            "{reasons:?}"
        );
        match explain("B") {
            Err(StoreError::Incomplete(answer)) => {
                let reasons = &answer.status.reasons;
                assert!(
                    reasons.iter().any(|r| named_in(&r.text, datatype)),
                    "{reasons:?}"
                );
            }
            other => panic!("undecided, got {other:?}"),
        }
    }
}

/// A date stored under its range, or an impossible one no axiom reads, takes away no class pair
/// and leaves an explanation what proves the statement, no axiom more.
#[test]
fn a_stored_date_costs_no_pair_and_no_explanation() {
    const HIERARCHY: &str = ":A rdfs:subClassOf :B . :B rdfs:subClassOf :C ,
         [ owl:unionOf ( :D :E ) ] . :D rdfs:subClassOf :F . :E rdfs:subClassOf :F . :a a :A .
         :p a owl:DatatypeProperty ; rdfs:range xsd:date . :q a owl:DatatypeProperty .";
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let mut wrong = Vec::new();
    for value in [
        r#":a :p "2001-01-01"^^xsd:date ."#,
        r#":a :q "2001-02-29"^^xsd:date ."#,
    ] {
        let dl = pipeline();
        insert(&dl, &format!("{HIERARCHY} {value}")).expect("data");
        let report = dl
            .store()
            .classify(&ReadScope::All)
            .expect("classification");
        let pairs = ["AB", "AC", "AF", "BC", "BF", "DF", "EF"]
            .map(|p| (format!("{EX}{}", &p[..1]), format!("{EX}{}", &p[1..])));
        if report.subsumptions != pairs {
            wrong.push(format!("{value} pairs {:?}", report.subsumptions));
        }
        let (a, f) = (named("a"), named("F"));
        let statement = [
            a.as_ref().into(),
            rdf_type.as_ref().into(),
            f.as_ref().into(),
        ];
        let explained = dl.store().explain_dl(&ReadScope::All, statement);
        let explained = explained.expect("decided").expect("a F holds");
        let mut axioms: Vec<String> = (explained.axioms.iter())
            .map(|axiom| axiom.axiom.replace(EX, ":"))
            .collect();
        axioms.sort();
        let five = [
            "ClassAssertion(<:A> <:a>)",
            "SubClassOf(<:A> <:B>)",
            "SubClassOf(<:B> ObjectUnionOf(<:D> <:E>))",
            "SubClassOf(<:D> <:F>)",
            "SubClassOf(<:E> <:F>)",
        ];
        if axioms != five {
            wrong.push(format!("{value} explained by {axioms:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A name used as two kinds (*OWL 2 Structural Specification* §5.8.1) that has no part in a proof
/// takes no explanation away: the five axioms here prove the statement whatever `:r` is.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_statement_beside_a_name_of_two_kinds_is_explained() {
    let dl = pipeline();
    insert(
        &dl,
        r#":A rdfs:subClassOf :B . :B rdfs:subClassOf [ owl:unionOf ( :D :E ) ] .
           :D rdfs:subClassOf :F . :E rdfs:subClassOf :F . :a a :A .
           :r a owl:ObjectProperty , owl:DatatypeProperty . :a :r "x" . :a :r :b ."#,
    )
    .expect("data");
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let (a, f) = (named("a"), named("F"));
    let statement = [
        a.as_ref().into(),
        rdf_type.as_ref().into(),
        f.as_ref().into(),
    ];
    let explained = dl.store().explain_dl(&ReadScope::All, statement);
    let explained = explained.expect("decided").expect("a F holds");
    let axioms: Vec<String> = (explained.axioms.iter())
        .map(|axiom| axiom.axiom.replace(EX, ":"))
        .collect();
    for axiom in [
        "ClassAssertion(<:A> <:a>)",
        "SubClassOf(<:A> <:B>)",
        "SubClassOf(<:B> ObjectUnionOf(<:D> <:E>))",
        "SubClassOf(<:D> <:F>)",
        "SubClassOf(<:E> <:F>)",
    ] {
        assert!(axioms.iter().any(|a| a == axiom), "{axiom} in {axioms:#?}");
    }
}

/// A definition of a built-in datatype (§11.2 allows none) that empties it leaves the source no
/// model: it alone gives every statement, though the engines need the axiom beside it that uses
/// the datatype. What they name proves the statement, but nobody showed that all of it is needed.
/// Without the definition the smallest set is told minimal.
#[test]
fn an_explanation_beside_a_datatype_in_doubt_is_not_called_minimal() {
    const USES: &str = ":B a owl:Class . :p a owl:DatatypeProperty .
         :x a [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom xsd:integer ] .";
    let emptied = "xsd:integer a rdfs:Datatype ; owl:equivalentClass
         [ a rdfs:Datatype ; owl:datatypeComplementOf rdfs:Literal ] .";
    let reaches = "[ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom xsd:integer ]
         rdfs:subClassOf [ owl:unionOf ( :C :D ) ] . :C rdfs:subClassOf :B . :D rdfs:subClassOf :B .";
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    for (more, axioms, minimal) in [(emptied, 2, false), (reaches, 4, true)] {
        let dl = pipeline_with(DlConfig {
            consistency: DlConsistency::Off,
            ..DlConfig::default()
        });
        insert(&dl, &format!("{USES} {more}")).expect("data");
        let (x, b) = (named("x"), named("B"));
        let statement = [
            x.as_ref().into(),
            rdf_type.as_ref().into(),
            b.as_ref().into(),
        ];
        let explained = dl.store().explain_dl(&ReadScope::All, statement);
        let explained = explained.expect("decided").expect("x a B follows");
        let told = (
            explained.axioms.len(),
            explained.verified,
            explained.minimal,
        );
        assert_eq!(told, (axioms, true, minimal), "{explained:?}");
    }
}

/// Spec (C-501): a budget that stops the first entailment test leaves the explanation
/// undecided, an incomplete answer naming the budget, never "doesn't hold" (w a D holds:
/// the test above).
#[test]
fn a_dl_explanation_stopped_before_its_first_test_is_undecided() {
    let dl = pipeline_with(DlConfig {
        explanation_tests: Some(0),
        ..DlConfig::default()
    });
    insert(&dl, DATA).expect("data");
    let (w, d) = (named("w"), named("D"));
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let answer = dl.store().explain_dl(
        &ReadScope::All,
        [
            w.as_ref().into(),
            rdf_type.as_ref().into(),
            d.as_ref().into(),
        ],
    );
    let Err(StoreError::Incomplete(answer)) = answer else {
        panic!("undecided, got {answer:?}");
    };
    assert!(
        answer
            .status
            .reasons
            .iter()
            .any(|r| r.source == "dl" && r.text.contains("dl.explanation_tests")),
        "{answer:?}"
    );
}

/// `w a D`'s explanation over `B ⊑ D`, `C ⊑ D` (default graph) and `data`, which asserts `w`
/// a union of `B` and `C` in named graphs: per axiom, per graph (the default graph `None`,
/// a named one by its last segment) the predicates of its triples by local name, sorted.
/// Every triple it lists under a graph is checked first to be asserted in that graph.
fn graphs_explained(data: &str) -> Vec<Vec<(Option<String>, Vec<String>)>> {
    let dl = pipeline();
    let subclasses = ":B rdfs:subClassOf :D . :C rdfs:subClassOf :D .";
    insert(&dl, &format!("{subclasses} {data}")).expect("data");
    let (w, d) = (named("w"), named("D"));
    let rdf_type = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let statement: [TermRef<'_>; 3] = [
        w.as_ref().into(),
        rdf_type.as_ref().into(),
        d.as_ref().into(),
    ];
    // Only a reader of every graph gets an explanation; a reader of some is refused.
    let some = ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        ..GraphAccess::default()
    }));
    let answer = dl.store().explain_dl(&some, statement);
    assert_eq!(
        answer.unwrap_err().to_string(),
        crate::explanation_refusal_tests::DETAIL,
    );
    let local = |t: &str| {
        let iri = t.trim_end_matches('>');
        iri.rsplit(['/', '#']).next().unwrap_or(iri).to_owned()
    };
    let explained = dl
        .store()
        .explain_dl(&ReadScope::All, statement)
        .expect("decided")
        .expect("w a D holds under OWL 2 DL");
    // Every triple listed under a graph is asserted in that graph: the store's asserted
    // quads, as N-Triples terms, by graph (`None`: the default graph).
    let export = dl
        .store()
        .export_dataset(&ReadScope::All, DatasetBackupFormat::NQuads)
        .expect("an export");
    let parser = RdfParser::from_format(RdfFormat::NQuads).for_reader(&export.payload[..]);
    let asserted: HashSet<(Option<String>, [String; 3])> = parser
        .map(|quad| {
            let q = quad.expect("the export's quads");
            let graph = (!q.graph_name.is_default_graph()).then(|| q.graph_name.to_string());
            let (s, p, o) = (q.subject, q.predicate, q.object);
            (graph, [s.to_string(), p.to_string(), o.to_string()])
        })
        .collect();
    for (graph, triples) in explained.axioms.iter().flat_map(|a| &a.sources) {
        for triple in triples {
            let listed = (graph.clone(), triple.clone());
            assert!(asserted.contains(&listed), "{listed:?} isn't asserted");
        }
    }
    let mut axioms: Vec<_> = explained
        .axioms
        .iter()
        .map(|a| {
            let sources = a.sources.iter().map(|(graph, triples)| {
                let mut predicates: Vec<String> = triples.iter().map(|t| local(&t[1])).collect();
                predicates.sort();
                (graph.as_deref().map(local), predicates)
            });
            sources.collect::<Vec<_>>()
        })
        .collect();
    axioms.sort();
    axioms
}

/// Spec (`ExplainedAxiom::sources`: per graph, the triples of the axiom's RDF form that
/// graph asserts; the default graph first, then named graphs by IRI): every triple is listed
/// under each graph that holds it and under no other.
#[test]
fn an_explanation_lists_each_triple_under_the_graph_that_holds_it() {
    let g = |graph: Option<&str>, predicates: &[&str]| {
        let predicates = predicates.iter().map(|p| (*p).to_owned()).collect();
        (graph.map(str::to_owned), predicates)
    };
    let sub = vec![g(None, &["subClassOf"])];
    let list = ["first", "first", "rest", "rest"];
    let union = [&list[..], &["unionOf"]].concat();
    let whole = [&list[..], &["type", "unionOf"]].concat();
    // The class assertion's own triple in g1, the union it names in g2.
    let split = vec![g(Some("g1"), &["type"]), g(Some("g2"), &union)];
    // The same, and the class assertion's own triple in g4 as well (written first).
    let twice = vec![
        g(Some("g1"), &["type"]),
        g(Some("g2"), &union),
        g(Some("g4"), &["type"]),
    ];
    // All of the axiom in g1: one graph, every triple under it.
    let plain = vec![g(Some("g1"), &whole)];
    let cases = [
        (
            "GRAPH :g1 { :w a _:u } GRAPH :g2 { _:u owl:unionOf ( :B :C ) }",
            split,
        ),
        (
            "GRAPH :g4 { :w a _:u } GRAPH :g1 { :w a _:u } GRAPH :g2 { _:u owl:unionOf ( :B :C ) }",
            twice,
        ),
        ("GRAPH :g1 { :w a _:u . _:u owl:unionOf ( :B :C ) }", plain),
    ];
    for (data, assertion) in cases {
        let mut want = vec![assertion, sub.clone(), sub.clone()];
        want.sort();
        assert_eq!(graphs_explained(data), want, "{data}");
    }
}

#[test]
fn a_dl_rejection_names_the_axioms_with_no_model() {
    let dl = pipeline();
    insert(
        &dl,
        ":A owl:equivalentClass [ owl:unionOf ( :B :C ) ] . :B owl:disjointWith :D . \
         :C owl:disjointWith :D . :Q rdfs:subClassOf :R . :x a :Q .",
    )
    .expect("schema");
    let rejected = insert(&dl, ":x a :A , :D .");
    let Err(MutationError::Rejected(reject)) = rejected else {
        panic!("expected a rejection, got {rejected:?}");
    };
    assert!(
        reject.detail.contains("have no model together"),
        "{}",
        reject.detail
    );
    let evidence = reject.explanation.expect("an explanation").evidence;
    let mentions = |local: &str| {
        evidence.iter().any(|e| {
            [&e.subject, &e.predicate, &e.object]
                .iter()
                .any(|t| t.contains(local))
        })
    };
    assert!(
        mentions("example.com/A") && mentions("example.com/D"),
        "{evidence:#?}"
    );
    assert!(!mentions("example.com/R"), "noise in {evidence:#?}");
    assert!(evidence.iter().all(|e| e.role == "axiom"));
}
