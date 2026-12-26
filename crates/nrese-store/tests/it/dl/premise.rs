//! The premise of theorem PR1 (OWL 2 Profiles §4.3), which the OWL 2 RL rules route rests
//! on: the graph is exactly the RDF mapping of the ontology the reader read. A name read as
//! two kinds against OWL 2 DL's typing constraints (OWL 2 Structural Specification §5.8.1),
//! read by an axiom of one of them, and a structure no axiom uses that the rules may read more
//! of than one structure says, break it: the rules then derive what OWL 2 DL doesn't entail,
//! and an answer drawn from them is never told sound. A valid ontology keeps the route.

use nrese_store::{DlConfig, MutationError, MutationPipeline, RejectKind};

use super::queries::query;
use super::{insert, pipeline, pipeline_with};

/// `data` committed under `owl2-dl` with `config`: the store, how its upper bound got to the
/// commit's revision (`rules` on the RL route), and the commit's consistency verdict.
fn committed_with(config: DlConfig, data: &str) -> (MutationPipeline, &'static str, String) {
    let dl = pipeline_with(config);
    insert(&dl, data).expect("the commit is admitted");
    let route = dl.store().dl_bounds().last;
    let verdict = dl.store().dl().status().expect("a DL status");
    (dl, route, verdict.consistency.verdict.as_str().to_owned())
}

fn committed(data: &str) -> (MutationPipeline, &'static str, String) {
    committed_with(DlConfig::default(), data)
}

/// Asserts that `ASK { pattern }` is answered `true`, which the rules derive and OWL 2 DL
/// doesn't entail, and isn't told sound; its status's reasons.
fn true_never_sound(dl: &MutationPipeline, pattern: &str) -> Vec<String> {
    let (answers, status) = query(dl, &format!("ASK {{ {pattern} }}"));
    assert_eq!(answers, ["true"], "{pattern}: the rules' closure holds it");
    assert!(
        !status.shared.sound,
        "{pattern}: OWL 2 DL doesn't entail it, and it is told sound: {:?}",
        status.reasons()
    );
    status.reasons()
}

/// Asserts that `ASK { pattern }` is answered `answer`, sound and complete.
fn exact(dl: &MutationPipeline, pattern: &str, answer: bool) {
    let (answers, status) = query(dl, &format!("ASK {{ {pattern} }}"));
    assert_eq!(answers, [answer.to_string()], "{pattern}");
    assert!(
        status.shared.sound && status.is_complete(),
        "{pattern}: sound and complete: {:?}",
        status.reasons()
    );
}

/// The witness F2: `:p`'s domain reads it as an object property, its literal as a data
/// property. prp-dom types `:a` by the literal's statement, which OWL 2 DL never reads with
/// the domain (§5.8.1 lets a name be one of the two only). The reading is no model of the
/// source: off the route, not sound, consistency unknown.
#[test]
fn a_property_used_with_literals_and_resources_is_two_kinds() {
    let (dl, route, verdict) =
        committed(":C a owl:Class . :p rdfs:domain :C . :a :p \"x\" . :b :p :c .");
    assert_ne!(route, "rules", "a name of two kinds leaves the rules route");
    assert_eq!(
        verdict, "unknown",
        "no model of the read ontology decides it"
    );
    true_never_sound(&dl, ":a a :C");
}

/// F2's consistency is unknown by its own cause: the engines read the name of two kinds as one
/// name. Nothing of the data was left out, and the reason doesn't say so.
#[test]
fn a_name_of_two_kinds_leaves_the_consistency_unknown_by_its_own_cause() {
    let (dl, _, verdict) =
        committed(":C a owl:Class . :p rdfs:domain :C . :a :p \"x\" . :b :p :c .");
    assert_eq!(verdict, "unknown");
    let status = dl.store().dl().status().expect("a DL status");
    let why = status
        .consistency
        .verdict
        .reason()
        .unwrap_or("none")
        .to_owned();
    assert!(
        why.contains("two kinds") && why.contains("one name") && !why.contains("left out"),
        "{why}"
    );
}

