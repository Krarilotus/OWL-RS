//! Datatypes outside the OWL 2 datatype map. The map (OWL 2 Structural Specification §4) has
//! `xsd:dateTime` and `xsd:dateTimeStamp` (§4.7) but not `xsd:date`, `xsd:time`, the `g*` types
//! or the durations, nor any other name of the XML Schema namespace it doesn't list. An ontology
//! using one of these as a datatype isn't OWL 2 DL (§5.2), and nothing here gives its values a
//! meaning. So where its values or lexical forms could decide a clash, the store can't back
//! `consistent`: it isn't told so, and no read over it is told complete, on any route; the RL
//! rules' route is complete only for OWL 2 RL, whose datatypes are the map's (OWL 2 Profiles
//! §4.2.1). A literal that nothing reads can leave the verdict intact. A named datatype used
//! as a range must meet the datatype restriction of OWL 2 Structural Specification §11.2.

use nrese_store::{MutationError, MutationPipeline};

use super::queries::query;
use super::{insert, pipeline};

const DATA: &str = ":born a owl:DatatypeProperty .";
const RL: &str = ":A a owl:Class . :p a owl:ObjectProperty . :a a :A . :a :p :b .";
/// A disjunction the upper bound can't prove consistent by itself.
const UNION: &str = ":A a owl:Class . :B a owl:Class . :C a owl:Class . \
     :A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B owl:disjointWith :C . :a a :A .";
/// Horn, not OWL 2 RL: an existential in a superclass.
const HORN: &str = ":A a owl:Class . :B a owl:Class . :p a owl:ObjectProperty . \
     :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] . \
     :a a :A .";
const TWO_DATES: &str = r#":a :born "2020-01-01"^^xsd:date , "2021-06-30"^^xsd:date ."#;
const MAX_ONE: &str = ":A a owl:Class . :A rdfs:subClassOf [ a owl:Restriction ; \
     owl:onProperty :born ; owl:maxCardinality \"1\"^^xsd:nonNegativeInteger ] . :a a :A .";
/// A class whose members' `:born` has the value 5: OWL 2 RL's rules would type or compare data
/// values for it, so the store leaves their route.
const HAS_VALUE: &str = ":C a owl:Class ; owl:equivalentClass [ a owl:Restriction ; \
     owl:onProperty :born ; owl:hasValue 5 ] .";

/// The route and the verdict the store is told after its last commit, and whether a read of
/// `:born` is told complete; its reason as a `REASON` line.
fn told(dl: &MutationPipeline, name: &str) -> String {
    let status = dl.store().dl().status().expect("a status after a commit");
    let consistency = &status.consistency;
    let reason = consistency.verdict.reason().unwrap_or("none");
    println!("REASON {name}: {reason}");
    let (_, read) = query(dl, "SELECT ?s ?v { ?s :born ?v }");
    let read = if read.is_complete() {
        "complete"
    } else {
        "not complete"
    };
    format!(
        "{} {}; read {read}",
        consistency.engine,
        consistency.verdict.as_str()
    )
}

/// What one commit of `parts` into a fresh store is told; `refused` for a refused commit.
fn told_after(name: &str, parts: &[&str]) -> String {
    let dl = pipeline();
    match insert(&dl, &parts.join(" ")) {
        Ok(_) => told(&dl, name),
        Err(MutationError::Rejected(_)) => "refused".to_owned(),
        Err(other) => panic!("{name}: {other:?}"),
    }
}

