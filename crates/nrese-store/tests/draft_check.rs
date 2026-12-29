//! Draft checks: isolated SHACL, query and reasoning answers over pinned N-Triples, with
//! the semantics of a data-modelling application's offline checks.

use nrese_store::{
    CancellationToken, DraftInputs, DraftLimits, DraftOperation, DraftOutcome, DraftStatus,
    run_draft_check,
};

const RDF_TYPE: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>";
const SUBCLASS: &str = "<http://www.w3.org/2000/01/rdf-schema#subClassOf>";
const SH: &str = "http://www.w3.org/ns/shacl#";

const LIMITS: DraftLimits = DraftLimits {
    max_seconds: 30.0,
    max_results: 10,
    max_triples: 1_000,
    pattern_limits: nrese_sparql::value::PatternLimits::DEFAULT,
};

fn ex(name: &str) -> String {
    format!("<https://example.test/{name}>")
}

fn sh(name: &str) -> String {
    format!("<{SH}{name}>")
}

/// A node shape on `class` whose property `name` needs at least one value.
fn name_required(class: &str) -> String {
    format!(
        "{shape} {RDF_TYPE} {node_shape} .\n\
         {shape} {target} {class} .\n\
         {shape} {property} _:p .\n\
         _:p {path} {name} .\n\
         _:p {min} \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
        shape = ex("PersonShape"),
        node_shape = sh("NodeShape"),
        target = sh("targetClass"),
        class = ex(class),
        property = sh("property"),
        path = sh("path"),
        name = ex("name"),
        min = sh("minCount"),
    )
}

fn check(operation: DraftOperation, inputs: DraftInputs) -> DraftOutcome {
    run_draft_check(operation, &inputs, &LIMITS, &CancellationToken::new(), None)
}

fn shacl(data: &str, schema: &str, shapes: &str) -> DraftOutcome {
    check(
        DraftOperation::Shacl,
        DraftInputs {
            data: Some(data.to_owned()),
            schema: Some(schema.to_owned()),
            shapes: Some(shapes.to_owned()),
            query: None,
        },
    )
}

fn query(data: &str, text: &str) -> DraftOutcome {
    check(
        DraftOperation::Query,
        DraftInputs {
            data: Some(data.to_owned()),
            query: Some(text.to_owned()),
            ..DraftInputs::default()
        },
    )
}

#[test]
fn a_conforming_shacl_check_is_complete_applicable_and_meta_validated() {
    let data = format!(
        "{a} {RDF_TYPE} {person} .\n{a} {name} \"Alice\" .\n",
        a = ex("alice"),
        person = ex("Person"),
        name = ex("name"),
    );
    let outcome = shacl(&data, "", &name_required("Person"));
    assert_eq!(
        outcome.terminal_status,
        DraftStatus::Completed,
        "{outcome:?}"
    );
    assert!(outcome.complete);
    assert_eq!(outcome.shacl_conforms, Some(true));
    assert_eq!(outcome.shacl_applicable, Some(true));
    assert_eq!(outcome.shacl_meta_validated, Some(true));
}

#[test]
fn a_violation_does_not_conform() {
    let data = format!("{} {RDF_TYPE} {} .\n", ex("alice"), ex("Person"));
    let outcome = shacl(&data, "", &name_required("Person"));
    assert_eq!(outcome.terminal_status, DraftStatus::Completed);
    assert_eq!(outcome.shacl_conforms, Some(false));
}

#[test]
fn a_shape_that_selects_nothing_is_not_applicable() {
    let data = format!("{} {RDF_TYPE} {} .\n", ex("rome"), ex("Place"));
    let outcome = shacl(&data, "", &name_required("Person"));
    assert_eq!(outcome.shacl_conforms, Some(true));
    assert_eq!(outcome.shacl_applicable, Some(false));
}

#[test]
fn schema_subclass_links_make_subclass_instances_focus_nodes() {
    let data = format!("{} {RDF_TYPE} {} .\n", ex("bob"), ex("Student"));
    let schema = format!("{} {SUBCLASS} {} .\n", ex("Student"), ex("Person"));
    let outcome = shacl(&data, &schema, &name_required("Person"));
    assert_eq!(outcome.shacl_applicable, Some(true));
    assert_eq!(outcome.shacl_conforms, Some(false));
}