/// The witness (i): `:q` is declared an annotation property and given a characteristic of
/// an object property. prp-fp equates `:a`'s two annotation values, which OWL 2 DL never
/// reads as property values; a statement copied along that equality is no more entailed.
#[test]
fn a_functional_annotation_property_equates_nothing_soundly() {
    let (dl, route, _) = committed(
        ":q a owl:AnnotationProperty , owl:FunctionalProperty . :a :q :x , :y . :x a :C .",
    );
    assert_ne!(route, "rules", "a name of two kinds leaves the rules route");
    true_never_sound(&dl, ":x owl:sameAs :y");
    true_never_sound(&dl, ":y a :C");
}

/// The witness (k): an annotation property in a `hasValue` restriction. cls-hv2 reads the
/// annotation as the restriction's property value; OWL 2 DL doesn't.
#[test]
fn an_annotation_property_in_a_restriction_is_two_kinds() {
    let (dl, route, _) = committed(
        ":q a owl:AnnotationProperty . \
         :C owl:equivalentClass [ a owl:Restriction ; owl:onProperty :q ; owl:hasValue :b ] . \
         :a :q :b .",
    );
    assert_ne!(route, "rules", "a name of two kinds leaves the rules route");
    true_never_sound(&dl, ":a a :C");
}

/// The witness (l): a declared data property given IRIs. No data property assertion has an
/// IRI for its value (Mapping Table 16), so the reader leaves the statements out, named as
/// such; prp-fp still equates the IRIs.
#[test]
fn a_data_property_with_an_iri_value_is_left_out() {
    let (dl, route, _) =
        committed(":d a owl:DatatypeProperty , owl:FunctionalProperty . :a :d :x , :y .");
    assert_ne!(
        route, "rules",
        "a statement left out leaves the rules route"
    );
    let reasons = true_never_sound(&dl, ":x owl:sameAs :y");
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("an IRI where a data value belongs")),
        "the part left out is named: {reasons:?}"
    );
}

/// Case (b): one blank node with two structures' forms (an intersection and an `allValuesFrom`
/// restriction), which no axiom uses. OWL 2 DL reads neither, so `:y a :D` isn't entailed;
/// the rules type `:x` by the intersection (cls-int1) and apply the restriction (cls-avf).
/// The consistency stays decided: an unused structure says nothing.
const TWO_FORMS: &str = ":A a owl:Class . :B a owl:Class . :D a owl:Class . \
     :p a owl:ObjectProperty . \
     _:x owl:intersectionOf ( :A :B ) ; owl:onProperty :p ; owl:allValuesFrom :D . \
     :x a :A , :B . :x :p :y .";

#[test]
fn an_unused_structure_with_two_forms_leaves_the_rules_route() {
    let (dl, route, verdict) = committed(TWO_FORMS);
    assert_ne!(
        route, "rules",
        "an unused structure the rules read leaves the route"
    );
    assert_eq!(verdict, "consistent", "an unused structure says nothing");
    true_never_sound(&dl, ":y a :D");
}

/// Case (b) beside a union (off the route by the profile), where the upper bound proves the
/// data consistent: that proof says nothing of what the rules read beyond the ontology, so
/// a read decided on it (a) and one after a commit the upper bound took as a delta (b) are
/// told unsound. (The rewriting's own read is not covered here.)
#[test]
fn an_unused_structure_is_told_unsound_where_the_upper_bound_proves_consistency() {
    let data = format!("{TWO_FORMS} :E rdfs:subClassOf [ owl:unionOf ( :F :G ) ] .");
    let (dl, route, verdict) = committed(&data);
    let engine = dl
        .store()
        .dl()
        .status()
        .expect("a status")
        .consistency
        .engine;
    assert_eq!(
        (route, verdict.as_str(), engine),
        ("rebuilt", "consistent", "upper-bound"),
        "setup: the upper bound proves the data consistent"
    );
    true_never_sound(&dl, ":y a :D");
    insert(&dl, ":m a :A .").expect("admitted");
    assert_eq!(
        dl.store().dl_bounds().last,
        "delta",
        "setup: a delta commit"
    );
    true_never_sound(&dl, ":y a :D");
}

