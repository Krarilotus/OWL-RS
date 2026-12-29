use nrese_reasoner::RuleProgram;
use nrese_store::{
    DlConfig, DlConsistency, DlEntailment, Entailment, MutationPipeline, StoreError,
};

use super::super::{PREFIXES, insert, pipeline_with};
use super::{Entailed, INCONSISTENT, entailed, turtle};

const CLASH_DECLARATIONS: &str =
    ":A a owl:Class . :B a owl:Class . :C a owl:Class . :D a owl:Class . :Q a owl:Class .";
const NAMED: &str = ":A a owl:Class . :a a :A .";
const DL_PREFIX: &str = "under OWL 2 DL: ";

fn rules(dl: &MutationPipeline) -> RuleProgram {
    dl.reasoner()
        .config()
        .materialised_program()
        .expect("rules")
}

fn unchecked(data: &str) -> MutationPipeline {
    let dl = pipeline_with(DlConfig {
        consistency: DlConsistency::Off,
        ..DlConfig::default()
    });
    if !data.is_empty() {
        insert(&dl, data).expect("premise");
    }
    dl
}

fn preloaded(data: &str) -> MutationPipeline {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("premise.ttl");
    let prefixes = PREFIXES
        .split("PREFIX ")
        .filter(|p| !p.trim().is_empty())
        .map(|p| format!("@prefix {} .\n", p.trim()))
        .collect::<String>();
    std::fs::write(
        &file,
        format!("@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n{prefixes}{data}"),
    )
    .expect("write premise");
    let store = std::sync::Arc::new(
        nrese_store::StoreService::new(nrese_store::StoreConfig {
            dl: DlConfig {
                consistency: DlConsistency::Off,
                ..DlConfig::default()
            },
            ontology_path: Some(file),
            ..nrese_store::StoreConfig::in_memory()
        })
        .expect("store"),
    );
    let reasoner = std::sync::Arc::new(nrese_reasoner::ReasonerService::new(
        nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Dl),
    ));
    let dl = MutationPipeline::new(store, reasoner);
    dl.store()
        .rematerialise(rules(&dl))
        .expect("rematerialisation");
    dl
}

fn check_encodings(
    dl: &MutationPipeline,
    conclusion: &str,
    expected: &str,
    inconsistent_premise: bool,
) -> Result<DlEntailment, String> {
    let triples = turtle(conclusion);
    let result = dl.store().entails_dl(&triples).expect("entails_dl");
    let third = dl.store().entails(rules(dl), &triples);
    if result.answer.as_str() != expected {
        return Err(format!("expected {expected}, got {result:?}"));
    }
    let expected_holds = expected == "entailed";
    if result.holds() != expected_holds {
        return Err(format!("holds mismatch: {result:?}"));
    }
    let third_ok = match expected {
        "entailed" if inconsistent_premise => {
            matches!(third, Ok(Entailment::InconsistentPremise))
        }
        "entailed" => matches!(third, Ok(Entailment::Entailed)),
        "not-entailed" => matches!(third, Ok(Entailment::NotEntailed)),
        "unknown" => {
            matches!(&third, Err(StoreError::Undecided(why)) if why.starts_with(DL_PREFIX))
        }
        _ => unreachable!(),
    };
    if !third_ok {
        return Err(format!("third encoding mismatch for {expected}: {third:?}"));
    }
    Ok(result)
}