#[test]
fn shacl_beyond_core_is_unsupported_not_evaluated() {
    let shapes = format!(
        "{}{} {} _:s .\n_:s {} \"ASK {{}}\" .\n",
        name_required("Person"),
        ex("PersonShape"),
        sh("sparql"),
        sh("ask"),
    );
    let outcome = shacl("", "", &shapes);
    assert_eq!(outcome.terminal_status, DraftStatus::Unsupported);
    assert!(!outcome.complete);
    assert!(
        outcome
            .unsupported
            .iter()
            .any(|item| item.contains("sh:sparql"))
    );
}

#[test]
fn an_ill_formed_shapes_graph_fails() {
    let shapes = format!(
        "{} {RDF_TYPE} {} .\n{} {} \"not a count\" .\n",
        ex("S"),
        sh("NodeShape"),
        ex("S"),
        sh("minCount"),
    );
    let outcome = shacl("", "", &shapes);
    assert_eq!(outcome.terminal_status, DraftStatus::Failed, "{outcome:?}");
    assert_eq!(outcome.shacl_conforms, None);
}

#[test]
fn ask_and_select_answer_with_protocol_terms() {
    let data = format!(
        "{a} {name} \"Alice\"@en .\n{a} {born} \"1452\"^^<http://www.w3.org/2001/XMLSchema#gYear> .\n",
        a = ex("alice"),
        name = ex("name"),
        born = ex("born"),
    );
    let ask = query(&data, &format!("ASK {{ {} ?p ?o }}", ex("alice")));
    assert_eq!(ask.observed_ask, Some(true));
    assert_eq!(ask.observed_rows, None);
    let select = query(
        &data,
        &format!("SELECT ?s ?o WHERE {{ ?s {} ?o }}", ex("name")),
    );
    let rows = select.observed_rows.expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["s"].kind, "uri");
    assert_eq!(rows[0]["o"].language.as_deref(), Some("en"));
    let typed = query(
        &data,
        &format!("SELECT ?y WHERE {{ ?s {} ?y }}", ex("born")),
    );
    let year = &typed.observed_rows.expect("rows")[0]["y"];
    assert_eq!(
        year.datatype.as_deref(),
        Some("http://www.w3.org/2001/XMLSchema#gYear")
    );
}

#[test]
fn more_rows_than_the_limit_fail_instead_of_truncating() {
    let data: String = (0..11)
        .map(|index| format!("{} {} \"{index}\" .\n", ex(&format!("n{index}")), ex("p")))
        .collect();
    let outcome = query(&data, "SELECT ?s WHERE { ?s ?p ?o }");
    assert_eq!(outcome.terminal_status, DraftStatus::Failed);
    assert!(outcome.observed_rows.is_none());
}

#[test]
fn graph_queries_are_unsupported() {
    let outcome = query("", "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }");
    assert_eq!(outcome.terminal_status, DraftStatus::Unsupported);
}

#[test]
fn inputs_beyond_the_triple_limit_or_not_n_triples_fail() {
    let limits = DraftLimits {
        max_triples: 1,
        ..LIMITS
    };
    let data = format!(
        "{} {} \"1\" .\n{} {} \"2\" .\n",
        ex("a"),
        ex("p"),
        ex("b"),
        ex("p")
    );
    let outcome = run_draft_check(
        DraftOperation::Query,
        &DraftInputs {
            data: Some(data),
            query: Some("ASK {}".to_owned()),
            ..DraftInputs::default()
        },
        &limits,
        &CancellationToken::new(),
        None,
    );
    assert_eq!(outcome.terminal_status, DraftStatus::Failed);
    assert!(outcome.detail.contains("max_triples"));
    let broken = query("this is not N-Triples", "ASK {}");
    assert_eq!(broken.terminal_status, DraftStatus::Failed);
}

