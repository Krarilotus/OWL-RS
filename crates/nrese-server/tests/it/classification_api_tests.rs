//! `GET /dataset/classification` and `/dataset/realisation`: the OWL 2 DL hierarchy and
//! types of the loaded ontology, as JSON and as N-Triples.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nrese_reasoner::ReasonerConfig;
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;
use tower::util::ServiceExt;

use crate::support::{body_text, test_app_with_store_config};

const ONTOLOGY: &str = r#"
@prefix ex: <http://example.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:Dog rdfs:subClassOf ex:Mammal , [ a owl:Restriction ; owl:onProperty ex:has ; owl:someValuesFrom ex:Tail ] .
ex:Mammal rdfs:subClassOf ex:Animal .
ex:TailedThing owl:equivalentClass [ a owl:Restriction ; owl:onProperty ex:has ; owl:someValuesFrom ex:Tail ] .
ex:Rock owl:disjointWith ex:Animal .
ex:PetRock rdfs:subClassOf ex:Rock , ex:Dog .
ex:Odd rdfs:subClassOf [ owl:unionOf ( ex:Dog ex:Mammal ) ] .
ex:rex a ex:Odd .
"#;

fn get(accept: &str) -> Result<Request<Body>, axum::http::Error> {
    get_at("/dataset/classification", accept)
}

fn get_at(uri: &str, accept: &str) -> Result<Request<Body>, axum::http::Error> {
    Request::builder()
        .uri(uri)
        .method(Method::GET)
        .header("accept", accept)
        .body(Body::empty())
}

#[tokio::test]
async fn the_hierarchy_as_json_and_as_triples() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("pets.ttl");
    std::fs::write(&path, ONTOLOGY)?;
    let app = test_app_with_store_config(
        StoreConfig::in_memory().with_ontology(path),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )?;
    let response = app.clone().oneshot(get("application/json")?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    let pairs: Vec<(String, String)> = serde_json::from_value(json["subsumptions"].clone())?;
    let has = |a: &str, b: &str| {
        pairs.contains(&(
            format!("http://example.com/{a}"),
            format!("http://example.com/{b}"),
        ))
    };
    assert!(has("Dog", "Animal") && has("Dog", "TailedThing") && has("Mammal", "Animal"));
    assert!(!has("Animal", "Dog"));
    assert_eq!(
        json["unsatisfiable"],
        serde_json::json!(["http://example.com/PetRock"])
    );
    // The union (Odd ⊑ Dog ⊔ Mammal) is classified, not skipped: Odd ⊑ Mammal.
    assert!(has("Odd", "Mammal") && has("Odd", "Animal") && !has("Odd", "Dog"));
    assert_eq!(json["profile"], "OWL 2 DL");
    assert_eq!(json["engine"], "tableau");
    assert_eq!(json["complete"], true);
    assert_eq!(json["consistent"], true);

    let response = app.clone().oneshot(get("application/n-triples")?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let text = body_text(response).await?;
    assert!(text.contains(
        "<http://example.com/Dog> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.com/TailedThing> ."
    ));
    assert!(text.contains("<http://example.com/PetRock> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://www.w3.org/2002/07/owl#Nothing> ."));

    // Realisation: rex is an Odd, so a Mammal and an Animal.
    let response = app
        .clone()
        .oneshot(get_at("/dataset/realisation", "application/json")?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    assert_eq!(json["complete"], true);
    let types: Vec<String> =
        serde_json::from_value(json["types"]["http://example.com/rex"].clone())?;
    for class in ["Odd", "Mammal", "Animal"] {
        assert!(
            types.contains(&format!("http://example.com/{class}")),
            "{types:?}"
        );
    }
    assert!(!types.contains(&"http://example.com/Dog".to_owned()));
    let response = app
        .oneshot(get_at("/dataset/realisation", "application/n-triples")?)
        .await?;
    let text = body_text(response).await?;
    assert!(text.contains(
        "<http://example.com/rex> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.com/Animal> ."
    ));
    Ok(())
}

/// No model: `a : A`, `R(a, b)`, `A ⊑ ∀R.∃S.⊥` with `R ∘ S ⊑ S` and `S ∘ R ⊑ R`. The RL
/// rules see no clash, and the universal over the irregular `R` is left out of the DL
/// engines, so nothing decides it (witness `lane-d-classification-witness-84baa169`).
const UNDECIDED: &str = r#"
@prefix ex: <http://example.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:R a owl:ObjectProperty .
ex:S a owl:ObjectProperty .
ex:A a owl:Class .
ex:S owl:propertyChainAxiom ( ex:R ex:S ) .
ex:R owl:propertyChainAxiom ( ex:S ex:R ) .
ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:R ;
    owl:allValuesFrom [ a owl:Restriction ; owl:onProperty ex:S ; owl:someValuesFrom owl:Nothing ] ] .
ex:a a ex:A ; ex:R ex:b .
"#;

/// No model, decided: `⊤ ⊑ ∃r.⊥` (witness `lane-d-draft-witness-cab7e725`), with a class
/// below `owl:Thing` and a member.
const INCONSISTENT: &str = r#"
@prefix ex: <http://example.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:A rdfs:subClassOf ex:B .
owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:r ; owl:someValuesFrom owl:Nothing ] .
ex:a a ex:A .
"#;