/// Structural Specification §§5.8.1 and 11: the union must be in OWL 2 DL.
/// A transitive functional property, incompatible property declarations, and
/// a pair of chains requiring both s < u and u < s withhold the answer.
#[test]
fn a_conclusion_breaking_joint_membership_is_unknown() {
    let chain = ":s a owl:ObjectProperty . :t a owl:ObjectProperty . :u a owl:ObjectProperty .";
    let clash = format!("{CLASH_DECLARATIONS} {INCONSISTENT} {chain}");
    let first = ":u owl:propertyChainAxiom ( :s :t ) .";
    let second = ":s owl:propertyChainAxiom ( :u :t ) .";
    let cases = [
        (
            "non-simple functional property",
            ":p a owl:ObjectProperty, owl:FunctionalProperty . :a :p :b .".to_owned(),
            ":p a owl:TransitiveProperty .",
            "unknown",
            false,
        ),
        (
            "property declaration clash",
            ":p a owl:ObjectProperty . :a :p :b .".to_owned(),
            ":p a owl:DatatypeProperty .",
            "unknown",
            false,
        ),
        (
            "joint cycle",
            format!("{clash} {first}"),
            second,
            "unknown",
            true,
        ),
        (
            "premise chain alone",
            format!("{clash} {first}"),
            ":y a :Q .",
            "entailed",
            true,
        ),
        ("conclusion chain alone", clash, second, "entailed", true),
    ];
    let mut wrong = Vec::new();
    for (case, data, conclusion, expected, inconsistent) in cases {
        let dl = unchecked(&data);
        match check_encodings(&dl, conclusion, expected, inconsistent) {
            Ok(result) => {
                if inconsistent && result.premise.as_str() != "inconsistent" {
                    wrong.push(format!(
                        "{case}: expected inconsistent premise, got {result:?}"
                    ));
                }
            }
            Err(err) => wrong.push(format!("{case}: {err}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const DEFINITION: &str = ":dt a rdfs:Datatype ; owl:equivalentClass xsd:integer .";
const USE_DEFINITION: &str = "<urn:test:c> a owl:Ontology ; owl:imports <urn:test:y> .
                              :d a owl:DatatypeProperty ; rdfs:range :dt .";

/// Mapping to RDF Table 12, Structural Specification §§4 and 11.2: unread
/// arity, ill-typed literals, anonymous equality in a conclusion, and an
/// undefined datatype all prevent vacuous entailment. An admitted conclusion
/// can use a datatype from the import closure, including one copy per axiom.
#[test]
fn an_inadmissible_conclusion_over_an_inconsistent_premise_is_unknown() {
    let base = format!("{CLASH_DECLARATIONS} {INCONSISTENT}");
    let imports = format!("{base} <urn:test:y> a owl:Ontology . {DEFINITION}");
    let repeated = format!("{USE_DEFINITION} {DEFINITION}");
    let cases = [
        (
            &base,
            ":d a owl:DatatypeProperty ; rdfs:range [
             a rdfs:Datatype ; owl:intersectionOf ( xsd:integer ) ] .",
            false,
        ),
        (
            &base,
            ":d a owl:DatatypeProperty . :a :d \"abc\"^^xsd:integer .",
            false,
        ),
        (
            &base,
            ":d a owl:DatatypeProperty . :a :d \"2001-02-29\"^^xsd:date .",
            false,
        ),
        (
            &base,
            ":d a owl:DatatypeProperty . :a :d \"2000-02-29\"^^xsd:date .",
            true,
        ),
        (&base, "_:b owl:sameAs :a .", false),
        (&base, ":dt a rdfs:Datatype .", false),
        (
            &base,
            ":d a owl:DatatypeProperty ; rdfs:range [ a rdfs:Datatype ; owl:oneOf ( 1 ) ] .",
            true,
        ),
        (&base, "xsd:integer a rdfs:Datatype .", true),
        (&imports, USE_DEFINITION, true),
        (&imports, repeated.as_str(), true),
    ];
    let mut wrong = Vec::new();
    for (data, conclusion, admitted) in cases {
        let dl = unchecked(data);
        let expected = if admitted { "entailed" } else { "unknown" };
        match check_encodings(&dl, conclusion, expected, true) {
            Ok(result) => {
                if result.premise.as_str() != "inconsistent" {
                    wrong.push(format!("{conclusion}: premise {:?}", result.premise));
                }
            }
            Err(err) => wrong.push(format!("{conclusion}: {err}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Under a data property with a range: a stated type, a superclass's, one that every choice
/// gives, and one that only one choice gives.
const CASES: &str = ":x a :A . :A rdfs:subClassOf :E , [ owl:unionOf ( :B :C ) ] .
     :B rdfs:subClassOf :D . :C rdfs:subClassOf :D . :born a owl:DatatypeProperty .";

/// Whether each conclusion over its premise gets its answer, and the premise its verdict.
fn answers(cases: &[(&str, &str, &str, &str)]) {
    let mut wrong = Vec::new();
    for &(data, conclusion, expected, premise) in cases {
        match check_encodings(
            &preloaded(data),
            conclusion,
            expected,
            premise == "inconsistent",
        ) {
            Ok(result) if result.premise.as_str() == premise => {}
            other => wrong.push(format!("{conclusion} over {data}: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A datatype the premise names and nothing defines (§11.2) is no fault of the conclusion's.
/// Where the engines notice its impossible literals (`xsd:date`), both answers are told, and so
/// is the datatype named again. One that only the conclusion names, or a second definition only
/// it gives, still withholds the answer.
#[test]
fn an_undefined_datatype_of_the_premise_withholds_no_answer() {
    let date = format!("{CASES} :born rdfs:range xsd:date .");
    let defined = format!(
        "{CASES} :T a rdfs:Datatype ; owl:equivalentClass xsd:integer . :born rdfs:range :T ."
    );
    let born = |rest: &str| format!(":born a owl:DatatypeProperty . {rest}");
    let value = born(":x :born \"2000-02-29\"^^xsd:date .");
    let undefined = born(":born rdfs:range :Undefined .");
    let second = ":T a rdfs:Datatype ; owl:equivalentClass xsd:string .";
    answers(&[
        (&date, ":x a :A .", "entailed", "consistent"),
        (&date, ":x a :E .", "entailed", "consistent"),
        (&date, ":x a :D .", "entailed", "consistent"),
        (&date, ":x a :B .", "not-entailed", "consistent"),
        (&date, &value, "not-entailed", "consistent"),
        (&date, &undefined, "unknown", "consistent"),
        (&defined, ":x a :D .", "entailed", "consistent"),
        (&defined, second, "unknown", "consistent"),
    ]);
}

/// Beside a datatype of the premise nothing judges (`rdf:JSON`), or one defined twice, what is
/// proved from the axioms read holds, an inconsistency too; a model of them settles nothing, so
/// "doesn't follow" is undecided, and the reason names the datatype.
#[test]
fn a_datatype_in_doubt_of_the_premise_leaves_what_is_proved() {
    let json = format!("{CASES} :born rdfs:range rdf:JSON .");
    let twice = format!(
        "{CASES} :T a rdfs:Datatype ; owl:equivalentClass xsd:integer , xsd:string .
         :born rdfs:range :T ."
    );
    let clash = format!("{INCONSISTENT} :born a owl:DatatypeProperty ; rdfs:range rdf:JSON .");
    let undefined = ":born a owl:DatatypeProperty ; rdfs:range :Undefined .";
    answers(&[
        (&json, ":x a :A .", "entailed", "unknown"),
        (&json, ":x a :E .", "entailed", "unknown"),
        (&json, ":x a :D .", "entailed", "unknown"),
        (&json, ":x a :B .", "unknown", "unknown"),
        (&json, undefined, "unknown", "unknown"),
        (&twice, ":x a :D .", "entailed", "unknown"),
        (&twice, ":x a :B .", "unknown", "unknown"),
        (&clash, ":y a :Q .", "entailed", "inconsistent"),
    ]);
    let dl = preloaded(&json);
    let result = dl
        .store()
        .entails_dl(&turtle(":x a :B ."))
        .expect("entails_dl");
    let named = |why: Option<&str>| why.is_some_and(|w| w.contains("rdf-syntax-ns#JSON"));
    let why = match &result.answer {
        Entailed::Unknown(why) => Some(why.as_str()),
        _ => None,
    };
    assert!(named(why) && named(result.premise.reason()), "{result:?}");
}

/// Spec (OWL 2 Structural Specification §5.7: a literal's form is in its datatype's lexical
/// space): a premise with a literal that denotes nothing isn't known consistent, whether an axiom
/// reaches the literal or not, so nothing is told not to follow from it. What is proved stands,
/// an inconsistency too. A valid literal in its place changes nothing.
#[test]
fn a_literal_of_no_value_in_the_premise_leaves_only_what_is_proved() {
    let label = |form: &str| format!(r#":a rdfs:label "{form}"^^xsd:integer ."#);
    let range = |form: &str| {
        format!(
            r#":born a owl:DatatypeProperty ; rdfs:range xsd:date ,
             [ a rdfs:Datatype ; owl:oneOf ( "{form}"^^xsd:date ) ] ."#
        )
    };
    let stated = ":a a :A . :B a owl:Class .";
    let mut wrong = Vec::new();
    for (data, literal, conclusion, answer, premise) in [
        (
            stated,
            range("2001-02-29"),
            ":a a :B .",
            "unknown",
            "unknown",
        ),
        (
            stated,
            range("2001-02-29"),
            ":a a :A .",
            "entailed",
            "unknown",
        ),
        (
            stated,
            range("2000-02-29"),
            ":a a :B .",
            "not-entailed",
            "consistent",
        ),
        (stated, label("x"), ":a a :B .", "unknown", "unknown"),
        (stated, label("x"), ":a a :A .", "entailed", "unknown"),
        (
            stated,
            label("1"),
            ":a a :B .",
            "not-entailed",
            "consistent",
        ),
        (
            INCONSISTENT,
            label("x"),
            ":y a :Q .",
            "entailed",
            "inconsistent",
        ),
    ] {
        let dl = unchecked(&format!("{data} {literal}"));
        let told = dl
            .store()
            .entails_dl(&turtle(conclusion))
            .expect("entails_dl");
        let named = match &told.answer {
            Entailed::Unknown(why) => why.contains("ill-typed"),
            _ => true,
        };
        if (told.answer.as_str(), told.premise.as_str(), named) != (answer, premise, true) {
            wrong.push(format!("{conclusion} beside {literal}: {told:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A datatype defined twice (§11.2) is the premise's fault in the premise and the conclusion's in
/// the conclusion: one that gives two more definitions is not well-formed itself, whatever the
/// premise breaks, and nothing is told of it. One that repeats the premise's gives none.
#[test]
fn a_conclusion_that_defines_a_datatype_twice_is_not_excused_by_the_premise() {
    let define = |by: &str| format!(":T a rdfs:Datatype ; owl:equivalentClass {by} .");
    let premise = format!("{INCONSISTENT} {}", define("xsd:integer , xsd:string"));
    let twice_more = define("xsd:boolean , xsd:decimal");
    let repeated = define("xsd:integer , xsd:string");
    answers(&[
        (&premise, &twice_more, "unknown", "inconsistent"),
        (&premise, &repeated, "entailed", "inconsistent"),
        (&premise, ":y a :Q .", "entailed", "inconsistent"),
    ]);
}

/// The same where the conclusion gives one definition more, by a range the premise has already:
/// it adds to what the premise breaks, wherever the axioms' order puts its definition. A
/// conclusion that defines nothing breaks none of it.
#[test]
fn a_conclusion_that_defines_a_datatype_once_more_is_not_excused_by_the_premise() {
    let define =
        |name: &str, by: &str| format!("{name} a rdfs:Datatype ; owl:equivalentClass {by} .");
    let premise = format!(
        "{INCONSISTENT} {} {} {}",
        define(":T", "xsd:integer , xsd:string"),
        define(":U", "xsd:boolean , xsd:string"),
        define(":V", "xsd:boolean , xsd:integer")
    );
    answers(&[
        (
            &premise,
            &define(":T", "xsd:boolean , xsd:integer"),
            "unknown",
            "inconsistent",
        ),
        (
            &premise,
            &define(":U", "xsd:integer , xsd:string"),
            "unknown",
            "inconsistent",
        ),
        (
            &premise,
            &define(":V", "xsd:string , xsd:boolean"),
            "unknown",
            "inconsistent",
        ),
        (&premise, ":y a :Q .", "entailed", "inconsistent"),
    ]);
}

/// `owl:topDataProperty` may only be a superproperty (§11.2, Table 5). A conclusion that uses it
/// in a restriction is not well-formed itself, also where the premise states the same one, which
/// the two then share.
#[test]
fn a_misplaced_top_data_property_is_not_excused_by_the_premise() {
    let states = |class: &str| {
        format!(
            "owl:topDataProperty a owl:DatatypeProperty . {class} rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty owl:topDataProperty ;
               owl:someValuesFrom xsd:integer ] ."
        )
    };
    let premise = format!("{INCONSISTENT} {}", states(":P"));
    answers(&[
        (&premise, &states(":N"), "unknown", "inconsistent"),
        (INCONSISTENT, &states(":N"), "unknown", "inconsistent"),
        (INCONSISTENT, ":y a :Q .", "entailed", "inconsistent"),
    ]);
}

/// A name used as two kinds (*OWL 2 Structural Specification* §5.8.1) has no part in these proofs: a
/// stated type, and one that every choice gives, follow whatever the name is.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_name_of_two_kinds_withholds_no_entailment_it_has_no_part_in() {
    let mut wrong = Vec::new();
    for special in [
        r#":r rdfs:domain :E . :x :r "x" . :x :r :y ."#,
        ":E a rdfs:Datatype .",
    ] {
        let dl = unchecked(&format!("{CASES} {special}"));
        for conclusion in [":x a :A .", ":x a :D ."] {
            let told = dl
                .store()
                .entails_dl(&turtle(conclusion))
                .expect("entails_dl");
            if !told.holds() {
                wrong.push(format!("{conclusion} beside {special}: {:?}", told.answer));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// *OWL 2 Direct Semantics* §2.5: an ontology without a model entails every other. The clash here
/// is in axioms that don't name `owl:topDataProperty`, which the premise also misplaces (§11.2), so
/// a conclusion that has nothing to do with it follows.
#[test]
fn a_clash_beside_a_misplaced_top_data_property_entails_everything() {
    let misplaced = "owl:topDataProperty a owl:DatatypeProperty . :P rdfs:subClassOf
         [ a owl:Restriction ; owl:onProperty owl:topDataProperty ;
           owl:someValuesFrom xsd:integer ] .";
    let premise = format!("{INCONSISTENT} {misplaced}");
    let model = format!("{CASES} {misplaced}");
    let declared = format!("{CASES} owl:topDataProperty a owl:DatatypeProperty .");
    answers(&[
        (&premise, ":y a :Q .", "entailed", "inconsistent"),
        // As a superproperty it is where it may be, in the conclusion too.
        (
            &premise,
            ":p a owl:DatatypeProperty ; rdfs:subPropertyOf owl:topDataProperty .",
            "entailed",
            "inconsistent",
        ),
        (&premise, misplaced, "unknown", "inconsistent"),
        // Without a clash the axiom left out may be the one that makes it, or that decides. The
        // premise's own check says so, whatever its admission does: these two hold the boundary.
        (&model, ":x a :D .", "unknown", "unknown"),
        (&model, ":x a :F .", "unknown", "unknown"),
        // Declared alone it leaves no axiom out: what the rest proves follows, and no more is told.
        (&declared, ":x a :D .", "entailed", "unknown"),
        (&declared, ":x a :F .", "unknown", "unknown"),
    ]);
}

/// Structural Specification §§5.6.2 and 11.2: conclusion blanks are fresh
/// individuals and repeats within a document name the same individual. Two
/// named attachments on one conclusion blank fail admission, whereas two
/// one-attachment trees are admissible. Premise-only findings allow a word.
#[test]
fn a_conclusions_blank_node_is_its_own() {
    let properties = ":p a owl:ObjectProperty . :q a owl:ObjectProperty .";
    let one = |label| format!("{properties} _:{label} :p :x . :z :p :y .");
    let collision = one("nresec0xb");
    let control = one("q0");
    let clash = format!("{CLASH_DECLARATIONS} {INCONSISTENT} {properties}");
    let with_collision = format!("{CLASH_DECLARATIONS} {INCONSISTENT} {collision}");
    let premise_only = ":addr a owl:ObjectProperty . :city a owl:ObjectProperty . :p :addr _:a .
         _:a :city :berlin . :A a owl:Class . :i a :A .";
    let cases = [
        (collision.as_str(), "_:b :p :x .", "unknown", false),
        (&control, "_:b :p :x .", "unknown", false),
        (&clash, "_:b :p :x . _:b :q :y .", "unknown", true),
        (&clash, "_:b1 :p :x . _:b2 :q :y .", "entailed", true),
        (&with_collision, "_:b :p :y .", "entailed", true),
        (premise_only, ":i a :A .", "entailed", false),
    ];
    let mut wrong = Vec::new();
    for (data, conclusion, expected, inconsistent) in cases {
        let dl = preloaded(data);
        if let Err(err) = check_encodings(&dl, conclusion, expected, inconsistent) {
            wrong.push(format!("{conclusion} over {data}: {err}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Admission of a conclusion with a shared data-range DAG must return within
/// the watchdog even when the request deadline withholds a decision: not entailed, or
/// unknown for its time limit.
#[test]
fn admitting_a_shared_expression_dag_stays_within_the_deadline() {
    use std::fmt::Write;
    use std::sync::mpsc;
    use std::time::Duration;

    let mut range = String::from(":d a owl:DatatypeProperty ; rdfs:range _:r32 .");
    let mut prev = "xsd:integer".to_owned();
    for i in 1..=32 {
        write!(
            range,
            " _:r{i} a rdfs:Datatype ; owl:intersectionOf ( {prev} _:n{i} ) .
              _:n{i} a rdfs:Datatype ; owl:datatypeComplementOf {prev} ."
        )
        .unwrap();
        prev = format!("_:r{i}");
    }
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let dl = pipeline_with(DlConfig {
            timeout: Some(Duration::from_secs(1)),
            ..DlConfig::default()
        });
        insert(&dl, NAMED).expect("premise");
        let result = dl.store().entails_dl(&turtle(&range)).expect("entails_dl");
        send.send(result).ok();
    });
    let result = receive
        .recv_timeout(Duration::from_secs(20))
        .expect("range DAG answer within the watchdog");
    worker.join().unwrap();
    assert!(
        !matches!(&result.answer, Entailed::Unknown(why) if !why.contains("time") && !why.contains("dl.timeout")),
        "{result:?}"
    );
    // `_:r1` is `xsd:integer` and its complement: no value is in it, nor in any `_:ri`. The
    // premise says nothing of `:d`: with a value of `:d` for `:a`, it holds and the range not.
    assert!(!matches!(result.answer, Entailed::Yes), "{result:?}");
}

/// Structural Specification §3.1: an out-of-position reserved name in the
/// asserted ontology withholds vacuous entailment even if its axiom was
/// filtered out of the premise used by the reasoner.
#[test]
fn a_premise_finding_dropped_by_the_filter_still_blocks() {
    let clash = format!("{CLASH_DECLARATIONS} {INCONSISTENT}");
    let bad = format!("{clash} :p a owl:ObjectProperty . :i :p rdf:type .");
    let dl_bad = preloaded(&bad);
    let result = check_encodings(&dl_bad, ":y a :Q .", "unknown", true).expect("reserved blocks");
    assert!(
        matches!(
            &result.answer,
            Entailed::Unknown(why)
                if why.contains("reserved") && why.contains("22-rdf-syntax-ns#type")
        ),
        "{result:?}"
    );
    assert_eq!(result.premise.as_str(), "inconsistent");
    let dl_ok = unchecked(&clash);
    check_encodings(&dl_ok, ":y a :Q .", "entailed", true).expect("control");
}

/// Structural Specification §11.2 counts axioms as a set, so adding fresh
/// declarations cannot cause a repeated definition to count twice. Direct
/// Semantics tests a conclusion against the premise alone.
#[test]
fn the_joint_union_keeps_premise_and_conclusion_apart() {
    let dl = unchecked(&format!(
        "{CLASH_DECLARATIONS} {INCONSISTENT} <urn:test:y> a owl:Ontology . {DEFINITION}"
    ));
    let duplicate = format!("{USE_DEFINITION} {DEFINITION}");
    let declarations: String = (0..128)
        .map(|i| format!(":fresh{i} a owl:Class . "))
        .collect();
    for conclusion in [format!("{declarations}{duplicate}"), duplicate] {
        let result = check_encodings(&dl, &conclusion, "entailed", true).expect("set union");
        assert_eq!(result.premise.as_str(), "inconsistent");
    }
    let simple = unchecked(":A a owl:Class . :B a owl:Class . :a a :A . :b a :A .");
    check_encodings(&simple, ":A rdfs:subClassOf :B .", "not-entailed", false)
        .expect("premise kept intact");
    assert_eq!(
        entailed(
            ":A a owl:Class . :B a owl:Class . :a a :A . :b a :A .",
            ":A rdfs:subClassOf :B .",
        ),
        Entailed::No,
    );
}

/// Spec (Structural Specification §11.2, Table 5): `owl:topDataProperty` is forbidden
/// outside the superproperty position of `SubDataPropertyOf`, including on a cold store
/// before any write or rematerialisation; a plain class declaration is admissible.
#[test]
fn joint_membership_uses_builtin_names_on_a_cold_store() {
    let bad = turtle("owl:topDataProperty a owl:DatatypeProperty .");
    let store = nrese_store::StoreService::new(nrese_store::StoreConfig::in_memory()).unwrap();
    assert_eq!(store.current_revision(), 0);
    assert_eq!(store.engine_stats().quads, 0);
    let cold = store.entails_dl(&bad).unwrap();
    assert!(
        matches!(&cold.answer, Entailed::Unknown(_)),
        "cold store must reject owl:topDataProperty declaration: {cold:?}"
    );
    assert!(!cold.holds());

    // Warm repeat: system vocabulary is now interned in the store's snapshot.
    let warm = store.entails_dl(&bad).unwrap();
    assert!(
        matches!(&warm.answer, Entailed::Unknown(_)),
        "warm store must reject owl:topDataProperty declaration: {warm:?}"
    );
    assert!(!warm.holds());

    // Positive control on a fresh cold store: a plain class declaration is admitted.
    let fresh = nrese_store::StoreService::new(nrese_store::StoreConfig::in_memory()).unwrap();
    let control = fresh.entails_dl(&turtle(":C a owl:Class .")).unwrap();
    assert_eq!(control.answer, Entailed::Yes, "control: {control:?}");
    assert!(control.holds());
}

/// Spec (Structural Specification §§11.1–11.2): `owl:bottomObjectProperty` is non-simple,
/// so declaring it functional lies outside OWL 2 DL on both cold and warm requests;
/// declaring it an object property is admissible.
#[test]
fn joint_membership_keeps_builtins_on_the_first_empty_store_request() {
    let store = nrese_store::StoreService::new(nrese_store::StoreConfig::in_memory()).unwrap();
    let bad = turtle("owl:bottomObjectProperty a owl:FunctionalProperty .");
    let cold = store.entails_dl(&bad).unwrap();
    let warm = store.entails_dl(&bad).unwrap();
    assert!(
        matches!(&cold.answer, Entailed::Unknown(_)),
        "cold: {cold:?}"
    );
    assert!(
        matches!(&warm.answer, Entailed::Unknown(_)),
        "warm: {warm:?}"
    );
    assert!(!cold.holds());
    assert!(!warm.holds());

    // Positive control on a fresh cold store: object-property declaration is admitted.
    let fresh = nrese_store::StoreService::new(nrese_store::StoreConfig::in_memory()).unwrap();
    let ok = turtle("owl:bottomObjectProperty a owl:ObjectProperty .");
    let cold_ok = fresh.entails_dl(&ok).unwrap();
    let warm_ok = fresh.entails_dl(&ok).unwrap();
    assert_eq!(cold_ok.answer, Entailed::Yes, "cold control: {cold_ok:?}");
    assert_eq!(warm_ok.answer, Entailed::Yes, "warm control: {warm_ok:?}");
    assert!(cold_ok.holds());
    assert!(warm_ok.holds());
}

/// Spec (OWL 2 Structural Specification; RDF 1.2 triple terms): OWL 2 defines no reading
/// for RDF triple terms, so a conclusion carrying a triple term (even wrapping a premise
/// blank label) is answered Unknown before renaming or interning; a string label is admitted.
#[test]
fn a_conclusion_triple_term_cannot_reuse_a_premise_blank() {
    use nrese_rdf::{BlankNode, NamedNode, Term, Triple};

    let dl = preloaded(&format!(
        "{CLASH_DECLARATIONS} {INCONSISTENT} :p a owl:ObjectProperty . _:b :p :x ."
    ));
    let nested = Triple::new(
        BlankNode::new_unchecked("b"),
        NamedNode::new_unchecked("http://example.com/p"),
        NamedNode::new_unchecked("http://example.com/x"),
    );
    let conclusion = [Triple::new(
        NamedNode::new_unchecked("http://example.com/a"),
        NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#label"),
        Term::Triple(Box::new(nested)),
    )];
    let result = dl.store().entails_dl(&conclusion).expect("entails_dl");
    assert!(
        matches!(&result.answer, Entailed::Unknown(why) if why.contains("triple term")),
        "triple term must answer typed Unknown: {result:?}"
    );
    assert!(!result.holds());
    assert_eq!(result.premise.as_str(), "inconsistent");
    let third = dl.store().entails(rules(&dl), &conclusion);
    assert!(
        matches!(&third, Err(StoreError::Undecided(why)) if why.starts_with(DL_PREFIX)),
        "third encoding must be Undecided: {third:?}"
    );

    // Control: an ordinary string label over the same inconsistent premise is admitted.
    let ok = check_encodings(&dl, ":a rdfs:label \"plain\" .", "entailed", true)
        .expect("string label control");
    assert_eq!(ok.premise.as_str(), "inconsistent");
}

/// Spec (Structural Specification §11.2): a conclusion using an anonymous individual in a
/// `hasValue` restriction withholds vacuous entailment over an inconsistent premise, while
/// a named filler or a premise-only anonymous filler is admitted.
#[test]
fn a_conclusions_anonymous_has_value_over_an_inconsistent_premise_is_unknown() {
    let clash = format!("{CLASH_DECLARATIONS} {INCONSISTENT}");
    let dl = unchecked(&clash);
    let anon = ":p a owl:ObjectProperty . :x a [ a owl:Restriction ; owl:onProperty :p ; owl:hasValue _:b ] .";
    let named = ":p a owl:ObjectProperty . :x a [ a owl:Restriction ; owl:onProperty :p ; owl:hasValue :n ] .";

    let blocked = check_encodings(&dl, anon, "unknown", true).expect("anonymous hasValue");
    assert_eq!(blocked.premise.as_str(), "inconsistent");
    let control = check_encodings(&dl, named, "entailed", true).expect("named filler control");
    assert_eq!(control.premise.as_str(), "inconsistent");

    // Premise-only anonymous hasValue over the inconsistent premise still admits a named conclusion.
    let dl_premise_anon = unchecked(&format!(
        "{clash} :p a owl:ObjectProperty . :z a [ a owl:Restriction ; owl:onProperty :p ; owl:hasValue _:p ] ."
    ));
    let allowed = check_encodings(&dl_premise_anon, ":y a :Q .", "entailed", true)
        .expect("premise-only anonymous hasValue control");
    assert_eq!(allowed.premise.as_str(), "inconsistent");
}