#[test]
fn reasoning_reports_consistency_and_unsatisfiable_classes() {
    let disjoint = "<http://www.w3.org/2002/07/owl#disjointWith>";
    let class = "<http://www.w3.org/2002/07/owl#Class>";
    let schema = format!(
        "{a} {RDF_TYPE} {class} .\n{b} {RDF_TYPE} {class} .\n{c} {RDF_TYPE} {class} .\n\
         {a} {disjoint} {b} .\n{c} {SUBCLASS} {a} .\n{c} {SUBCLASS} {b} .\n",
        a = ex("A"),
        b = ex("B"),
        c = ex("C"),
    );
    let consistent = check(
        DraftOperation::Reasoning,
        DraftInputs {
            data: Some(format!("{} {RDF_TYPE} {} .\n", ex("x"), ex("A"))),
            schema: Some(schema.clone()),
            ..DraftInputs::default()
        },
    );
    assert_eq!(
        consistent.terminal_status,
        DraftStatus::Completed,
        "{consistent:?}"
    );
    assert_eq!(consistent.logical_consistent, Some(true));
    assert!(
        consistent
            .unsatisfiable_classes
            .contains(&"https://example.test/C".to_owned()),
        "{consistent:?}"
    );
    let clash = check(
        DraftOperation::Reasoning,
        DraftInputs {
            data: Some(format!(
                "{x} {RDF_TYPE} {a} .\n{x} {RDF_TYPE} {b} .\n",
                x = ex("x"),
                a = ex("A"),
                b = ex("B"),
            )),
            schema: Some(schema),
            ..DraftInputs::default()
        },
    );
    assert_eq!(clash.logical_consistent, Some(false), "{clash:?}");
}

/// The domain is read of an object property and the restriction of a data property: one name, two
/// kinds (*OWL 2 Structural Specification* §5.8.1), which the engines read as one. A class they
/// find empty over it may have instances, so a draft lists none and says why. Declared a data
/// property, the same name empties the class, which is listed.
#[test]
fn a_draft_lists_no_class_found_empty_over_a_name_of_two_kinds() {
    let owl = |name: &str| format!("<http://www.w3.org/2002/07/owl#{name}>");
    let schema = format!(
        "{p} <http://www.w3.org/2000/01/rdf-schema#domain> {nothing} .\n\
         {a} {SUBCLASS} _:r .\n_:r {RDF_TYPE} {restriction} .\n_:r {on} {p} .\n\
         _:r {some} <http://www.w3.org/2001/XMLSchema#integer> .\n",
        p = ex("p"),
        a = ex("A"),
        nothing = owl("Nothing"),
        restriction = owl("Restriction"),
        on = owl("onProperty"),
        some = owl("someValuesFrom"),
    );
    let reasoned = |schema: String| {
        let inputs = DraftInputs {
            schema: Some(schema),
            ..DraftInputs::default()
        };
        check(DraftOperation::Reasoning, inputs)
    };
    let joined = reasoned(schema.clone());
    assert_eq!(joined.terminal_status, DraftStatus::Completed, "{joined:?}");
    assert!(joined.unsatisfiable_classes.is_empty(), "{joined:?}");
    assert!(!joined.complete, "{joined:?}");
    let named = |why: &String| why.contains("two kinds") && why.contains("example.test/p");
    assert!(joined.unsupported.iter().any(named), "{joined:?}");
    let declared = format!(
        "{schema}{} {RDF_TYPE} {} .\n",
        ex("p"),
        owl("DatatypeProperty")
    );
    let declared = reasoned(declared);
    let empty = ["https://example.test/A".to_owned()];
    assert_eq!(declared.unsatisfiable_classes, empty, "{declared:?}");
}

