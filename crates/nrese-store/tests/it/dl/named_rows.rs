//! Which variables of a read stand for a name (docs/spec/reasoning-semantics.md, "For
//! queries"): one without whose value a row would go, or what it returns would have none. Any
//! other may stand for an individual the ontology only says there is. So what the upper bound
//! makes up is never counted or named, and takes no `complete` from a read whose variables are
//! names; a read that such an individual may answer is `complete` only with that answer.

use super::{PREFIXES, insert, pipeline, run_dl};

/// `:a` has some `:p` that is a `:D`, which no name is known to be; `:e` has the named `:d`.
const WITNESS: &str = ":p a owl:ObjectProperty . :q a owl:ObjectProperty .
    :A a owl:Class . :D a owl:Class . :a a :A . :d a :D . :e a owl:NamedIndividual ; :p :d .
    :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :D ] .";

/// The rows of `query`, each as its values in the projection's order (local names, `-` where
/// unbound), sorted; whether they are told complete; and the unresolved candidates shown.
fn read(data: &str, query: &str) -> (Vec<String>, bool, Vec<String>) {
    let dl = pipeline();
    insert(&dl, data).expect("a model");
    read_of(&dl, query)
}

/// [`read`] of a store that has its data.
fn read_of(dl: &nrese_store::MutationPipeline, query: &str) -> (Vec<String>, bool, Vec<String>) {
    let request = nrese_store::SparqlQueryRequest::all(format!("{PREFIXES}{query}"));
    let prepared = dl.store().prepare_query(&request).expect("prepared");
    let mut out = Vec::new();
    let status = run_dl(dl.store(), &prepared, &mut out)
        .expect("answered")
        .expect("a status under owl2-dl");
    let json: serde_json::Value = serde_json::from_slice(&out).expect("json results");
    if let Some(holds) = json["boolean"].as_bool() {
        return (
            vec![holds.to_string()],
            status.is_complete(),
            status.unresolved,
        );
    }
    let names = json["head"]["vars"].as_array().expect("variables");
    let mut rows: Vec<String> = json["results"]["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .map(|row| {
            let value = |v: &serde_json::Value| {
                let value = row[v.as_str().expect("a name")]["value"].as_str();
                let value = value.unwrap_or("-");
                value.trim_start_matches("http://example.com/").to_owned()
            };
            names.iter().map(value).collect::<Vec<_>>().join(" ")
        })
        .collect();
    rows.sort();
    (rows, status.is_complete(), status.unresolved)
}