/// The negative property assertion's three statements without its type: OWL 2 DL reads no
/// axiom from them (an unused structure), while prp-npa1 reads them and clashes with
/// `:a :p :b`. The clash is the rules' alone: the commit is refused as undecided, never as
/// inconsistent.
#[test]
fn an_unused_negative_assertion_clash_is_refused_as_undecided() {
    let dl = pipeline();
    let refused = insert(
        &dl,
        "_:n owl:sourceIndividual :a ; owl:assertionProperty :p ; owl:targetIndividual :b . \
         :a :p :b .",
    );
    match refused {
        Err(MutationError::Rejected(reject)) => {
            assert_eq!(
                reject.kind,
                RejectKind::Undecided(nrese_store::UndecidedCause::ReadsDifferently),
                "{}",
                reject.detail
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Two structures no axiom uses, each of one form, made equal as individuals: OWL 2 DL reads
/// neither, and equates two anonymous individuals; the rules copy the intersection's type
/// to the restriction (eq-rep-o) and apply it (cls-avf). Without the equality they derive
/// nothing.
#[test]
fn unused_structures_equated_as_individuals_leave_the_rules_route() {
    let data = "_:x owl:intersectionOf ( :A :B ) . _:z owl:onProperty :p ; owl:allValuesFrom :D . \
         :x a :A , :B . :x :p :y .";
    let (control, _, _) = committed(data);
    exact(&control, ":y a :D", false);
    let (dl, route, _) = committed(&format!("{data} _:x owl:sameAs _:z ."));
    assert_ne!(
        route, "rules",
        "an unused structure the rules read leaves the route"
    );
    true_never_sound(&dl, ":y a :D");
}

/// Blank nodes that describe a class or an inverse property, in axioms, and are individuals
/// too: under the Direct Semantics an equality of the two individuals says nothing of what
/// their nodes describe. The rules copy a node's description along it (eq-rep-s, eq-rep-o) and
/// derive `ASK`'s answer, which isn't entailed. Unequal, the two are read right.
#[test]
fn descriptions_equated_as_individuals_are_never_told_sound() {
    let classes = ":A a owl:Class . :B a owl:Class . \
         _:u a owl:Class ; owl:intersectionOf ( :A ) ; rdfs:subClassOf _:v . \
         _:v a owl:Class ; owl:intersectionOf ( :B ) . :x a :B .";
    let inverses = ":p a owl:ObjectProperty . :q a owl:ObjectProperty . \
         _:u owl:inverseOf :p ; rdfs:subPropertyOf _:v . _:v owl:inverseOf :q . :x :q :x .";
    for (data, pattern) in [(classes, ":x a :A"), (inverses, ":x :p :x")] {
        let data = format!("{data} :f a owl:ObjectProperty . :x :f _:u , _:v .");
        let (unequal, _, _) = committed(&data);
        exact(&unequal, pattern, false);
        let (equal, route, _) = committed(&format!("{data} :f a owl:FunctionalProperty ."));
        true_never_sound(&equal, pattern);
        assert_ne!(route, "rules", "{pattern}");
    }
}

/// The same where no axiom names the two nodes as individuals: the rules type the members of
/// every enumeration (cls-oo), give both the value `:x` and equate them by the
/// inverse-functional property. Each case's data have a model without the pattern: with the
/// descriptions used by an axiom, with none used, with the enumeration on a node that annotates
/// another statement, with the value from that node's own second form (which leaves the rules
/// alone to answer), and with two lists' first cells for the descriptions.
#[test]
fn descriptions_only_the_rules_equate_are_never_told_sound() {
    let inverses = ":p a owl:ObjectProperty . _:u owl:inverseOf :p . _:v owl:inverseOf :q .";
    let used = "_:u rdfs:subPropertyOf _:v .";
    let members = "a owl:Class ; owl:oneOf ( _:u _:v )";
    let annotates = "a owl:Axiom ; owl:annotatedSource :x ; owl:annotatedProperty :q ; \
                     owl:annotatedTarget :x";
    let value = "owl:onProperty :q ; owl:hasValue :x";
    let all = format!("owl:Thing rdfs:subClassOf [ a owl:Restriction ; {value} ] .");
    let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    let cell =
        |node: &str, first: &str| format!("{node} <{rdf}first> {first} ; <{rdf}rest> <{rdf}nil> .");
    let lists = format!(
        "{} {} [] owl:intersectionOf _:u . :A a owl:Class . :B a owl:Class . :x a :A .",
        cell("_:u", ":A"),
        cell("_:v", ":B")
    );
    let mut wrong = Vec::new();
    for (what, data, pattern) in [
        (
            "used",
            format!("{inverses} {used} [] {members} . {all}"),
            ":x :p :x",
        ),
        (
            "unused",
            format!("{inverses} [] {members} . {all}"),
            ":x :p :x",
        ),
        (
            "annotating",
            format!("{inverses} {used} [] {members} ; {annotates} . {all}"),
            ":x :p :x",
        ),
        (
            "annotating, two forms",
            format!("{inverses} [] {members} ; {annotates} ; {value} ."),
            ":x :p :x",
        ),
        (
            "list cells",
            format!("{lists} [] {members} . {all}"),
            ":x a :B",
        ),
    ] {
        let (dl, _, _) = committed(&format!(
            ":q a owl:ObjectProperty , owl:InverseFunctionalProperty . :x :q :x . {data}"
        ));
        let (answers, status) = query(&dl, &format!("ASK {{ {pattern} }}"));
        if answers != ["true"] || status.shared.sound {
            wrong.push(format!("{what}: {answers:?} {:?}", status.reasons()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The same for the names of two classes, of two properties, and of an undeclared name and a
/// built-in annotation property, an ontology header's property, its `owl:versionIRI`,
/// `rdf:type` or `owl:Thing`, which an enumeration no axiom uses lists: the reader calls
/// neither an individual, the rules equate them. The data have a model without the pattern,
/// and without the enumeration the answer is `false` and complete.
#[test]
fn names_only_the_rules_equate_are_never_told_sound() {
    let all = ":f a owl:ObjectProperty , owl:InverseFunctionalProperty . owl:Thing \
               rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :f ; owl:hasValue :o ] .";
    let mut wrong = Vec::new();
    for (data, names, pattern) in [
        (
            ":A a owl:Class . :B a owl:Class . :x a :B .",
            ":A :B",
            ":x a :A",
        ),
        (
            ":p a owl:ObjectProperty . :q a owl:ObjectProperty . :x :q :y .",
            ":p :q",
            ":x :p :y",
        ),
        (":x rdfs:label \"v\" .", "rdfs:label :p", ":x :p \"v\""),
        (":h a owl:Ontology ; :q \"v\" .", ":q :p", ":h :p \"v\""),
        (
            ":h a owl:Ontology ; owl:versionIRI :v .",
            "owl:versionIRI :p",
            ":h :p :v",
        ),
        (
            ":A a owl:Class . :x a :A .",
            "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type> :p",
            ":x :p :A",
        ),
        (":A a owl:Class . :x a :A .", "owl:Thing :C", ":x a :C"),
    ] {
        exact(&committed(&format!("{data} {all}")).0, pattern, false);
        let listed = format!("{data} {all} [] a owl:Class ; owl:oneOf ( {names} ) .");
        let (answers, status) = query(&committed(&listed).0, &format!("ASK {{ {pattern} }}"));
        if answers != ["true"] || status.shared.sound {
            wrong.push(format!("{names}: {answers:?} {:?}", status.reasons()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The same for what the schema says: of a datatype declared, built in, or used and never
/// declared, and of a built-in annotation property no statement uses, whose typing the rules
/// state themselves.
#[test]
fn schema_statements_only_the_rules_copy_are_never_told_sound() {
    let all = ":f a owl:ObjectProperty , owl:InverseFunctionalProperty . owl:Thing \
               rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :f ; owl:hasValue :o ] .";
    let range = ":d a owl:DatatypeProperty ; rdfs:range";
    let mut wrong = Vec::new();
    for (data, names, pattern) in [
        (":D a rdfs:Datatype .", ":D :E", ":E a rdfs:Datatype"),
        ("", "xsd:integer :E", ":E a rdfs:Datatype"),
        (
            &*format!("{range} xsd:date ."),
            "xsd:date :E",
            ":d rdfs:range :E",
        ),
        (&*format!("{range} :D ."), ":D :E", ":d rdfs:range :E"),
        ("", "rdfs:comment :p", ":p a owl:AnnotationProperty"),
    ] {
        let ask = format!("ASK {{ {pattern} }}");
        let (answers, status) = query(&committed(&format!("{data} {all}")).0, &ask);
        assert_eq!(answers, ["false"], "{names}");
        assert!(status.shared.sound, "{names}: {:?}", status.reasons());
        let listed = format!("{data} {all} [] a owl:Class ; owl:oneOf ( {names} ) .");
        let (answers, status) = query(&committed(&listed).0, &ask);
        if answers != ["true"] || status.shared.sound {
            wrong.push(format!("{names}: {answers:?} {:?}", status.reasons()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The same where the data equate the header's undeclared property themselves, in one commit
/// or in a later one: a property of an annotation is a name, so its equality leaves the rules
/// route.
#[test]
fn an_equated_property_of_the_header_is_never_told_sound() {
    let (header, equality) = (":h a owl:Ontology ; :q \"v\" .", ":q owl:sameAs :p .");
    let (one, route, _) = committed(&format!("{header} {equality}"));
    assert_ne!(route, "rules");
    true_never_sound(&one, ":h :p \"v\"");
    let (two, _, _) = committed(header);
    exact(&two, ":h :p \"v\"", false);
    insert(&two, equality).expect("the commit is admitted");
    true_never_sound(&two, ":h :p \"v\"");
}

/// The same for data ranges: the rules type `:d`'s value by the range of `:e` and clash
/// (dt-not-type), where the data have a model (`:e` empty). The clash is the rules' alone: the
/// commit is refused as undecided, never as inconsistent.
#[test]
fn a_clash_through_data_ranges_equated_as_individuals_is_undecided() {
    let data = ":d a owl:DatatypeProperty ; rdfs:range _:u . \
         :e a owl:DatatypeProperty ; rdfs:range _:v . \
         _:u a rdfs:Datatype ; owl:intersectionOf ( xsd:integer xsd:decimal ) . \
         _:v a rdfs:Datatype ; owl:intersectionOf ( xsd:string xsd:token ) . \
         :f a owl:ObjectProperty . :x :f _:u , _:v ; :d 1 .";
    committed(data);
    match insert(
        &pipeline(),
        &format!("{data} :f a owl:FunctionalProperty ."),
    ) {
        Err(MutationError::Rejected(reject)) => assert_eq!(
            reject.kind,
            RejectKind::Undecided(nrese_store::UndecidedCause::ReadsDifferently),
            "{}",
            reject.detail
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Anonymous individuals beside anonymous descriptions, each node one of the two, as files are
/// written: the ontology stays on the rules route, sound and complete.
#[test]
fn anonymous_individuals_beside_descriptions_keep_the_rules_route() {
    let (dl, route, _) = committed(
        ":f a owl:ObjectProperty , owl:FunctionalProperty . :A a owl:Class . :B a owl:Class . \
         :x :f _:i , _:j . _:i a [ a owl:Class ; owl:intersectionOf ( :A :B ) ] . \
         :C rdfs:subClassOf [ a owl:Class ; owl:intersectionOf ( :A :B ) ] .",
    );
    assert_eq!(route, "rules");
    exact(&dl, "_:j a :A", true);
}

/// An off-route property used as two kinds makes U1 inconclusive. An assertion with a
/// known kind uses the delta, so the exact gate's read supplies the new revision's record.
#[test]
fn a_kept_upper_bound_takes_the_premise_from_the_gates_read() {
    let (dl, _, _) = committed(
        ":C a owl:Class . :p rdfs:domain :C . :b :p :c . :seed :p \"seed\" . \
         :Pet rdfs:subClassOf [ owl:unionOf ( :Dog :Cat ) ] .",
    );
    insert(&dl, ":a a :C .").expect("admitted");
    assert_eq!(
        dl.store().dl_bounds().last,
        "delta",
        "setup: the bound updated by the delta"
    );
    // The record is the gate's, of the commit's revision: without one a read would read the
    // ontology again and tell the same.
    let status = dl.store().dl().status().expect("a DL status");
    assert_eq!(
        status.revision,
        dl.store().current_revision(),
        "the commit's record"
    );
    let recorded = status.left_out.clone().flatten().unwrap_or_default();
    assert!(
        recorded.contains("two kinds"),
        "the record names the pair: {:?}",
        status.left_out
    );
    true_never_sound(&dl, ":seed a :C");
}

/// A gate read of the committed ontology reports a tree with two named attachments
/// even when the upper bound is kept. One attachment satisfies the forest restriction.
#[test]
fn a_kept_upper_bound_reports_anonymous_findings_from_the_gates_read() {
    for (attachments, expected) in [(":y", false), (":y, :z", true)] {
        let (dl, _, _) = committed(&format!(
            ":C a owl:Class . :p rdfs:domain :C . :b :p :c . :seed :p \"seed\" .
                 :Pet rdfs:subClassOf [ owl:unionOf ( :Dog :Cat ) ] .
                 :q a owl:ObjectProperty . :y a owl:NamedIndividual .
                 :z a owl:NamedIndividual . _:b :q {attachments} ."
        ));
        let before = dl.store().current_revision();
        let revision = insert(&dl, ":a a :C .").expect("admitted");
        assert!(revision > before);
        assert_eq!(dl.store().dl_bounds().last, "delta");
        let status = dl.store().dl().status().expect("a DL status");
        assert_eq!(status.revision, revision);
        let recorded = status.left_out.flatten().expect("the gate's report");
        assert!(recorded.contains("two kinds"), "{recorded}");
        let reasons = true_never_sound(&dl, ":seed a :C");
        let anonymous: Vec<_> = reasons
            .iter()
            .filter(|reason| reason.contains("anonymous"))
            .collect();
        if expected {
            assert!(
                anonymous
                    .iter()
                    .any(|reason| reason.contains("anonymous tree has no root")),
                "{attachments}: missing anonymous tree report in {reasons:?}"
            );
        } else {
            assert!(anonymous.is_empty(), "{attachments}: {anonymous:?}");
        }
    }
}

/// The treatment of each kind is a setting (`dl.treatments`): F2's name of two kinds taken
/// off the route instead of fatal is off the route all the same, its answer still isn't told
/// sound, and its consistency stays unknown, as no verdict of engines that read the name as
/// one speaks of the source: neither a model (F2) nor a clash (a cardinality the two kinds'
/// values together break, which the data property's values alone keep); case (b)'s unused
/// structure taken as fatal leaves it unknown.
#[test]
fn the_treatment_of_each_kind_is_a_setting() {
    use nrese_owl::{Strict, Treatments};
    let config = |treatments| DlConfig {
        treatments,
        ..DlConfig::default()
    };
    let off = Treatments {
        two_kinds_by_axiom: Strict::OffRoute,
        ..Treatments::default()
    };
    let (dl, route, verdict) = committed_with(
        config(off),
        ":C a owl:Class . :p rdfs:domain :C . :a :p \"x\" . :b :p :c .",
    );
    assert_eq!((route, verdict.as_str()), ("rebuilt", "unknown"));
    true_never_sound(&dl, ":a a :C");
    let two = "\"2\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger>";
    let (_, route, verdict) = committed_with(
        config(off),
        &format!(
            ":C rdfs:subClassOf [ owl:onProperty :p ; owl:maxCardinality {two} ] . \
             :x a :C ; :p \"u\", \"v\", :v ."
        ),
    );
    assert_eq!((route, verdict.as_str()), ("rebuilt", "unknown"));
    let fatal = Treatments {
        unused_reads_more: Strict::Fatal,
        ..Treatments::default()
    };
    let (dl, route, verdict) = committed_with(config(fatal), TWO_FORMS);
    assert_eq!((route, verdict.as_str()), ("rebuilt", "unknown"));
    true_never_sound(&dl, ":y a :D");
}

/// Neighbours of the reds that keep the route, each read sound and complete: a header
/// statement of an object property (read as an assertion, Mapping Table 10), a one-form
/// restriction no axiom uses, and a property given a literal and an IRI with no axiom on it
/// (a bare two-kinds use: only the rules for equality read it, which OWL 2 DL entails alike).
#[test]
fn valid_neighbours_keep_the_rules_route() {
    let cases = [
        (
            ":p a owl:ObjectProperty ; rdfs:domain :C . :ont a owl:Ontology ; :p :b .",
            ":ont a :C",
            true,
        ),
        (
            ":C rdfs:subClassOf :D . :a a :C . \
             _:r owl:onProperty :p ; owl:someValuesFrom :C .",
            ":a a :D",
            true,
        ),
        (
            ":a :creator \"N\" . :b :creator :n .",
            ":a :creator \"N\"",
            true,
        ),
    ];
    for (data, pattern, answer) in cases {
        let (dl, route, _) = committed(data);
        assert_eq!(route, "rules", "{data}: keeps the rules route");
        exact(&dl, pattern, answer);
    }
}

/// A statement about the ontology's node is an annotation where its property is declared no
/// object or data property (Mapping Table 10, as the W3C cases read it): `:ont :p :b` added
/// beside `:p`'s domain makes `:p` a name of two kinds an axiom reads, which the rules apply
/// (prp-dom types `:ont`). Neither the rules' route nor the upper bound's delta keeps it: on
/// the route and off it (a union), the read isn't told sound.
#[test]
fn a_statement_about_the_ontology_added_later_is_read_as_the_reader_reads_it() {
    for extra in ["", ":Pet rdfs:subClassOf [ owl:unionOf ( :Dog :Cat ) ] ."] {
        let (dl, _, _) = committed(&format!(
            ":ont a owl:Ontology . :p rdfs:domain :C . :a :p :b . {extra}"
        ));
        insert(&dl, ":ont :p :b .").expect("admitted");
        let route = dl.store().dl_bounds().last;
        assert_ne!((extra, route), ("", "rules"), "the rules route left");
        true_never_sound(&dl, ":ont a :C");
    }
}

/// A clash the rules find through a part the reader left out (a data property's IRI values,
/// which prp-fp equates against `owl:differentFrom`) is the rules' alone: the commit is refused
/// as undecided, never as inconsistent.
#[test]
fn a_clash_through_a_part_left_out_is_refused_as_undecided() {
    let refused = insert(
        &pipeline(),
        ":d a owl:DatatypeProperty , owl:FunctionalProperty . :a :d :x , :y . \
         :x owl:differentFrom :y .",
    );
    match refused {
        Err(MutationError::Rejected(reject)) => {
            assert_eq!(
                reject.kind,
                RejectKind::Undecided(nrese_store::UndecidedCause::ReadsDifferently),
                "{}",
                reject.detail
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A header statement's undeclared property is an annotation property there and an object
/// property in an assertion: a bare pair, counted. An equality of the ontology's node copies
/// the header's statement (eq-rep-s), which OWL 2 DL doesn't entail of an annotation: the
/// copy isn't told sound.
#[test]
fn a_copy_of_a_header_annotation_is_never_told_sound() {
    let (dl, _, _) =
        committed(":ont a owl:Ontology . :ont :note :b . :ont owl:sameAs :alias . :a :note :c .");
    true_never_sound(&dl, ":alias :note :b");
}

/// A header statement of a declared object property is an assertion (*Mapping to RDF* Table
/// 10), and the equality of the ontology's node copies it as OWL 2 DL does (SameIndividual):
/// the copy is entailed, and the copy check doesn't mark it.
#[test]
fn a_copy_of_a_declared_property_on_the_header_is_no_annotation_copy() {
    let (dl, _, _) =
        committed(":p a owl:ObjectProperty . :ont a owl:Ontology ; :p :b ; owl:sameAs :alias .");
    let (answers, status) = query(&dl, "ASK { :alias :p :b }");
    assert_eq!(answers, ["true"], "the copy is in the closure");
    let reasons = status.reasons();
    assert!(
        !reasons
            .iter()
            .any(|r| r.contains("copies of annotation statements")),
        "{reasons:?}"
    );
}

/// A read inside a transaction whose pending statement types a node `owl:Ontology` reads
/// `:ont :p :b` as an annotation, which makes `:p` a name of two kinds beside its domain:
/// the committed record ("nothing read otherwise") says nothing of the pending data, and
/// `:ont a :C`, which the closure keeps, isn't told sound.
#[test]
fn a_pending_read_takes_no_clean_record_from_its_base() {
    use nrese_store::StatementOp;
    let (dl, route, _) = committed(":p rdfs:domain :C . :ont :p :b .");
    assert_eq!(route, "rules", "setup: on the rules route");
    let header = StatementOp::Add {
        data: super::versions::ntriples(
            "<http://example.com/ont> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://www.w3.org/2002/07/owl#Ontology> .",
        ),
        contexts: Vec::new(),
    };
    let (text, status) = super::versions::in_transaction(&dl, vec![header], "ASK { :ont a :C }");
    assert!(text.contains("true"), "the closure holds it: {text}");
    let status = status.expect("a status");
    assert!(!status.sound, "told sound: {:?}", status.reasons);
}