/// A class that is empty without a name used as two kinds (*OWL 2 Structural Specification* §5.8.1)
/// has no instance whatever that name is, so a draft lists it.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_draft_lists_a_class_that_is_empty_without_a_name_of_two_kinds() {
    let owl = |name: &str| format!("<http://www.w3.org/2002/07/owl#{name}>");
    let datatype = "<http://www.w3.org/2000/01/rdf-schema#Datatype>";
    let schema = format!(
        "{a} {disjoint} {b} .\n{c} {SUBCLASS} {a} .\n{c} {SUBCLASS} {b} .\n\
         {n} {RDF_TYPE} {class} .\n{n} {RDF_TYPE} {datatype} .\n{n} {SUBCLASS} {a} .\n",
        a = ex("A"),
        b = ex("B"),
        c = ex("C"),
        n = ex("N"),
        class = owl("Class"),
        disjoint = owl("disjointWith"),
    );
    let inputs = DraftInputs {
        schema: Some(schema),
        ..DraftInputs::default()
    };
    let told = check(DraftOperation::Reasoning, inputs);
    let empty = "https://example.test/C".to_owned();
    assert!(told.unsatisfiable_classes.contains(&empty), "{told:?}");
}

/// A class whose members need a value outside every datatype of the OWL 2 map can have some: the
/// data domain may hold more than the map's values (*OWL 2 Direct Semantics* §2.2).
#[test]
fn a_draft_lists_no_class_empty_for_want_of_a_value_outside_the_map() {
    let owl = |name: &str| format!("<http://www.w3.org/2002/07/owl#{name}>");
    let xsd = |name: &str| format!("<http://www.w3.org/2001/XMLSchema#{name}>");
    let rdf = |name: &str| format!("<http://www.w3.org/1999/02/22-rdf-syntax-ns#{name}>");
    let datatype = "<http://www.w3.org/2000/01/rdf-schema#Datatype>";
    let (k, d) = (ex("K"), ex("d"));
    let mut schema = format!(
        "{d} {RDF_TYPE} {} .\n{k} {RDF_TYPE} {} .\n{k} {SUBCLASS} _:r .\n\
         _:r {RDF_TYPE} {} .\n_:r {} {d} .\n_:r {} _:n .\n\
         _:n {RDF_TYPE} {datatype} .\n_:n {} _:u .\n_:u {RDF_TYPE} {datatype} .\n\
         _:u {} _:l0 .\n",
        owl("DatatypeProperty"),
        owl("Class"),
        owl("Restriction"),
        owl("onProperty"),
        owl("someValuesFrom"),
        owl("datatypeComplementOf"),
        owl("unionOf"),
    );
    let of_the_map = [
        owl("real"),
        rdf("PlainLiteral"),
        rdf("XMLLiteral"),
        xsd("float"),
        xsd("double"),
        xsd("boolean"),
        xsd("hexBinary"),
        xsd("base64Binary"),
        xsd("anyURI"),
        xsd("dateTime"),
    ];
    for (i, datatype) in of_the_map.iter().enumerate() {
        let rest = match i + 1 == of_the_map.len() {
            true => rdf("nil"),
            false => format!("_:l{}", i + 1),
        };
        schema.push_str(&format!(
            "_:l{i} {} {datatype} .\n_:l{i} {} {rest} .\n",
            rdf("first"),
            rdf("rest")
        ));
    }
    let inputs = DraftInputs {
        schema: Some(schema),
        ..DraftInputs::default()
    };
    let report = check(DraftOperation::Reasoning, inputs);
    assert_eq!(report.terminal_status, DraftStatus::Completed, "{report:?}");
    assert!(report.unsatisfiable_classes.is_empty(), "{report:?}");
}

#[test]
fn a_cancelled_check_times_out() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let outcome = run_draft_check(
        DraftOperation::Query,
        &DraftInputs {
            data: Some(format!("{} {} \"1\" .\n", ex("a"), ex("p"))),
            query: Some("SELECT * WHERE { ?s ?p ?o }".to_owned()),
            ..DraftInputs::default()
        },
        &LIMITS,
        &cancellation,
        None,
    );
    assert_eq!(outcome.terminal_status, DraftStatus::Timeout, "{outcome:?}");
}