/// Spec: every variable below is needed, so it stands for a name, and the names are known: each
/// read has the rows worked by hand and is told complete.
#[test]
fn a_read_of_names_is_complete_beside_a_made_up_individual() {
    let mut wrong = Vec::new();
    for (query, right) in [
        ("SELECT ?x { ?x a :D }", "d"),
        ("SELECT (STR(?x) AS ?s) { ?x a :D }", "d"),
        ("SELECT DISTINCT (STR(?x) AS ?s) { ?x a :D }", "d"),
        ("SELECT ?s { ?x a :D BIND(STR(?x) AS ?s) }", "d"),
        ("SELECT (COUNT(?x) AS ?n) { ?x a :D }", "1"),
        ("SELECT (COUNT(*) AS ?n) { ?x a :D }", "1"),
        ("SELECT (COUNT(*) AS ?n) { ?z :p ?x }", "1"),
        ("SELECT ?x (COUNT(*) AS ?n) { ?x a :D } GROUP BY ?x", "d 1"),
        (
            "SELECT ?n { { SELECT (COUNT(?x) AS ?n) { ?x a :D } } }",
            "1",
        ),
        ("SELECT ?x { { SELECT ?x { ?x a :D } } }", "d"),
        // What a subquery returns and is needed above it.
        ("SELECT ?z ?x { { SELECT ?z ?x { ?z :p ?x } } }", "e d"),
        (
            "SELECT (COUNT(*) AS ?n) { { SELECT ?z ?x { ?z :p ?x } } }",
            "1",
        ),
        ("SELECT ?x { ?x a :D FILTER EXISTS { :e :p :d } }", "d"),
        ("SELECT ?x { ?x a :D FILTER(?x != :zz) }", "d"),
        ("SELECT ?x { ?x a :D } ORDER BY STR(?x)", "d"),
        ("SELECT ?x { ?x a :D } LIMIT 5", "d"),
        // The query's own `LIMIT` counts answers, and one has names.
        ("SELECT ?z ?x { ?z :p ?x } ORDER BY ?z LIMIT 1", "e d"),
        // A filter needs both halves of an `&&`, and what each half of an `||` does.
        ("SELECT ?x { ?x a :D FILTER(?x != :a && ?x != :e) }", "d"),
        ("SELECT ?z { ?z :p ?x FILTER(?x = :d && ?z != :zz) }", "e"),
        ("SELECT ?z { ?z :p ?x FILTER(?x = :d || ?x = :a) }", "e"),
        ("SELECT ?z { ?z :p ?x FILTER(?x IN (:d, :a)) }", "e"),
        // Whether the `:p` of `:a` is `:a` itself is nowhere said, so `:a` isn't certain.
        ("SELECT ?z { ?z :p ?x FILTER(?z != ?x) }", "e"),
        ("SELECT ?x { ?x a :D MINUS { ?x a :A } }", "d"),
    ] {
        let (rows, complete, _) = read(WITNESS, query);
        if rows != [right] || !complete {
            wrong.push(format!("{query}: {rows:?}, complete {complete}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Ontologies drawn at random, and reads of them with the rows that are certain, by an evaluator
/// that doesn't know the rule (benches/oracle/unnamed/README.md: what it knows and what not).
const READS: &str = include_str!("../../fixtures/unnamed-reads.jsonl");

/// How many of [`READS`] are told complete. Fewer is a loss, more a gain: change it with the reason.
const TOLD: usize = 623;

/// Spec: a read told complete has every row that is certain whatever the individuals without a
/// name are, and no other. Not asked here: `LATERAL`, `GRAPH`, `SERVICE`, and a count that hangs
/// on such an individual, which is one of names by choice.
#[test]
fn reads_beside_individuals_without_a_name_are_complete_only_if_certain() {
    let declared: String = ["A", "B", "D", "F"]
        .map(|class| format!(":{class} a owl:Class . "))
        .into_iter()
        .chain(["p", "q"].map(|p| format!(":{p} a owl:ObjectProperty . ")))
        .chain(["a", "b", "d", "e"].map(|name| format!(":{name} a owl:NamedIndividual . ")))
        .collect();
    let (mut told, mut wrong) = (0, Vec::new());
    for line in READS.lines() {
        let line: serde_json::Value = serde_json::from_str(line).expect("a line of json");
        let data = line["data"].as_str().expect("data");
        let dl = pipeline();
        insert(&dl, &format!("{declared}{data}")).expect("a model");
        for asked in line["reads"].as_array().expect("reads") {
            let query = asked["query"].as_str().expect("a query");
            let certain = asked["rows"].as_array().expect("rows");
            let certain: Vec<_> = certain.iter().filter_map(|row| row.as_str()).collect();
            let (rows, complete, _) = read_of(&dl, query);
            told += usize::from(complete);
            let missing = certain.iter().any(|row| !rows.iter().any(|r| r == row));
            let other = rows.iter().any(|row| !certain.contains(&row.as_str()));
            if complete && (missing || (other && asked["exact"] == true)) {
                wrong.push(format!(
                    "{query}: {rows:?}, complete, certain are {certain:?}\n{data}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}: {wrong:#?}", wrong.len());
    assert_eq!(told, TOLD, "reads told complete");
}

/// Spec: a variable that nothing reads may stand for an individual without a name, so `:a` has
/// a `:p` here; a path's middle likewise. The rows are worked by hand: a read told complete has
/// them. Where such an individual also decides how often a row counts, nothing is claimed.
///
/// Read `:A` as a course and `:p` as its teacher: every course has one, and nobody said who that
/// of `:a` is. Above each group stands what a user saw while it was wrong.
#[test]
fn a_read_an_unnamed_individual_may_answer_is_complete_only_with_that_answer() {
    let through = "[ a owl:Restriction ; owl:onProperty :q ; owl:hasValue :f ]";
    let data = format!("{WITNESS} :D rdfs:subClassOf {through} .");
    let mut wrong = Vec::new();
    for (query, right) in [
        ("SELECT ?z { ?z :p ?x }", Some(&["a", "e"][..])),
        // "Course a, or any course taught by d" left course a out, since its teacher isn't known.
        (
            "SELECT ?z { ?z :p ?h FILTER(?z = :a || ?h = :d) }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { ?z :p ?h FILTER(IF(?z = :a, true, ?h = :d)) }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { ?z :p ?h FILTER(!(?z = :e && ?h = :d)) }",
            Some(&["a"]),
        ),
        (
            "SELECT ?z { ?z :p ?h FILTER(:a IN (?z, ?h)) }",
            Some(&["a"]),
        ),
        (
            "SELECT ?z (COALESCE(?z, ?h) AS ?v) { ?z :p ?h }",
            Some(&["a a", "e e"]),
        ),
        (
            "SELECT (COUNT(DISTINCT IF(BOUND(?z), ?z, ?h)) AS ?n) { ?z :p ?h }",
            Some(&["2"]),
        ),
        // A subquery that also returned the teacher left course a out, and on the right of a
        // `MINUS` it made a course without a teacher of it.
        (
            "SELECT ?z { { SELECT ?z ?h { ?z :p ?h } } }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { { SELECT ?z (COUNT(*) AS ?n) { ?z :p ?h } GROUP BY ?z } }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { ?z a :A MINUS { SELECT ?z ?h { ?z :p ?h } } }",
            Some(&[]),
        ),
        (
            "SELECT ?z { ?z a :A FILTER NOT EXISTS { SELECT ?z ?h { ?z :p ?h } } }",
            Some(&[]),
        ),
        (
            "SELECT ?z { ?z a :A OPTIONAL { SELECT ?z ?h { ?z :p ?h } } FILTER(!BOUND(?h)) }",
            Some(&[]),
        ),
        // "Has course a a teacher" said no, since nobody can name that teacher.
        ("ASK { :a :p ?h }", Some(&["true"])),
        (
            "ASK { { SELECT ?h { :a :p ?h } LIMIT 1 } }",
            Some(&["true"]),
        ),
        ("ASK { ?z a :A MINUS { ?z :p ?h } }", Some(&["false"])),
        // "Not taught by d" listed course a as certain, though d may be its teacher.
        (
            "SELECT ?z { ?z a :A FILTER NOT EXISTS { ?z :p ?h FILTER(?h != ?z) } }",
            None,
        ),
        (
            "SELECT ?z { ?z a :A MINUS { ?z :p ?h FILTER(?z != :zz && ?h = :d) } }",
            None,
        ),
        // The first course by name was e instead of a: a had gone before the `LIMIT` counted.
        (
            "SELECT ?z ?h { { SELECT ?z ?h { ?z :p ?h } ORDER BY ?z LIMIT 1 } }",
            Some(&[]),
        ),
        (
            "SELECT ?z ?h { { SELECT ?z ?h { ?z :p ?h } ORDER BY ?z OFFSET 1 } }",
            Some(&["e d"]),
        ),
        (
            "SELECT (COUNT(*) AS ?n) { { SELECT ?z ?h { ?z :p ?h } ORDER BY ?z LIMIT 1 } }",
            None,
        ),
        // What a named graph or another server lacks was told as complete.
        (
            "SELECT ?x { ?x a :D OPTIONAL { GRAPH ?g { ?x :r ?y } } }",
            None,
        ),
        // "Whose teacher is no text" left course a out. A teacher is a person, known or not.
        (
            "SELECT ?z { ?z :p ?h FILTER(!isLiteral(?h)) }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { ?z :p ?h FILTER(!isNumeric(?h)) }",
            Some(&["a", "e"]),
        ),
        // Sorting by the teacher, or computing a column nobody asked for, dropped course a.
        ("SELECT ?z { ?z :p ?h } ORDER BY ?h", Some(&["a", "e"])),
        (
            "SELECT ?z { ?z :p ?h BIND(STR(?h) AS ?s) BIND(STRLEN(?s) AS ?t) }",
            Some(&["a", "e"]),
        ),
        ("SELECT ?z { ?z :p ?h } GROUP BY ?z ?h", Some(&["a", "e"])),
        (
            "SELECT ?z { ?z :p ?h } GROUP BY ?z ORDER BY COUNT(*)",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { ?z :p ?h OPTIONAL { VALUES ?m { :d } FILTER(?h = :d) } }",
            Some(&["a", "e"]),
        ),
        // "How many courses have no teacher" said 1: course a has one, whose name isn't known.
        (
            "SELECT (COUNT(*) AS ?n) { ?z a :A OPTIONAL { ?z :p ?h } FILTER(!BOUND(?h)) }",
            Some(&["0"]),
        ),
        (
            "SELECT ?z (COALESCE(?h, :none) AS ?v) { ?z a :A OPTIONAL { ?z :p ?h } }",
            None,
        ),
        ("SELECT ?z ?h { ?z a :A OPTIONAL { ?z :p ?h } }", None),
        (
            "SELECT ?x ?y { ?x a :D OPTIONAL { ?y :p ?x } }",
            Some(&["d e"]),
        ),
        // A teacher that two sides of a query share was asked for by name, and a was left out.
        (
            "SELECT ?y { ?x a :D OPTIONAL { ?y :p ?x } }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?x { ?x a :D FILTER EXISTS { :e :p ?x } }",
            Some(&["d"]),
        ),
        (
            "SELECT ?x { ?x a :D FILTER NOT EXISTS { :a :p ?x } }",
            Some(&["d"]),
        ),
        // The variable in a `NOT EXISTS` was taken for the answer's of the same name, and course a
        // had no teacher.
        (
            "SELECT ?z ?h { { ?z a :A FILTER NOT EXISTS { ?z :p ?h } } UNION { ?h a :D } }",
            Some(&["- d"]),
        ),
        // So was one on the right of a `MINUS`, once and twice.
        (
            "SELECT ?z ?h { { ?z a :A MINUS { ?z :p ?h } } UNION { ?h a :D } }",
            Some(&["- d"]),
        ),
        (
            "SELECT ?z ?h { { ?z a :A MINUS { ?z a :A MINUS { ?z :p ?h } } } UNION { ?h a :D } }",
            Some(&["- d", "a -"]),
        ),
        // A variable still empty on the left (nothing has an `:r`) was asked for by name on the
        // right, and course a had no teacher.
        (
            "SELECT ?z { ?z a :A OPTIONAL { ?z :r ?h } FILTER EXISTS { ?z :p ?h } }",
            Some(&["a"]),
        ),
        (
            "SELECT ?z { { ?z a :A OPTIONAL { ?z :r ?h } } MINUS { ?z :p ?h } }",
            Some(&[]),
        ),
        (
            "SELECT ?z { ?z a :A OPTIONAL { ?z :r ?h } OPTIONAL { ?z :p ?h } FILTER(!BOUND(?h)) }",
            Some(&[]),
        ),
        (
            "SELECT ?z { { { ?z a :A } UNION { ?z :r ?h } } FILTER EXISTS { ?z :p ?h } }",
            Some(&["a"]),
        ),
        (
            "SELECT ?z { ?z a :A VALUES ?h { UNDEF } FILTER EXISTS { ?z :p ?h } }",
            Some(&["a"]),
        ),
        (
            "SELECT ?z { ?z a :A BIND(1/0 AS ?h) FILTER EXISTS { ?z :p ?h } }",
            Some(&["a"]),
        ),
        // So was one that the right side asks for only inside, or leaves empty.
        (
            "SELECT ?z { VALUES (?z ?h) { (:a :d) }
               MINUS { ?z a :A OPTIONAL { ?z :p ?h } FILTER(!BOUND(?h)) } }",
            Some(&["a"]),
        ),
        (
            "SELECT ?z { VALUES (?z ?h) { (:a :d) }
               OPTIONAL { { ?z a :A OPTIONAL { ?z :p ?h } FILTER(!BOUND(?h)) } VALUES ?m { :d } }
               FILTER(!BOUND(?m)) }",
            Some(&["a"]),
        ),
        (
            "SELECT ?z { ?z :p ?h MINUS { VALUES ?h { UNDEF } } }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { ?z :p ?h FILTER EXISTS { VALUES ?h { UNDEF } } }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { ?z :p ?h FILTER EXISTS { { ?z :p ?y } UNION { ?z :r ?h } } }",
            Some(&["a", "e"]),
        ),
        // "Courses taught by a doctor", as a path with a `HAVING`, left course a out.
        (
            "SELECT ?z { ?z :p/a :D } GROUP BY ?z HAVING(COUNT(*) > 0)",
            Some(&["a", "e"]),
        ),
        ("SELECT (COUNT(*) AS ?n) { ?z :p/:q ?f }", None),
        // "Has it a teacher" said no, since a later column had the variable's name.
        (
            "SELECT ?z ?ok { ?z a :A BIND(EXISTS { ?z :p ?h } AS ?ok) BIND(:d AS ?h) }",
            Some(&["a true"]),
        ),
        // In v1.5.1 too: a subquery with a variable of its own by the name of an answer's left
        // course a out.
        (
            "SELECT ?x ?z { ?x a :D . { SELECT ?z { ?z :p ?x } } }",
            Some(&["d a", "d e"]),
        ),
        (
            "SELECT ?x ?z { ?x a :D . { SELECT ?z { ?z :p ?y } } }",
            Some(&["d a", "d e"]),
        ),
        (
            "SELECT (COUNT(DISTINCT ?z) AS ?n) { ?z :p ?x }",
            Some(&["2"]),
        ),
        (
            "SELECT ?z { ?z a :A FILTER EXISTS { ?z :p ?h } }",
            Some(&["a"]),
        ),
        (
            "SELECT ?z { ?z a :A FILTER NOT EXISTS { ?z :p ?h } }",
            Some(&[]),
        ),
        ("SELECT ?z { ?z a :A MINUS { ?z :p ?h } }", Some(&[])),
        ("SELECT ?z ?f { ?z :p/:q ?f }", Some(&["a f", "e f"])),
        (
            "SELECT ?z ?f { ?z :p ?h . ?h :q ?f }",
            Some(&["a f", "e f"]),
        ),
        ("SELECT ?f { :a (:p|:q)+ ?f }", Some(&["f"])),
        // "Courses linked by a teacher" as a path there and back lost course a.
        ("SELECT ?f { :a (:p|^:p)+ ?f }", Some(&["a"])),
        ("SELECT (COUNT(?z) AS ?n) { ?z :p ?x }", None),
        ("SELECT (COUNT(?z) AS ?n) { ?z :p/:q ?f }", None),
    ] {
        let (rows, complete, _) = read(&data, query);
        if complete && right.is_none_or(|right| rows != right) {
            wrong.push(format!("{query}: {rows:?}, complete"));
        }
    }
    // `BOUND` asks for no name: `:a` is an answer, which the exact engines prove.
    for query in [
        "SELECT ?z { ?z :p ?x }",
        "SELECT ?z { ?z :p ?x FILTER(BOUND(?x)) }",
    ] {
        let (rows, complete, _) = read(&data, query);
        if rows != ["a", "e"] || !complete {
            wrong.push(format!("{query}: {rows:?}, complete {complete}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (`nrese_dl::internal`: a made-up name is none of the data's): the candidates a status
/// shows a user are named by the data's terms, and no value computed from a made-up name is
/// shown, however it is written. `:g` is a `:D` in either case of its union, which only the
/// exact engines prove, and they take no computed column.
#[test]
fn a_status_names_no_made_up_individual() {
    let data = format!(
        "{WITNESS} :g a [ owl:unionOf ( :D1 :D2 ) ] ; :label \"dl u1 field\" .
         :label a owl:DatatypeProperty .
         :D1 rdfs:subClassOf :D . :D2 rdfs:subClassOf :D ."
    );
    let mut wrong = Vec::new();
    for (query, named) in [
        // The made-up individual's text is a candidate beside that of `:g`.
        ("SELECT (STR(?x) AS ?s) { ?x a :D }", None),
        ("SELECT (ENCODE_FOR_URI(STR(?x)) AS ?s) { ?x a :D }", None),
        ("SELECT ?x (STR(?x) AS ?s) { ?x a :D }", Some("/g>")),
        (
            "SELECT (?v AS ?s) { ?x a :D . ?x :label ?v }",
            Some("\"dl u1 field\""),
        ),
    ] {
        let (rows, complete, unresolved) = read(&data, query);
        let shown = unresolved.join(" ");
        let rest = named.map_or(shown.clone(), |named| shown.replace(named, ""));
        if complete || rest.contains("dl") || (named.is_some() && rest == shown) {
            wrong.push(format!("{query}: {rows:?}, complete {complete}, {shown}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
