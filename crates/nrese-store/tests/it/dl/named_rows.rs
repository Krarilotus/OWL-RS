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
    let request = nrese_store::SparqlQueryRequest::all(format!("{PREFIXES}{query}"));
    let prepared = dl.store().prepare_query(&request).expect("prepared");
    let mut out = Vec::new();
    let status = run_dl(dl.store(), &prepared, &mut out)
        .expect("answered")
        .expect("a status under owl2-dl");
    let json: serde_json::Value = serde_json::from_slice(&out).expect("json results");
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

/// Spec: a variable that nothing reads may stand for an individual without a name, so `:a` has
/// a `:p` here; a path's middle likewise. The rows are worked by hand: a read told complete has
/// them. Where such an individual also decides how often a row counts, nothing is claimed.
#[test]
fn a_read_an_unnamed_individual_may_answer_is_complete_only_with_that_answer() {
    let through = "[ a owl:Restriction ; owl:onProperty :q ; owl:hasValue :f ]";
    let data = format!("{WITNESS} :D rdfs:subClassOf {through} .");
    let mut wrong = Vec::new();
    for (query, right) in [
        ("SELECT ?z { ?z :p ?x }", Some(&["a", "e"][..])),
        // An expression that has a value without `?h`: `:a` is an answer, whatever its `:p` is.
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
        // What a subquery returns and nobody needs above it, and one where nothing is needed.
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
        // Whether the `:p` of `:a` is `:a`, or `:d`, is nowhere said: `:a` may be an answer or not.
        (
            "SELECT ?z { ?z a :A FILTER NOT EXISTS { ?z :p ?h FILTER(?h != ?z) } }",
            None,
        ),
        (
            "SELECT ?z { ?z a :A MINUS { ?z :p ?h FILTER(?z != :zz && ?h = :d) } }",
            None,
        ),
        // `:a` comes first and takes the one place, whatever its `:p` is.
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
        // Of a named graph and of another store nothing is told here.
        (
            "SELECT ?x { ?x a :D OPTIONAL { GRAPH ?g { ?x :r ?y } } }",
            None,
        ),
        // What kind of term it is: an individual is no literal, with a name or without.
        (
            "SELECT ?z { ?z :p ?h FILTER(!isLiteral(?h)) }",
            Some(&["a", "e"]),
        ),
        (
            "SELECT ?z { ?z :p ?h FILTER(!isNumeric(?h)) }",
            Some(&["a", "e"]),
        ),
        // A value that is asked for, but needed by no row.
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
        // `:a` has a `:p`, though none with a name: it isn't without one.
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
        // Shared by the two sides, but not needed.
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
        // The `?h` of the `NOT EXISTS` is not the answer `?h`: its group binds none.
        (
            "SELECT ?z ?h { { ?z a :A FILTER NOT EXISTS { ?z :p ?h } } UNION { ?h a :D } }",
            Some(&["- d"]),
        ),
        // Nor is the one on the right of a `MINUS`, once and twice.
        (
            "SELECT ?z ?h { { ?z a :A MINUS { ?z :p ?h } } UNION { ?h a :D } }",
            Some(&["- d"]),
        ),
        (
            "SELECT ?z ?h { { ?z a :A MINUS { ?z a :A MINUS { ?z :p ?h } } } UNION { ?h a :D } }",
            Some(&["- d", "a -"]),
        ),
        // A `?h` that the left side may leave unbound (nothing has an `:r`) is free on the right.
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
        // Nor is a `?h` compared that the right side asks for only inside, or never binds.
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
        // `COUNT(*)` reads no middle of a path, which the parser gives a variable.
        (
            "SELECT ?z { ?z :p/a :D } GROUP BY ?z HAVING(COUNT(*) > 0)",
            Some(&["a", "e"]),
        ),
        ("SELECT (COUNT(*) AS ?n) { ?z :p/:q ?f }", None),
        // Nor is one that a later `BIND` gives.
        (
            "SELECT ?z ?ok { ?z a :A BIND(EXISTS { ?z :p ?h } AS ?ok) BIND(:d AS ?h) }",
            Some(&["a true"]),
        ),
        // The subquery's own `?x` is not the answer `?x`.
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