/// Qualified number restrictions met exactly: every `A` has at least `n` R-successors in
/// `B = B1 ⊔ B2` (disjoint), at most `n/2` in each; `individuals` instances of `A`. Consistent,
/// and a classification that takes the tableau's work, while the OWL 2 RL rules find little.
fn exact_numbers(n: u32, individuals: u32) -> String {
    let owl = |name: &str| format!("<http://www.w3.org/2002/07/owl#{name}>");
    let count = |k: u32| format!("\"{k}\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger>");
    let (r, a, b, b1, b2) = (ex("R"), ex("A"), ex("B"), ex("B1"), ex("B2"));
    let mut text = format!(
        "{r} {RDF_TYPE} {property} .\n\
         _:least {RDF_TYPE} {restriction} .\n_:least {on} {r} .\n\
         _:least {min} {n_} .\n_:least {class} {b} .\n{a} {SUBCLASS} _:least .\n\
         {b} {union} _:u0 .\n_:u0 {first} {b1} .\n_:u0 {rest} _:u1 .\n\
         _:u1 {first} {b2} .\n_:u1 {rest} {nil} .\n{b1} {disjoint} {b2} .\n",
        property = owl("ObjectProperty"),
        restriction = owl("Restriction"),
        on = owl("onProperty"),
        min = owl("minQualifiedCardinality"),
        n_ = count(n),
        class = owl("onClass"),
        union = owl("unionOf"),
        first = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#first>",
        rest = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#rest>",
        nil = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#nil>",
        disjoint = owl("disjointWith"),
    );
    for (id, member) in [("most1", &b1), ("most2", &b2)] {
        text.push_str(&format!(
            "_:{id} {RDF_TYPE} {restriction} .\n_:{id} {on} {r} .\n_:{id} {max} {half} .\n\
             _:{id} {class} {member} .\n{a} {SUBCLASS} _:{id} .\n",
            restriction = owl("Restriction"),
            on = owl("onProperty"),
            max = owl("maxQualifiedCardinality"),
            half = count(n / 2),
            class = owl("onClass"),
        ));
    }
    for i in 0..individuals {
        text.push_str(&format!("{} {RDF_TYPE} {a} .\n", ex(&format!("x{i}"))));
    }
    text
}

/// Spec (a draft check answers within its request's `max_seconds`; a check past it is a
/// timeout): a reasoning check whose limit has passed by the time it classifies gives its
/// classification that limit, so the classification stops at it and says why, and the check
/// answers Timeout, not a completed answer.
#[test]
fn a_reasoning_check_classifies_within_its_requests_time() {
    let disjoint = "<http://www.w3.org/2002/07/owl#disjointWith>";
    let schema = format!(
        "{a} {disjoint} {b} .\n{c} {SUBCLASS} {a} .\n{c} {SUBCLASS} {b} .\n",
        a = ex("A"),
        b = ex("B"),
        c = ex("C"),
    );
    let outcome = run_draft_check(
        DraftOperation::Reasoning,
        &DraftInputs {
            data: Some(format!("{} {RDF_TYPE} {} .\n", ex("x"), ex("A"))),
            schema: Some(schema),
            ..DraftInputs::default()
        },
        &DraftLimits {
            max_seconds: 1e-9,
            ..LIMITS
        },
        &CancellationToken::new(),
        None,
    );
    assert_eq!(outcome.terminal_status, DraftStatus::Timeout, "{outcome:?}");
    assert!(
        outcome
            .unsupported
            .iter()
            .any(|why| why.starts_with("owl2-dl classification: ")),
        "the classification's own reason for stopping: {outcome:?}"
    );
}

/// Spec (a draft check's work stops when its request is cancelled, as a query's and a SHACL
/// validation's do): a reasoning check cancelled while it classifies an ontology whose
/// classification takes the tableau's work answers Timeout soon after, not when the
/// classification would have ended, with the classification's reason for stopping.
///
/// A check cancelled in the rule pass before it answers Timeout without that reason, and
/// nothing outside tells when the classification has begun. On a busy machine it may not have
/// by the first delay: then a new check is cancelled after twice the time, within 10 s in all.
#[test]
fn a_reasoning_check_cancelled_while_it_classifies_stops() {
    use std::time::{Duration, Instant};
    let allowed = Duration::from_secs(10);
    let inputs = DraftInputs {
        data: Some(exact_numbers(40, 200)),
        ..DraftInputs::default()
    };
    let limits = DraftLimits {
        max_seconds: 3600.0,
        ..LIMITS
    };
    let started = Instant::now();
    let mut delay = Duration::from_millis(300);
    loop {
        let cancellation = CancellationToken::new();
        let (sent, outcome) = std::sync::mpsc::channel();
        let (token, inputs) = (cancellation.clone(), inputs.clone());
        std::thread::spawn(move || {
            let outcome =
                run_draft_check(DraftOperation::Reasoning, &inputs, &limits, &token, None);
            let _ = sent.send(outcome);
        });
        std::thread::sleep(delay);
        cancellation.cancel();
        let outcome = outcome
            .recv_timeout(allowed)
            .expect("the check ends within 10 s of its cancellation");
        assert_eq!(outcome.terminal_status, DraftStatus::Timeout, "{outcome:?}");
        if outcome
            .unsupported
            .iter()
            .any(|why| why.starts_with("owl2-dl classification: "))
        {
            return;
        }
        delay *= 2;
        assert!(
            started.elapsed() + delay < allowed,
            "no check cancelled within 10 s gave the classification's own reason for stopping: \
             {outcome:?}"
        );
    }
}