/// Each cell's line as a `CASE` line, and every cell whose line isn't one of its own.
fn judge(cells: Vec<(&str, String, &[&str])>) {
    let mut wrong = Vec::new();
    for (name, got, want) in cells {
        println!("CASE {name}: {got}");
        if !want.contains(&got.as_str()) {
            wrong.push(format!("{name}: {got}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "wrong: {wrong:#?}");
}

/// The full check decides (the upper bound proves nothing where data values are tested), and
/// its datatype check has no values for a datatype outside the map, so a model it finds is no
/// answer: `unknown`, and every read says why it isn't complete.
const NOT_TOLD: &[&str] = &["hypertableau unknown; read not complete"];
/// A later commit of assertions only, over a store proved consistent, is checked on the islands
/// it touches alone (docs/design/owl2-dl.md §9), where a key value that can't be read is unread
/// too, never kept apart: `unknown`, and every read says why it isn't complete.
const ISLANDS_NOT_TOLD: &[&str] = &["touched-islands unknown; read not complete"];
const RULES: &[&str] = &["rules consistent; read complete"];
/// The rules' route consistent, where they equate two literals (`prp-fp`): no store holds that
/// `owl:sameAs`, so a later statement of one lacks its copy with the other, and a read of the
/// property's values isn't complete (it::literal_equality_status_tests).
const RULES_EQUATED: &[&str] = &["rules consistent; read not complete"];
/// The rules' route over an ill-typed literal: no clash, but OWL 2 admits no such literal, so
/// the rules prove nothing and no read is complete (it::ill_typed_literal_status_tests).
const RULES_ILL_TYPED: &[&str] = &["rules unknown; read not complete"];
const REFUSED: &[&str] = &["refused"];
const DECIDED: &[&str] = &["hypertableau consistent; read complete"];

#[test]
fn a_datatype_outside_the_map_where_its_values_decide_a_clash_is_not_told_consistent() {
    let range =
        |d: &'static str| -> String { format!(":born a owl:DatatypeProperty ; rdfs:range {d} .") };
    let (date, integer) = (range("xsd:date"), range("xsd:integer"));
    let cells: Vec<(&str, Vec<String>, &[&str])> = vec![
        (
            "an ill-typed date under a date range",
            vec![date.clone(), r#":a :born "not-a-date"^^xsd:date ."#.into()],
            NOT_TOLD,
        ),
        (
            "an integer under a date range",
            vec![date.clone(), ":a :born 5 .".into()],
            NOT_TOLD,
        ),
        (
            "two dates under a functional property",
            vec![
                format!("{DATA} :born a owl:FunctionalProperty ."),
                TWO_DATES.into(),
            ],
            NOT_TOLD,
        ),
        (
            "two dates under a functional property with a date range",
            vec![
                date.clone(),
                ":born a owl:FunctionalProperty .".into(),
                TWO_DATES.into(),
            ],
            NOT_TOLD,
        ),
        (
            "two dates under max 1",
            vec![DATA.into(), MAX_ONE.into(), TWO_DATES.into()],
            NOT_TOLD,
        ),
        (
            "a date under a date range and an integer range",
            vec![
                date.clone(),
                integer.clone(),
                r#":a :born "2020-01-01"^^xsd:date ."#.into(),
            ],
            NOT_TOLD,
        ),
        (
            "an integer under a date range and an integer range",
            vec![date.clone(), integer.clone(), ":a :born 5 .".into()],
            NOT_TOLD,
        ),
        (
            "a date under an integer range",
            vec![
                integer.clone(),
                r#":a :born "2020-01-01"^^xsd:date ."#.into(),
            ],
            NOT_TOLD,
        ),
        (
            "an integer under a gYear range",
            vec![range("xsd:gYear"), ":a :born 5 .".into()],
            NOT_TOLD,
        ),
        (
            "an ill-typed duration under a duration range",
            vec![
                range("xsd:duration"),
                r#":a :born "not-a-duration"^^xsd:duration ."#.into(),
            ],
            NOT_TOLD,
        ),
        (
            "a dateTime under a misspelt xsd:datetime range",
            vec![
                range("xsd:datetime"),
                r#":a :born "2020-01-01T00:00:00Z"^^xsd:dateTime ."#.into(),
            ],
            NOT_TOLD,
        ),
    ];
    judge(
        cells
            .into_iter()
            .map(|(name, parts, want)| {
                let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
                (name, told_after(name, &parts), want)
            })
            .collect(),
    );
}

/// OWL 2 Structural Specification §11.2 requires each datatype to be
/// `rdfs:Literal`, in the OWL 2 datatype map, or defined by exactly one
/// `DatatypeDefinition`. The undefined range leaves consistency unknown and
/// the read incomplete. The two permitted ranges admit their values and give complete reads.
#[test]
fn datatype_ranges_must_be_built_in_or_defined_once() {
    const DATE_TIME: &str = r#":a :born "2020-01-01T00:00:00Z"^^xsd:dateTime ."#;
    const DATE_TIME_RANGE: &str = ":born a owl:DatatypeProperty ; rdfs:range xsd:dateTime .";
    let cells: Vec<(&str, Vec<&str>, &[&str])> = vec![
        ("the RL control", vec![RL], RULES),
        ("a dateTime nothing reads", vec![RL, DATE_TIME], RULES),
        (
            "a dateTime under a dateTime range",
            vec![RL, DATE_TIME_RANGE, DATE_TIME],
            RULES,
        ),
        (
            "an ill-typed dateTime under a dateTime range",
            vec![
                RL,
                DATE_TIME_RANGE,
                r#":a :born "not-a-dateTime"^^xsd:dateTime ."#,
            ],
            REFUSED,
        ),
        (
            "a dateTime beside a disjunction",
            vec![UNION, DATE_TIME],
            DECIDED,
        ),
        (
            "a dateTime under a dateTime range in a Horn ontology",
            vec![HORN, DATE_TIME_RANGE, DATE_TIME],
            DECIDED,
        ),
        // Nothing reads the value, so it decides no clash: the rules' route or the upper
        // bound's proof, consistent either way.
        (
            "a date nothing reads",
            vec![RL, r#":a :born "2020-01-01"^^xsd:date ."#],
            NOTHING_READS,
        ),
        (
            "an undefined datatype under its range",
            vec![
                ":myType a rdfs:Datatype . :born a owl:DatatypeProperty ; rdfs:range :myType .",
                r#":a :born "x"^^:myType ."#,
            ],
            NOT_TOLD,
        ),
    ];
    judge(
        cells
            .into_iter()
            .map(|(name, parts, want)| (name, told_after(name, &parts), want))
            .collect(),
    );
    for (name, data) in [
        (
            "a datatype defined once",
            r#":myType a rdfs:Datatype ; owl:equivalentClass xsd:string .
               :born a owl:DatatypeProperty ; rdfs:range :myType . :a :born "x" ."#,
        ),
        (
            "a datatype in the OWL 2 datatype map",
            ":born a owl:DatatypeProperty ; rdfs:range xsd:integer . :a :born 5 .",
        ),
    ] {
        let got = told_after(name, &[data]);
        assert!(got.ends_with(" consistent; read complete"), "{name}: {got}");
    }
}

/// A commit that adds only a value on a data property the RL route already knows keeps the
/// route without reading the ontology again; a value outside the map must still leave it.
/// One cell per way a literal is held: an inline `xsd:date`, and a literal kept in the
/// dictionary (`xsd:gYear`).
#[test]
fn a_later_value_outside_the_map_takes_the_store_off_the_rules_route() {
    let mut cells = Vec::new();
    for (name, value) in [
        (
            "a later date under an integer range",
            r#":b :born "2020-01-01"^^xsd:date ."#,
        ),
        (
            "a later gYear under an integer range",
            r#":b :born "2020"^^xsd:gYear ."#,
        ),
    ] {
        let dl = pipeline();
        insert(
            &dl,
            ":born a owl:DatatypeProperty ; rdfs:range xsd:integer . :a :born 5 .",
        )
        .expect("an OWL 2 RL store");
        let first = format!("{name}, before");
        cells.push((first.clone(), told(&dl, &first), RULES));
        let got = match insert(&dl, value) {
            Ok(_) => told(&dl, name),
            Err(MutationError::Rejected(_)) => "refused".to_owned(),
            Err(other) => panic!("{name}: {other:?}"),
        };
        cells.push((name.to_owned(), got, NOT_TOLD));
    }
    judge(
        cells
            .iter()
            .map(|(name, got, want)| (name.as_str(), got.clone(), *want))
            .collect(),
    );
}

/// The rules' route, or the upper bound's proof: consistent either way.
const NOTHING_READS: &[&str] = &[
    "rules consistent; read complete",
    "upper-bound consistent; read complete",
];

/// An ill-typed literal of a datatype of the map ("abc" isn't in `xsd:integer`'s lexical
/// space) makes the input not OWL 2 DL (Structural Specification §5.7). OWL 2 RL's rules make
/// it a clash only where a rule types it (dt-not-type, OWL 2 Profiles §4.3, table 8): alone
/// they find no clash, but as OWL 2 admits no such literal, the consistency is told `unknown`
/// and no read is complete; under a range the commit is refused. Where a value is read
/// (`hasValue`), the store leaves the rules' route, and the full check, which has no value for
/// the literal, tells `unknown`.
#[test]
fn an_ill_typed_literal_of_the_maps_datatypes_is_told_as_the_rules_tell_it() {
    const ILL: &str = r#":a :born "abc"^^xsd:integer ."#;
    let range = ":born rdfs:range xsd:integer .";
    let cells: Vec<(&str, Vec<&str>, &[&str])> = vec![
        (
            "an ill-typed integer nothing reads",
            vec![DATA, ILL],
            RULES_ILL_TYPED,
        ),
        (
            "an ill-typed integer under an integer range",
            vec![DATA, range, ILL],
            REFUSED,
        ),
        (
            "an ill-typed integer beside a hasValue",
            vec![DATA, HAS_VALUE, ILL],
            NOT_TOLD,
        ),
    ];
    judge(
        cells
            .into_iter()
            .map(|(name, parts, want)| (name, told_after(name, &parts), want))
            .collect(),
    );
}

/// A literal of a datatype the ontology names itself, outside the standard vocabularies
/// (`"x"^^:T`), isn't OWL 2 DL unless a datatype definition defines `:T` (Structural
/// Specification §11.2): the OWL 2 datatype map doesn't hold it. OWL 2 RL's rules judge only the
/// map's datatypes (OWL 2 Profiles §4.3, table 8), so on their route its literals are kept as
/// written and never compared by value: two of them under a functional property are no clash.
/// Where a value is read (`hasValue`), the store leaves the rules' route, and the full check,
/// which has no value for the literal, tells `unknown`.
#[test]
fn a_literal_of_the_ontologys_own_datatype_is_kept_as_written() {
    const OWN: &str = r#":a :born "x"^^:T ."#;
    let functional = ":born a owl:FunctionalProperty .";
    let equated = [DATA, functional, r#":a :born "x"^^:T , "y"^^:T ."#];
    let cells: Vec<(&str, Vec<&str>, &[&str])> = vec![
        (
            "a literal of the ontology's own datatype",
            vec![DATA, OWN],
            RULES,
        ),
        (
            "two literals of the ontology's own datatype under a functional property",
            equated.to_vec(),
            RULES_EQUATED,
        ),
        (
            "a literal of the ontology's own datatype beside a hasValue",
            vec![DATA, HAS_VALUE, OWN],
            NOT_TOLD,
        ),
    ];
    judge(
        cells
            .into_iter()
            .map(|(name, parts, want)| (name, told_after(name, &parts), want))
            .collect(),
    );
    // The equated cell's read is withheld for the literal equality, not some other reason.
    let dl = pipeline();
    insert(&dl, &equated.join(" ")).expect("the equated cell's commit");
    let (_, read) = query(&dl, "SELECT ?s ?v { ?s :born ?v }");
    assert!(
        (read.reasons().iter()).any(|r| r.contains("an owl:sameAs between literals")),
        "the equated cell's read isn't withheld for the literal equality: {:?}",
        read.reasons()
    );
}

/// The upper bound reads by value the literals its rules compare (a key's, a negative
/// assertion's), so it joins equal values written differently. A literal whose value it can't
/// read (`xsd:date`, outside the map) stands for itself: the same date written two ways (`Z`
/// and `+00:00`, one time zone offset) is two values to it, and a key or a negative assertion
/// over them derives no clash. A consistency proof would then rest on what it didn't read: the
/// store isn't told `consistent`, at the first commit and at a later one; the full check, or for
/// a later commit of assertions the check of the islands it touches, tells `unknown`. The map's
/// `xsd:dateTime` is read: one instant at one offset written two ways is one value (OWL 2
/// Structural Specification §4.7), so the key equates two different individuals and the commit
/// is refused. So are strings, the values keys are mostly on (names, codes): one string, or one
/// tagged string, under a key is refused; two different ones stay proved consistent. Tags that
/// differ only in case are one term already, as the parser puts a tag in lower case (RDF 1.1
/// Concepts §3.3): the key equates the two by the term, not by its value.
#[test]
fn a_value_the_upper_bound_cant_read_proves_no_consistency() {
    const KEY: &str = ":C a owl:Class ; owl:hasKey ( :born ) . :born a owl:DatatypeProperty . \
         :a a owl:NamedIndividual , :C ; owl:differentFrom :b . :b a owl:NamedIndividual , :C .";
    const Z: &str = r#":a :born "2020-01-01Z"^^xsd:date ."#;
    const OFFSET: &str = r#":b :born "2020-01-01+00:00"^^xsd:date ."#;
    const NOT: &str = r#"[] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ;
         owl:assertionProperty :born ; owl:targetValue "2020-01-01+00:00"^^xsd:date ."#;
    const INSTANT: &str = r#":a :born "2020-01-01T00:00:00Z"^^xsd:dateTime .
         :b :born "2020-01-01T00:00:00+00:00"^^xsd:dateTime ."#;
    let mut cells: Vec<(String, String, &[&str])> = vec![
        (
            "the same date written two ways under a key".into(),
            told_after("key", &[KEY, Z, OFFSET]),
            NOT_TOLD,
        ),
        (
            "the same date written two ways in an assertion and a negative one".into(),
            told_after("negative", &[DATA, Z, NOT]),
            NOT_TOLD,
        ),
        (
            "the same dateTime written two ways under a key".into(),
            told_after("instant", &[KEY, INSTANT]),
            REFUSED,
        ),
    ];
    // A key on a data property takes the store off the rules' route, onto the upper bound's.
    const PROVED: &[&str] = &["upper-bound consistent; read complete"];
    for (name, a, b, want) in [
        ("one string under a key", r#""x""#, r#""x""#, REFUSED),
        ("two strings under a key", r#""x""#, r#""y""#, PROVED),
        (
            "one tagged string under a key",
            r#""x"@en"#,
            r#""x"@en"#,
            REFUSED,
        ),
        (
            "one tagged string under a key, its tags differing in case",
            r#""x"@en"#,
            r#""x"@EN"#,
            REFUSED,
        ),
        (
            "two tagged strings under a key",
            r#""x"@en"#,
            r#""y"@en"#,
            PROVED,
        ),
    ] {
        let values = format!(":a :born {a} . :b :born {b} .");
        cells.push((name.into(), told_after(name, &[KEY, &values]), want));
    }
    // A later commit: values the change reads first (the first commit's only value is 5), and
    // a change over a first commit that holds a date already.
    let first_key = format!("{KEY} :c a owl:NamedIndividual ; :born 5 .");
    for (name, first, later, want) in [
        (
            "the same date written two ways under a key, in a later commit",
            first_key.clone(),
            format!("{Z} {OFFSET}"),
            ISLANDS_NOT_TOLD,
        ),
        (
            "the same date written two ways in an assertion and a negative one, in a later commit",
            format!("{DATA} {NOT}"),
            Z.to_owned(),
            NOT_TOLD,
        ),
        (
            "the same dateTime written two ways under a key, in a later commit",
            first_key,
            INSTANT.to_owned(),
            REFUSED,
        ),
    ] {
        let dl = pipeline();
        insert(&dl, &first).expect("the first commit");
        let got = match insert(&dl, &later) {
            Ok(_) => told(&dl, name),
            Err(MutationError::Rejected(_)) => "refused".to_owned(),
            Err(other) => panic!("{name}: {other:?}"),
        };
        cells.push((name.to_owned(), got, want));
    }
    judge(
        cells
            .iter()
            .map(|(name, got, want)| (name.as_str(), got.clone(), *want))
            .collect(),
    );
}

const JSON: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#JSON";

/// `"{"` is no JSON text, so `"{"^^rdf:JSON` has no value (RDF 1.2 Concepts §A.3): the data
/// can't be told consistent, though nothing compares the literal. It is told undecided, for
/// `rdf:JSON`'s values or for an ill-typed literal (or inconsistent, or the commit refused), on
/// one load and on a later commit of the assertion alone, beside an axiom outside OWL 2 RL and
/// without one.
#[test]
fn a_json_literal_outside_its_lexical_space_is_never_told_consistent() {
    use nrese_store::dl::Verdict;
    let last = format!(":a :q \"{{\"^^<{JSON}> .");
    let mut wrong = Vec::new();
    for (name, ontology) in [("beside a union", UNION), ("in OWL 2 RL", RL)] {
        let ontology = format!("{ontology} :q a owl:DatatypeProperty .");
        for commits in [1, 2] {
            let dl = pipeline();
            let committed = match commits {
                1 => insert(&dl, &format!("{ontology} {last}")),
                _ => insert(&dl, &ontology).and_then(|_| insert(&dl, &last)),
            };
            let (found, fine) = match committed {
                Ok(_) => {
                    let checked = dl.store().dl().status().expect("a status").consistency;
                    let fine = match &checked.verdict {
                        Verdict::Unknown(why) => why.contains(JSON) || why.contains("ill-typed"),
                        Verdict::Inconsistent => true,
                        _ => false,
                    };
                    (format!("{} {:?}", checked.engine, checked.verdict), fine)
                }
                Err(MutationError::Rejected(why)) => (format!("refused: {why:?}"), true),
                Err(other) => (format!("{other:?}"), false),
            };
            let line = format!("{name}, {commits} commit(s): {found}");
            eprintln!("\nCELL json {name} {commits} - {line}");
            if !fine {
                wrong.push(line);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The cells of [`json_forms`] whose store is told otherwise than `in_space` asks: for a form in
/// `rdf:JSON`'s lexical space, beside OWL 2 RL axioms that compare no value, the data are told
/// consistent (the DL verdict, where one is recorded, too) and a read of the literal complete;
/// for a form outside it, the literal has no value (RDF 1.2 Concepts §A.3), so nothing is told
/// consistent and no read complete, or the commit is refused. On each route: one load, a later
/// commit of the literal alone, and a fresh snapshot (loaded past the pipeline, then
/// rematerialised, so the first read judges the stored data). Each literal is held as written.
fn json_forms(forms: &[&str], in_space: bool) -> Vec<String> {
    use nrese_store::ConsistencyStatus::Consistent;
    let ontology = format!("{RL} {DATA}");
    let mut wrong = Vec::new();
    for lexical in forms {
        let quoted = lexical.replace('\\', "\\\\").replace('"', "\\\"");
        let last = format!(":a :born \"{quoted}\"^^<{JSON}> .");
        for route in ["one load", "a later commit", "a fresh snapshot"] {
            let dl = pipeline();
            let committed = match route {
                "one load" => insert(&dl, &format!("{ontology} {last}")),
                "a later commit" => insert(&dl, &ontology).and_then(|_| insert(&dl, &last)),
                _ => {
                    let data = format!("{} {ontology} {last}", super::PREFIXES);
                    crate::support::load_past_the_pipeline(dl.store(), &data);
                    let program = dl.reasoner().config().materialised_program().unwrap();
                    dl.store()
                        .rematerialise(program)
                        .expect("the rematerialisation");
                    Ok(0)
                }
            };
            let (found, fine) = match committed {
                Err(MutationError::Rejected(_)) => ("refused".to_owned(), !in_space),
                Err(other) => panic!("{lexical} {route}: {other:?}"),
                Ok(_) => {
                    let (held, read) = query(&dl, "SELECT ?x { :a :born ?x }");
                    assert_eq!(
                        held,
                        [*lexical],
                        "{route}: the literal must be held as written"
                    );
                    let status = dl.store().dl().status().map(|s| s.consistency.verdict);
                    let verdict = status.as_ref().map(|v| v.as_str());
                    let store = dl.store().consistency();
                    let told = (
                        verdict.is_none_or(|v| v == "consistent"),
                        store == Consistent,
                    );
                    let fine = match in_space {
                        true => told == (true, true) && read.is_complete(),
                        false => verdict != Some("consistent") && !told.1 && !read.is_complete(),
                    };
                    let found = format!(
                        "dl {verdict:?}, store {store:?}, read complete {}, reasons {:?}",
                        read.is_complete(),
                        read.reasons()
                    );
                    (found, fine)
                }
            };
            eprintln!("\nCELL json {lexical} {route} - {found}");
            if !fine {
                wrong.push(format!("{lexical} on {route}: {found}"));
            }
        }
    }
    wrong
}

/// `1e400x` breaks off after a number past a double's range, and 200 arrays opened are never
/// closed: neither is a JSON text (RFC 8259 §§2, 6), however far a parser reads before its own
/// limits stop it, so their `rdf:JSON` literals are never told consistent, on any route.
#[test]
fn a_text_that_goes_wrong_past_a_parsers_limits_is_never_told_consistent() {
    let wrong = json_forms(&["1e400x", "[".repeat(200).as_str()], false);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A number past a double's range and arrays nested 200 deep are JSON texts (RFC 8259 §§2, 6),
/// and I-JSON discourages such a number without forbidding it (RFC 7493 §2.2): their literals
/// are in the lexical space and the data are told consistent, on any route.
#[test]
fn a_json_text_however_deep_or_large_its_number_is_told_consistent() {
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let wrong = json_forms(&["1e400", deep.as_str()], true);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// I-JSON forbids a noncharacter in a member name and in a string inside an array or an object
/// member (RFC 7493 §2.1), and a JSON text may be a string alone (§4.1), which that leaves out:
/// `"\uFDD0"` is in the lexical space, `["\uFDD0"]` and `{"\uFDD0":0}` are not.
#[test]
fn a_noncharacter_is_out_only_inside_an_array_or_an_object() {
    let mut wrong = json_forms(&[r#""\uFDD0""#], true);
    wrong.extend(json_forms(&[r#"["\uFDD0"]"#, r#"{"\uFDD0":0}"#], false));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// I-JSON's other rules hold at any depth: no object repeats a member name once its escapes are
/// read (RFC 7493 §2.3), no string nested deeper holds a noncharacter (§2.1), and no escape
/// stands for a lone surrogate, which is no Unicode text (§2.1), at the root either. One name in
/// two objects and an escaped surrogate pair are in.
#[test]
fn i_json_keeps_out_repeated_names_nested_noncharacters_and_lone_surrogates() {
    let out = [
        r#"{"a":1,"\u0061":2}"#,
        r#"{"b":[{"a":"\uFDD0"}]}"#,
        r#""\uD800""#,
        r#"["\uDC00"]"#,
    ];
    let mut wrong = json_forms(&out, false);
    wrong.extend(json_forms(
        &[r#"{"a":{"a":1},"b":[{"a":"\uD83D\uDE00"}]}"#],
        true,
    ));
    assert!(wrong.is_empty(), "{wrong:#?}");
}