/// Declarations only: a model, nothing to list.
const DECLARED: &str = r#"
@prefix ex: <http://example.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
ex:A a owl:Class .
"#;

/// A restriction with no property: the reader leaves the axiom out (a fatal diagnostic),
/// so the rest's model says nothing of the whole.
const MALFORMED: &str = r#"
@prefix ex: <http://example.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:A a owl:Class ; rdfs:subClassOf [ a owl:Restriction ] .
"#;

const ROUTES: [&str; 4] = [
    "/dataset/classification",
    "/dataset/realisation",
    "/api/v1/repositories/nrese/classification",
    "/api/v1/repositories/nrese/realisation",
];

/// Every form of every route states the verdict or its absence (notes N4 design, G4-1 and
/// G4-2): JSON `consistent` is `true`, `false` or `null` with `consistency`; an
/// inconsistency lists no class and is the one triple `owl:Thing ⊑ owl:Nothing`; the
/// N-Triples form carries `NRESE-Completeness`, so an undecided answer is never an
/// unmarked list.
#[tokio::test]
async fn every_form_states_the_verdict_or_its_absence() -> Result<(), Box<dyn std::error::Error>> {
    const INCONSISTENCY: &str = "<http://www.w3.org/2002/07/owl#Thing> \
        <http://www.w3.org/2000/01/rdf-schema#subClassOf> \
        <http://www.w3.org/2002/07/owl#Nothing> .\n";
    // (name, ontology, consistent, consistency, header's status)
    let cases = [
        (
            "undecided",
            UNDECIDED,
            serde_json::Value::Null,
            "unknown",
            "sound-only",
        ),
        (
            "inconsistent",
            INCONSISTENT,
            serde_json::json!(false),
            "inconsistent",
            "complete",
        ),
        (
            "declared",
            DECLARED,
            serde_json::json!(true),
            "consistent",
            "complete",
        ),
        (
            "malformed",
            MALFORMED,
            serde_json::Value::Null,
            "unknown",
            "sound-only",
        ),
    ];
    let mut wrong = Vec::new();
    for (name, ontology, consistent, consistency, status) in cases {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("ontology.ttl");
        std::fs::write(&path, ontology)?;
        let app = test_app_with_store_config(
            StoreConfig::in_memory().with_ontology(path),
            PolicyConfig::default(),
            ReasonerConfig::default(),
        )?;
        for route in ROUTES {
            let response = app
                .clone()
                .oneshot(get_at(route, "application/json")?)
                .await?;
            let header = response.headers()["nrese-completeness"]
                .to_str()?
                .to_owned();
            let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
            // Spec: docs/spec/reasoning-semantics.md:135. Classification and realisation
            // give one completeness verdict in their body and their header.
            assert_eq!(header.split(';').next(), Some(status), "{name} {route}");
            assert!(
                header.contains("regime=owl2-dl"),
                "{name} {route}: {header}"
            );
            assert_eq!(json["complete"], status == "complete", "{name} {route}");
            assert_eq!(
                json["incomplete"].as_array().is_some_and(Vec::is_empty),
                status == "complete",
                "{name} {route}"
            );
            if consistency == "inconsistent" {
                assert!(header.contains("inconsistent"), "{header}");
                assert!(json.get("consistency_reason").is_none(), "{json}");
            }
            if name == "declared" {
                let mut head = get_at(route, "application/json")?;
                *head.method_mut() = Method::HEAD;
                let head = app.clone().oneshot(head).await?;
                assert_eq!(head.status(), StatusCode::OK, "{route}");
                assert!(
                    !head.headers().contains_key("nrese-completeness"),
                    "{route}"
                );
                assert!(body_text(head).await?.is_empty());
            }
            if (&json["consistent"], &json["consistency"])
                != (&consistent, &serde_json::json!(consistency))
            {
                wrong.push(format!(
                    "{name} {route} json: consistent {}, consistency {}; expected {consistent}, \
                     {consistency}",
                    json["consistent"], json["consistency"]
                ));
            }
            let listed = ["subsumptions", "unsatisfiable", "equivalent_to_thing"]
                .iter()
                .any(|f| json[f].as_array().is_some_and(|l| !l.is_empty()))
                || json["types"].as_object().is_some_and(|t| !t.is_empty());
            if consistency == "inconsistent" && listed {
                wrong.push(format!(
                    "{name} {route} json: an inconsistency with a list: {json}"
                ));
            }
            let response = app
                .clone()
                .oneshot(get_at(route, "application/n-triples")?)
                .await?;
            let header = response
                .headers()
                .get("nrese-completeness")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let triples = body_text(response).await?;
            let body_ok = match consistency {
                "inconsistent" => {
                    let mut lines = triples.split_inclusive('\n');
                    lines.next() == Some(INCONSISTENCY)
                        && lines.next().is_some_and(|line| {
                            line.starts_with("# ") && line.contains("inconsistent")
                        })
                        && lines.next().is_none()
                }
                _ => !triples.contains("owl#Nothing"),
            };
            if !body_ok {
                wrong.push(format!("{name} {route} triples: {triples:?}"));
            }
            let marked = header.as_deref().is_some_and(|h| {
                h.split(';').next() == Some(status)
                    && (status == "complete" || h.contains("consistency not decided"))
                    && (consistency != "inconsistent" || h.contains("consistency:"))
            });
            if !marked {
                wrong.push(format!(
                    "{name} {route} triples: NRESE-Completeness {header:?}, expected {status}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// An ontology with an axiom that the DL engines leave out for two causes, one in each operand
/// of an intersection; `operands` is that intersection's list.
fn two_causes(operands: &str) -> String {
    format!(
        r#"
@prefix ex: <http://example.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:r1 a owl:ObjectProperty . ex:r2 a owl:ObjectProperty . ex:r3 a owl:ObjectProperty .
ex:p a owl:ObjectProperty . ex:t a owl:ObjectProperty . ex:u a owl:ObjectProperty .
ex:r3 owl:propertyChainAxiom ( ex:r1 ex:r2 ) ; rdfs:subPropertyOf ex:r1 .
ex:A a owl:Class . ex:C a owl:Class .
_:x a owl:Restriction ; owl:onProperty ex:r1 ; owl:allValuesFrom ex:C .
_:y a owl:Restriction ; owl:onProperty ex:t ;
    owl:maxQualifiedCardinality "1"^^xsd:nonNegativeInteger ;
    owl:onClass [ a owl:Restriction ; owl:onProperty ex:u ;
        owl:maxCardinality "4294967295"^^xsd:nonNegativeInteger ] .
ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ;
    owl:someValuesFrom [ a owl:Class ; owl:intersectionOf {operands} ] ] .
"#
    )
}

/// Spec: `crates/nrese-owl/src/clauses.rs` (`Normalised::unsupported`: the axioms the clauses
/// don't cover, and why) with OWL 2 Structural Specification §3 and §8.1.1 (an ontology's axioms
/// and an intersection's operands are sets, so their order carries no meaning): an axiom left
/// out for more than one cause has all its causes named in the classification's reasons, the
/// same reasons whatever order the input lists them in.
#[tokio::test]
async fn the_classification_names_every_cause_an_axiom_is_left_out_for()
-> Result<(), Box<dyn std::error::Error>> {
    // Each cause once, ordered by its text, then the reader's diagnostic (the fixture's
    // property hierarchy is outside OWL 2 DL). The engines name the hierarchy's automaton
    // they could not build; the reader's finding is the diagnostic counted apart.
    const LEFT_OUT: &str = "axioms left out: a cardinality whose negation is past 4294967295; \
        axioms left out: a role automaton the engine could not build; \
        1 reader diagnostics (not OWL 2 DL, left out)";
    let consistency = format!("consistency not decided (unsupported): {LEFT_OUT}");
    let mut wrong = Vec::new();
    let mut told = Vec::new();
    for operands in ["( _:x _:y )", "( _:y _:x )"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("two-causes.ttl");
        std::fs::write(&path, two_causes(operands))?;
        let app = test_app_with_store_config(
            StoreConfig::in_memory().with_ontology(path),
            PolicyConfig::default(),
            ReasonerConfig::default(),
        )?;
        let response = app.oneshot(get("application/json")?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
        let reasons: Vec<String> = (json["incomplete"].as_array().into_iter().flatten())
            .filter_map(|r| r.as_str().map(str::to_owned))
            .collect();
        // The consistency reason names every cause, and no reason names a part of them only.
        if !reasons.contains(&consistency) || !reasons.iter().all(|r| r.contains(LEFT_OUT)) {
            wrong.push(format!(
                "{operands}: engine {}, {reasons:?}",
                json["engine"]
            ));
        }
        told.push(reasons);
    }
    if told[0] != told[1] {
        wrong.push(format!("the two orders differ: {told:?}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// An EL ontology with an irregular role hierarchy (`r1 ∘ r2 ⊑ r3`, `r3 ⊑ r1`): outside
/// OWL 2 DL, so the DL engines leave the chain out; the EL classifier answers by default.
const IRREGULAR: &str = r#"
@prefix ex: <http://example.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:r1 a owl:ObjectProperty . ex:r2 a owl:ObjectProperty . ex:r3 a owl:ObjectProperty .
ex:r3 owl:propertyChainAxiom ( ex:r1 ex:r2 ) ; rdfs:subPropertyOf ex:r1 .
ex:A a owl:Class . ex:B a owl:Class . ex:C a owl:Class . ex:D a owl:Class .
ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:r1 ; owl:someValuesFrom ex:B ] .
ex:B rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:r2 ; owl:someValuesFrom ex:C ] .
[ a owl:Restriction ; owl:onProperty ex:r3 ; owl:someValuesFrom ex:C ] rdfs:subClassOf ex:D .
"#;

/// An EL ontology whose role hierarchy §11.2 as printed admits but SROIQ's order doesn't:
/// `m ∘ k ⊑ u`, `n ⊑ m`, `v ∘ j ⊑ n`, `w ⊑ v`, `u ∘ i ⊑ w`. The chains need `m, k < u`,
/// `v, j < n` and `u, i < w`, a strict order, and no property is below one it must precede.
/// Horrocks, Kutz and Sattler's Definition 2 (KR 2006) also orders each plain inclusion
/// between different roles (`n < m`, `w < v`), which closes the cycle `u < w < v < n < m <
/// u`: the reader reports the hierarchy, and the engines leave out what needs `u`'s automaton.
const SROIQ_IRREGULAR: &str = r#"
@prefix ex: <http://example.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:u a owl:ObjectProperty . ex:m a owl:ObjectProperty . ex:n a owl:ObjectProperty .
ex:v a owl:ObjectProperty . ex:w a owl:ObjectProperty .
ex:i a owl:ObjectProperty . ex:j a owl:ObjectProperty . ex:k a owl:ObjectProperty .
ex:u owl:propertyChainAxiom ( ex:m ex:k ) .
ex:n rdfs:subPropertyOf ex:m ; owl:propertyChainAxiom ( ex:v ex:j ) .
ex:w rdfs:subPropertyOf ex:v ; owl:propertyChainAxiom ( ex:u ex:i ) .
ex:A a owl:Class . ex:B a owl:Class . ex:D a owl:Class .
ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:u ; owl:someValuesFrom ex:B ] .
[ a owl:Restriction ; owl:onProperty ex:u ; owl:someValuesFrom ex:B ] rdfs:subClassOf ex:D .
"#;

/// Spec: an input whose role hierarchy has no regular order by SROIQ (Horrocks, Kutz and
/// Sattler, KR 2006, Def. 2), though §11.2 as printed admits it, is reported as an
/// irregular role hierarchy outside the guarantee. The EL classifier still answers. The
/// header, the JSON record and the N-Triples form's comment line name the irregular
/// hierarchy. The record and the comment say the input breaks OWL 2 DL's global
/// restrictions. Under `dl-part` the DL engines name both things they left out: their role
/// automaton and the reader's diagnostic.
///
/// History: on 7 Dec this input stood for one within OWL 2 DL that only the engines' own
/// role order excluded, and the record had to name that cause as the engines' alone. Since
/// 18 Dec the reader checks SROIQ's order too. That is the engines' order: their automata
/// are refused where Def. 2 has no order, and nowhere else. So no role hierarchy is now
/// within OWL 2 DL yet refused by the engines alone, and the 7 Dec premise has no instance.
#[tokio::test]
async fn an_input_irregular_by_sroiqs_order_is_reported_as_an_irregular_hierarchy()
-> Result<(), Box<dyn std::error::Error>> {
    const LABEL: &str = "an irregular role hierarchy";
    const BREAKS: &str =
        "breaks OWL 2 DL's global restrictions; reasoners that check them refuse it";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("sroiq-irregular.ttl");
    std::fs::write(&path, SROIQ_IRREGULAR)?;
    let mut dl_part = StoreConfig::in_memory().with_ontology(&path);
    dl_part.dl.outside_profile = nrese_store::OutsideProfile::DlPart;
    let engines =
        test_app_with_store_config(dl_part, PolicyConfig::default(), ReasonerConfig::default())?;
    let response = engines.oneshot(get("application/json")?).await?;
    let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    let left_out = json["incomplete"].to_string();
    assert!(
        left_out.contains("axioms left out: a role automaton the engine could not build")
            && left_out.contains("reader diagnostics (not OWL 2 DL, left out)"),
        "setup: {json}"
    );
    let (header, json, comment) = classified(SROIQ_IRREGULAR).await?;
    let record = &json["outside_profile"];
    let named = labels(&json).iter().any(|label| label == LABEL)
        && header.contains(LABEL)
        && comment.contains(LABEL);
    let warned = record["not_guaranteed"]
        .as_str()
        .is_some_and(|t| t.contains(BREAKS))
        && comment.contains(BREAKS);
    assert!(
        named && warned && comment.starts_with('#'),
        "named {named}; warned {warned}; header {header:?}; record {record}; \
         comment {comment:?}"
    );
    Ok(())
}

/// The classification of `ontology` by a store with the defaults (`dl.outside_profile =
/// proven`): the `NRESE-Completeness` header, the JSON, and the N-Triples form's first line.
/// Checked first: the EL classifier answered, listing `A ⊑ D`.
async fn classified(
    ontology: &str,
) -> Result<(String, serde_json::Value, String), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ontology.ttl");
    std::fs::write(&path, ontology)?;
    let app = test_app_with_store_config(
        StoreConfig::in_memory().with_ontology(path),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )?;
    let response = app.clone().oneshot(get("application/json")?).await?;
    let header = response
        .headers()
        .get("nrese-completeness")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    let triples = body_text(app.oneshot(get("application/n-triples")?).await?).await?;
    let comment = triples.lines().next().unwrap_or_default().to_owned();
    let pairs: Vec<(String, String)> = serde_json::from_value(json["subsumptions"].clone())?;
    let a_under_d = (
        "http://example.com/A".to_owned(),
        "http://example.com/D".to_owned(),
    );
    assert!(
        json["engine"] == "el" && pairs.contains(&a_under_d),
        "{json}"
    );
    Ok((header, json, comment))
}

/// The record's `what`, as texts.
fn labels(json: &serde_json::Value) -> Vec<String> {
    json["outside_profile"]["what"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|label| label.as_str().map(str::to_owned))
        .collect()
}

/// [`SROIQ_IRREGULAR`] beside a disconnected hierarchy that breaks §11.2
/// (`r1 ∘ r2 ⊑ r3` needs `r1` before `r3`, and `r3 ⊑ r1` puts `r1` above it), on fresh
/// properties no class axiom uses.
const BESIDE_AN_IRREGULAR_HIERARCHY: &str = "
ex:r1 a owl:ObjectProperty . ex:r2 a owl:ObjectProperty . ex:r3 a owl:ObjectProperty .
ex:r3 owl:propertyChainAxiom ( ex:r1 ex:r2 ) ; rdfs:subPropertyOf ex:r1 .
";

/// Spec: the reader's finding (an irregular role hierarchy, §11.2) and the DL engines' own
/// omission (`u`'s automaton, which they could not build) are two causes, and the record
/// names both, in the header, the JSON and the N-Triples comment; it says the input breaks
/// OWL 2 DL's global restrictions, which reasoners that check them refuse. The EL
/// classifier still answers `A ⊑ D`.
#[tokio::test]
async fn an_answer_past_an_irregular_hierarchy_and_an_engine_omission_names_both()
-> Result<(), Box<dyn std::error::Error>> {
    let ontology = format!("{SROIQ_IRREGULAR}{BESIDE_AN_IRREGULAR_HIERARCHY}");
    let (header, json, comment) = classified(&ontology).await?;
    let what = labels(&json);
    let missing: Vec<&str> = [
        "an irregular role hierarchy",
        "a role automaton the engine could not build",
    ]
    .into_iter()
    .filter(|label| {
        !what.iter().any(|w| w == label) || !header.contains(label) || !comment.contains(label)
    })
    .collect();
    let warned = json["outside_profile"]["not_guaranteed"]
        .as_str()
        .is_some_and(|t| {
            t.contains("breaks OWL 2 DL's global restrictions; reasoners that check them refuse it")
        });
    assert!(
        missing.is_empty() && warned,
        "missing {missing:?}; header {header:?}; record {}; comment {comment:?}",
        json["outside_profile"]
    );
    Ok(())
}

/// The EL classifier's answer on an input outside OWL 2 DL says so in every form: the
/// header names what the DL engines left out (the hierarchy the reader found irregular,
/// §11.2, and the automaton the engines could not build for it) and the procedure, the JSON
/// carries the record with its two texts, the second saying the input breaks OWL 2 DL's
/// global restrictions, and the N-Triples form starts with a comment line saying both.
/// Without a range, the answer is complete. Every form is checked; the failures are reported
/// together.
#[tokio::test]
async fn an_answer_outside_owl2_dl_is_marked_in_every_form()
-> Result<(), Box<dyn std::error::Error>> {
    const WHAT: &str = "an irregular role hierarchy, a role automaton the engine could not build";
    const HEADER: &str = "complete; regime=owl2-dl; outside=\"an irregular role hierarchy, a role \
        automaton the engine could not build\"; by=el";
    const GUARANTEED: &str = "Every subsumption listed holds under the OWL 2 Direct Semantics.";
    const NOT_GUARANTEED: &str = "That other OWL 2 DL reasoners give this answer: the input \
        breaks OWL 2 DL's global restrictions; reasoners that check them refuse it.";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("irregular.ttl");
    std::fs::write(&path, IRREGULAR)?;
    let app = test_app_with_store_config(
        StoreConfig::in_memory().with_ontology(path),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )?;
    let header = |response: &axum::response::Response| {
        response
            .headers()
            .get("nrese-completeness")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let mut wrong = Vec::new();
    for route in [ROUTES[0], ROUTES[2]] {
        let response = app
            .clone()
            .oneshot(get_at(route, "application/json")?)
            .await?;
        if header(&response).as_deref() != Some(HEADER) {
            wrong.push(format!("{route} json: header {:?}", header(&response)));
        }
        let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
        let outside = &json["outside_profile"];
        let texts = outside["guaranteed"]
            .as_str()
            .is_some_and(|t| t.starts_with(GUARANTEED))
            && outside["not_guaranteed"]
                .as_str()
                .is_some_and(|t| t.starts_with(NOT_GUARANTEED));
        if (&json["engine"], &json["complete"]) != (&"el".into(), &true.into())
            || outside["what"]
                != serde_json::json!([
                    "an irregular role hierarchy",
                    "a role automaton the engine could not build"
                ])
            || outside["by"] != "el"
            || !texts
        {
            wrong.push(format!("{route} json: {json}"));
        }
        let response = app
            .clone()
            .oneshot(get_at(route, "application/n-triples")?)
            .await?;
        if header(&response).as_deref() != Some(HEADER) {
            wrong.push(format!("{route} triples: header {:?}", header(&response)));
        }
        let triples = body_text(response).await?;
        let first = triples.lines().next().unwrap_or_default();
        let marked = first.starts_with(&format!(
            "# The DL engines leave out {WHAT}; answered by el."
        )) && first.contains(&format!("Guaranteed: {GUARANTEED}"))
            && first.contains(&format!("Not guaranteed: {NOT_GUARANTEED}"));
        let answered = triples.contains(
            "<http://example.com/A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.com/D> .",
        );
        if !(marked && answered) {
            wrong.push(format!("{route} triples: {triples:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}