#[test]
fn pinned_input_hashes_must_match_their_inputs() {
    use nrese_store::input_hash_mismatch;
    use sha2::{Digest, Sha256};
    let inputs = DraftInputs {
        data: Some("data".to_owned()),
        query: Some("ASK {}".to_owned()),
        ..DraftInputs::default()
    };
    let hash = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
    let mut hashes = std::collections::BTreeMap::from([
        ("@active_data".to_owned(), hash("data")),
        ("@query".to_owned(), hash("ASK {}")),
        ("validation".to_owned(), "echoed, not checked".to_owned()),
    ]);
    assert_eq!(input_hash_mismatch(&inputs, &hashes), None);
    hashes.insert("@active_data".to_owned(), hash("other"));
    assert!(
        input_hash_mismatch(&inputs, &hashes)
            .is_some_and(|problem| problem.contains("@active_data"))
    );
    hashes.insert("@active_data".to_owned(), hash("data"));
    hashes.insert("@active_shapes".to_owned(), hash("shapes"));
    assert!(
        input_hash_mismatch(&inputs, &hashes).is_some_and(|problem| problem.contains("missing"))
    );
}

/// Spec (OWL 2 Structural Specification §5.7): a draft with an integer `"abc"` is not told to be
/// consistent, nor its check to be complete, also where a range names it and no value is compared
/// with it. With a number it is, and with `"abc"` in a label, which has no meaning.
#[test]
fn a_draft_with_a_literal_of_no_value_is_not_told_consistent() {
    let integer = |text: &str| format!("\"{text}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    let (rdf, rdfs, owl) = (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
        "http://www.w3.org/2000/01/rdf-schema#",
        "http://www.w3.org/2002/07/owl#",
    );
    let (a, born) = (ex("a"), ex("born"));
    let has = |property: &str, text: &str| format!("{a} {property} {} .\n", integer(text));
    let range = |text: &str| {
        format!(
            "{born} <{rdfs}range> _:r .\n_:r {RDF_TYPE} <{rdfs}Datatype> .\n\
             _:r <{owl}oneOf> _:l .\n_:l <{rdf}first> {} .\n_:l <{rdf}rest> <{rdf}nil> .\n",
            integer(text)
        )
    };
    let told = |stated: String| {
        let class = ex("A");
        let data = format!(
            "{a} {RDF_TYPE} {class} .\n{born} {RDF_TYPE} <{owl}DatatypeProperty> .\n{stated}"
        );
        let inputs = DraftInputs {
            data: Some(data),
            ..DraftInputs::default()
        };
        check(DraftOperation::Reasoning, inputs)
    };
    let label = format!("<{rdfs}label>");
    let mut wrong = Vec::new();
    for (stated, due) in [
        (has(&born, "29"), (Some(true), true)),
        (has(&label, "abc"), (Some(true), true)),
        (range("29"), (Some(true), true)),
        (has(&born, "abc"), (None, false)),
        (range("abc"), (None, false)),
    ] {
        let outcome = told(stated.clone());
        if (outcome.logical_consistent, outcome.complete) != due {
            wrong.push(format!("{stated}due {due:?}: {outcome:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
