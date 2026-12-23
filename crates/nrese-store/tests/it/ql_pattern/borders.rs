//! What keeps the two sides of a blank-node label apart (docs/design/ql-rewriting.md §2): a `BIND`
//! or a path that somebody reads, or whose copies count, stays where the query writes it. Each
//! query here answers otherwise if it is moved or left out, and holds a pattern that is rewritten: one
//! the rewriting adds nothing to runs as it is written.
//!
//! An update isn't rewritten; what its templates read is held by the witnesses' read-back.

use super::*;

/// `:a` has an anonymous `:p`; `:b` and `:d` share a named one, which has two `:q`.
const DATA: &str = ":a a :C . :b :p :n ; :t :n1 . :d :p :n . :n :q :o1, :o2 . :n1 :q :o1 .
    :none :mark 1 .";

/// A pattern the rewriting adds to, and no solution.
const REWRITTEN: &str = "FILTER EXISTS { ?any :p [] }";

/// Two patterns with one label around a `BIND` that gives `:none`, since `?v` is bound only after
/// it: moved before it, `_:m :q ?v` would give `?k` its value.
const READ: &str =
    ":b :p _:m . BIND(COALESCE(?v, :none) AS ?k) _:m :q ?v . FILTER EXISTS { ?any :p [] }";

/// A label with a path to itself that `:n` takes twice, once by each alternative.
const TWICE: &str = "?x :p _:m . _:m (:q*|:t*) _:m . FILTER(?x = :b)";

/// `text`'s answer with `client` for its endpoints.
fn asked(text: &str, client: Arc<dyn ServiceClient>) -> Result<Answer, String> {
    let options = QueryOptions {
        ql: ql(true),
        services: Some(Services(client)),
        ..QueryOptions::default()
    };
    evaluate(&world().data.snapshot(), &parse(text).unwrap(), &options)
}

fn world() -> World {
    World::new(&format!("{}{DATA}", restrictions(AXIOMS)), AXIOMS)
}

/// The queries of `cases` that don't answer their rows by every route, with the rewriting on.
fn wrong(cases: &[(String, &str)]) -> Vec<String> {
    let world = world();
    let mut wrong = Vec::new();
    for (text, rows) in cases {
        for (route, got) in world.routes(text, true) {
            let got = got.map(|got| got.short());
            if !matches!(&got, Ok(got) if got.split_once("rows: ").is_some_and(|got| got.1 == *rows))
            {
                wrong.push(format!("{route}: {got:?}, right {rows}: {text}"));
            }
        }
    }
    wrong
}

/// Spec (SPARQL 1.1 §18.2.2.6, §10.1): `BIND` gives its value to the solutions of the elements
/// before it. So it does wherever its variable is read, and by whom.
#[test]
fn a_bind_somebody_reads_gives_the_value_of_its_place() {
    let read =
        |head: &str, more: &str, end: &str| format!("{head} WHERE {{ {READ} {more} }} {end}");
    let named = format!("SELECT ?k WHERE {{ {READ} }}");
    let cases = [
        (named.clone(), "(:none) (:none)"),
        (read("SELECT DISTINCT ?k", "", ""), "(:none)"),
        (read("SELECT *", "", ""), "(:none :o1) (:none :o2)"),
        (
            read("SELECT ?v", "", "ORDER BY ?k DESC(?v) LIMIT 1"),
            "(:o2)",
        ),
        (read("SELECT (COUNT(*) AS ?n)", "", "GROUP BY ?k"), "(2)"),
        (
            read("SELECT ?v", "", "GROUP BY ?v HAVING(SAMPLE(?k) = :none)"),
            "(:o1) (:o2)",
        ),
        (read("SELECT (COUNT(DISTINCT ?k) AS ?n)", "", ""), "(1)"),
        (
            read("SELECT ?v", "FILTER EXISTS { ?k :mark 1 }", ""),
            "(:o1) (:o2)",
        ),
        (
            read(
                "SELECT ?v",
                "FILTER EXISTS { :b :t ?z FILTER(?k = :none) }",
                "",
            ),
            "(:o1) (:o2)",
        ),
        (read("SELECT ?v", "FILTER(?k = :none)", ""), "(:o1) (:o2)"),
        (read("SELECT ?j", "BIND(?k AS ?j)", ""), "(:none) (:none)"),
        (read("SELECT ?v", "?k :mark 1 .", ""), "(:o1) (:o2)"),
        (read("SELECT ?v", "VALUES ?k { :none }", ""), "(:o1) (:o2)"),
        (read("SELECT ?v", "MINUS { ?k :mark 1 }", ""), ""),
        (
            read(
                "SELECT ?v ?t",
                "OPTIONAL { :b :t ?t FILTER(?k = :none) }",
                "",
            ),
            "(:n1 :o1) (:n1 :o2)",
        ),
        (
            read(
                "SELECT ?v ?t",
                "LATERAL { :b :t ?t FILTER(?k = :none) }",
                "",
            ),
            "(:n1 :o1) (:n1 :o2)",
        ),
        (
            format!("SELECT ?k WHERE {{ {{ {named} }} }}"),
            "(:none) (:none)",
        ),
        (
            format!("SELECT ?k WHERE {{ {{ SELECT * WHERE {{ {READ} }} }} }}"),
            "(:none) (:none)",
        ),
        (read("SELECT ?v", "", "VALUES ?k { :none }"), "(:o1) (:o2)"),
        (
            format!(
                "SELECT ?v WHERE {{ {{ SELECT ?v (STR(?k) AS ?s) WHERE {{ {READ} }} }}
                FILTER(?s = \"http://e/none\") }}"
            ),
            "(:o1) (:o2)",
        ),
    ];
    let wrong = wrong(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §8.1, §8.2): a negation and an `EXISTS` read, by its name, a variable they share
/// with what is around them, also where a `BIND` inside them gives it.
#[test]
fn a_bind_whose_variable_is_shared_gives_the_value_of_its_place() {
    let of = |filter: &str| {
        format!(
            "SELECT ?k WHERE {{ VALUES ?k {{ :none :o1 }} {REWRITTEN}
            {filter} {{ :b :p _:m . BIND(COALESCE(?v, :none) AS ?k) _:m :q ?v }} }}"
        )
    };
    let cases = [
        (of("MINUS"), "(:o1)"),
        (of("FILTER EXISTS"), "(:none)"),
        (of("FILTER NOT EXISTS"), "(:o1)"),
    ];
    let wrong = wrong(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 Federated Query §2.4): a call is sent the values its variables have.
#[test]
fn a_bind_a_service_reads_sends_the_value_of_its_place() {
    let endpoint = Arc::new(Endpoint(Mutex::new(Vec::new())));
    let text = format!("SELECT ?v WHERE {{ {READ} SERVICE <http://r/> {{ ?k :mark ?z }} }}");
    let _ = asked(&text, endpoint.clone());
    let sent = endpoint.0.lock().unwrap().join(" | ");
    assert!(sent.contains("<http://e/none>"), "{sent}");
    assert!(!sent.contains("<http://e/o"), "{sent}");
}

/// Spec (docs/design/ql-rewriting.md §2): a `BIND` nobody reads keeps nothing apart, also behind one
/// that is read: what stands before both goes after them. `?y` is unbound where it is read first.
#[test]
fn a_bind_nobody_reads_stops_nothing_behind_one_that_is_read() {
    let of = |unread: &str| {
        format!(
            "SELECT ?x ?y WHERE {{ ?x :p _:m . {unread} BIND(STR(?y) AS ?y) ?y :p _:m
            FILTER(?x = :a) }}"
        )
    };
    let cases = [
        "",
        "BIND(RAND() AS ?k)",
        "BIND(STR(?x) AS ?k)",
        "BIND(RAND() AS ?k) VALUES ?j { 1 }",
    ]
    .map(|unread| (of(unread), "(:a :a)"));
    let wrong = wrong(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §16.2, §16.4): a template and a `DESCRIBE` read the variables they name.
#[test]
fn a_bind_a_template_or_a_describe_reads_gives_the_value_of_its_place() {
    let world = world();
    let graph = |text: String| {
        let request = SparqlQueryRequest::all(format!("{PREFIXES}{text}"));
        String::from_utf8(world.on.execute_query(&request).unwrap().payload).unwrap()
    };
    let built = graph(format!("CONSTRUCT {{ :b :got ?k }} WHERE {{ {READ} }}"));
    assert_eq!(built.matches("http://e/got").count(), 1, "{built}");
    assert!(built.contains("http://e/none"), "{built}");
    for what in ["?k", "*"] {
        let described = graph(format!("DESCRIBE {what} WHERE {{ {READ} }}"));
        assert!(described.contains("http://e/mark"), "{what}: {described}");
    }
}

/// Spec (SPARQL 1.1 §18.5.1.2): `COUNT(DISTINCT *)` reads every variable of a solution, and names
/// none. The two solutions here differ in nothing but a node without a name: one value was drawn.
#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_bind_that_a_count_of_distinct_solutions_reads_draws_once() {
    let text = format!(
        "SELECT (COUNT(DISTINCT *) AS ?n) WHERE {{
        :b :p _:m . BIND(RAND() AS ?k) _:m :q _:z . {REWRITTEN} }}"
    );
    let wrong = wrong(&[(text, "(1)")]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §18.4: `*` pairs a node with itself, each alternative on its own): the copies of
/// a path from a label to itself count wherever solutions are counted or cut, also under a
/// `DISTINCT` or an `EXISTS` around that.
#[test]
fn the_copies_a_path_gives_stay_where_they_count() {
    let count = format!("SELECT (COUNT(*) AS ?n) WHERE {{ {TWICE} }}");
    let some = "?x :p _:m . _:m (:q*|:t*) _:m . FILTER(?x != :a)";
    let cases = [
        (format!("SELECT ?x WHERE {{ {TWICE} }}"), "(:b) (:b)"),
        (count.clone(), "(2)"),
        (
            format!("SELECT DISTINCT ?n WHERE {{ {{ {count} }} }}"),
            "(2)",
        ),
        (
            format!(
                "SELECT ?y WHERE {{ VALUES ?y {{ 1 }} FILTER EXISTS {{ {{ {count} }} FILTER(?n = 2) }} }}"
            ),
            "(1)",
        ),
        (
            format!(
                "SELECT DISTINCT ?x WHERE {{
                {{ SELECT ?x WHERE {{ {some} }} ORDER BY ?x LIMIT 2 }} }}"
            ),
            "(:b)",
        ),
        (
            format!(
                "SELECT ?y WHERE {{ VALUES ?y {{ 1 }} FILTER EXISTS {{
                {{ SELECT ?x WHERE {{ {TWICE} }} OFFSET 1 }} }} }}"
            ),
            "(1)",
        ),
        (
            format!(
                "SELECT ?y WHERE {{ VALUES ?y {{ 1 }} {REWRITTEN} FILTER EXISTS {{
                {{ SELECT ?x WHERE {{ {some} }} ORDER BY ?x LIMIT 2 }} FILTER(?x = :d) }} }}"
            ),
            "",
        ),
    ];
    let wrong = wrong(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §18.4): a path of at least one step says something of the label, and so does a
/// path to a node that is read.
#[test]
fn a_path_that_says_something_of_a_label_stays() {
    let of = |negation: &str| {
        format!(
            "SELECT ?x WHERE {{ VALUES ?x {{ :b :n1 }} {REWRITTEN}
            FILTER NOT EXISTS {{ {negation} }} }}"
        )
    };
    let cases = [
        (of(":b :p _:m . _:m :q+ _:m . ?x :p _:m"), "(:b) (:n1)"),
        (of(":b :p _:m . _:m :q* ?x"), "(:b) (:n1)"),
        (of(":b :p _:m . _:m :q* ?o . ?x :q ?o"), "(:b)"),
        (
            format!("SELECT ?o WHERE {{ :b :p _:m . _:m :q* ?o . {REWRITTEN} }}"),
            "(:n) (:o1) (:o2)",
        ),
    ];
    let wrong = wrong(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §10.1, §18.5): a `BIND` of a variable that is unbound binds nothing, so what is
/// after it is no longer held to that variable.
#[test]
fn a_bind_of_an_unbound_variable_gives_no_other_name() {
    let text = format!(
        "SELECT DISTINCT ?x ?y WHERE {{ VALUES ?y {{ :b UNDEF }} :b :p _:m .
        BIND(?y AS ?x) ?x :p _:m . {REWRITTEN} }}"
    );
    let wrong = wrong(&[(text, "(:b :b) (:b UNDEF) (:d UNDEF)")]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/design/ql-rewriting.md §2): a path from the label to itself that may take no step
/// says nothing beside a triple that holds the label, also with a `BIND` between them.
#[test]
fn a_loop_before_a_bind_leaves_the_label_one_existential() {
    let text = "SELECT ?x WHERE { _:m :t? _:m . BIND(1 AS ?j) ?x :p _:m }";
    let wrong = wrong(&[(text.to_owned(), "(:a) (:b) (:d)")]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/design/ql-rewriting.md §2): the same before a `BIND` somebody reads, which reads a
/// variable of the triple itself, so that neither side can cross it.
#[test]
fn a_path_that_says_nothing_goes_before_a_bind_that_is_read() {
    let bind = "BIND(STR(?x) AS ?j) ?x :p _:m";
    let cases = [
        (
            format!("SELECT ?x ?j WHERE {{ _:m :t? _:m . {bind} }}"),
            "(UNDEF :a) (UNDEF :b) (UNDEF :d)",
        ),
        (
            format!(
                "SELECT ?y WHERE {{ VALUES ?y {{ :a :n }} FILTER NOT EXISTS {{ _:m :q* _:o . {bind} . FILTER(?x = ?y && !BOUND(?j)) }} }}"
            ),
            "(:n)",
        ),
    ];
    let wrong = wrong(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/design/ql-rewriting.md §2): a label that only one side of a `BIND` has keeps no
/// other label's triples from crossing it.
#[test]
fn a_label_after_a_bind_holds_no_other_label() {
    let text = "SELECT DISTINCT ?y WHERE { ?y :p _:m . BIND(IF(BOUND(?x), :b, ?y) AS ?k)
        ?y :p _:m . ?x :p _:n . _:n :t? _:z . FILTER(?k = ?y) }";
    let wrong = wrong(&[(text.to_owned(), "(:a) (:b) (:d)")]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (SPARQL 1.1 §17.4.5.1, §18.5: `RAND()` is evaluated for each solution before its `BIND`): a
/// path gives as many draws as nodes, though each node leads back to itself only.
#[test]
fn a_path_before_a_draw_that_is_read_stays() {
    let text = "SELECT (COUNT(DISTINCT ?k) AS ?n) WHERE { _:m :q* _:m . BIND(RAND() AS ?k)
        ?x :p _:m . FILTER EXISTS { ?any :p [] } FILTER(?x = :b || ?x = :s) }";
    let world = World::new(
        &format!("{}{DATA} :s :p :o1 .", restrictions(AXIOMS)),
        AXIOMS,
    );
    for (route, got) in world.routes(text, true) {
        let got = got.map(|got| got.short());
        assert!(
            got.as_ref().is_ok_and(|got| got.ends_with("rows: (2)")),
            "{route}: {got:?}"
        );
    }
}

/// Spec (SPARQL 1.1 Federated Query §2.4, §4): a call whose endpoint is a variable goes to what the
/// variable is bound to at its place, here to nothing: an error, or with `SILENT` one solution. That
/// nobody reads what the `BIND` gives makes no call of it.
#[test]
fn a_bind_that_calls_an_endpoint_nobody_reads_stays_in_its_place() {
    for (silent, rows) in [("", None), ("SILENT", Some("(:o1 :b)"))] {
        let endpoint = Arc::new(Endpoint(Mutex::new(Vec::new())));
        let text = format!(
            "SELECT ?x ?to WHERE {{ ?x :t _:m .
            BIND(EXISTS {{ SERVICE {silent} ?to {{ ?x :check ?z }} }} AS ?unread)
            _:m :q ?to . {REWRITTEN} }}"
        );
        let got = asked(&text, endpoint.clone()).ok().map(|got| got.short());
        let sent = endpoint.0.lock().unwrap().clone();
        assert!(sent.is_empty(), "{silent}: {sent:?}, {got:?}");
        let got = got.as_ref().and_then(|got| got.split_once("rows: "));
        assert_eq!(got.map(|got| got.1), rows, "{silent}");
    }
}

/// Spec (SPARQL 1.1 §10.1, Federated Query §3): the solutions before a `BIND` make its calls, and one
/// that fails without `SILENT` fails the query, also with a `BIND` nobody reads beside it, which keeps
/// nothing apart in a query without a call.
#[test]
fn a_call_is_made_beside_a_bind_nobody_reads() {
    let call = "BIND(EXISTS { SERVICE <http://r/> { :b :check ?z } } AS ?hit)";
    for binds in [
        format!("BIND(RAND() AS ?unread) {call}"),
        format!("{call} BIND(RAND() AS ?unread)"),
        format!("BIND(BOUND(?w) AS ?unread) {call}"),
    ] {
        let text =
            format!("SELECT ?x ?hit WHERE {{ ?x :t _:m . {binds} _:m :nothing ?w . {REWRITTEN} }}");
        let got = asked(&text, Arc::new(Down));
        assert!(got.is_err(), "{binds}: {got:?}");
    }
}

/// Spec (SPARQL 1.1 §18.5): a `BIND` is evaluated for each solution before it, here one for each of
/// `:o1` and `:o2`. An `EXISTS` that draws calls its endpoint each time, so the path before it stays.
#[test]
fn a_path_before_a_bind_that_calls_an_endpoint_each_time_stays() {
    let endpoint = Arc::new(Endpoint(Mutex::new(Vec::new())));
    let text = format!(
        "SELECT ?x WHERE {{ _:m :t? _:m . BIND(EXISTS {{ SERVICE <http://r/> {{ :b :check ?z }}
        FILTER(RAND() < 2) }} AS ?u) ?x :q _:m . {REWRITTEN} }}"
    );
    let _ = asked(&text, endpoint.clone()).unwrap();
    let sent = endpoint.0.lock().unwrap().len();
    assert_eq!(sent, 2);
}

/// Spec (SPARQL 1.1 §18.5; docs/ops/http-api.md, vector search): an `EXISTS` in a `BIND` is given the
/// values of the solutions before it, and a search in it refuses one that is no vector, or a subject
/// that is given. That nobody reads what the `BIND` gives doesn't change which values it is given.
#[test]
fn a_bind_with_an_exists_nobody_reads_is_given_what_stands_before_it() {
    let vector = "\"[1,0]\"^^<urn:nrese:vector:vector>";
    let data = format!(
        "{}:a a :C . :b :p :n . :n :q :o . :d :vec {vector} ; :keep 1 . :bad :vec :notVector .",
        restrictions(AXIOMS)
    );
    let world = World::new(&data, AXIOMS);
    let unread = |near: &str| {
        format!(
            "BIND(EXISTS {{ SERVICE <urn:nrese:vector:search> {{ ?v <urn:nrese:vector:near> {near} }}
            FILTER(RAND() < 2) }} AS ?unread)"
        )
    };
    let refused = format!(
        "SELECT ?q WHERE {{ _:m :vec ?q . {} _:m :keep 1 . {REWRITTEN} }}",
        unread("?q")
    );
    let found = format!(
        "SELECT ?v WHERE {{ :b :p _:m . {} _:m :q ?v . {REWRITTEN} }}",
        unread(vector)
    );
    let mut wrong = Vec::new();
    // As written: the other routes leave out, before the `BIND`, the row whose value is refused.
    let written = world.routes(&refused, true);
    let (_, got) = (written.iter().find(|(route, _)| *route == "written")).unwrap();
    wrong.extend(got.is_ok().then(|| format!("{got:?}: {refused}")));
    for (route, got) in world.routes(&found, true) {
        let got = got.map(|got| got.short());
        let right = got.as_ref().is_ok_and(|got| got.ends_with("rows: (:o)"));
        wrong.extend((!right).then(|| format!("{route}: {got:?}: {found}")));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An endpoint that answers one row to every call but the first, which gets none.
struct SecondCall(Mutex<usize>);

impl ServiceClient for SecondCall {
    fn select(
        &self,
        _: &str,
        _: &str,
        _: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        let mut calls = self.0.lock().unwrap();
        *calls += 1;
        let rows = vec![vec![Some(Term::from(nrese_rdf::Literal::from(1)))]];
        Ok(ServiceResults {
            variables: vec![Variable::new("z").unwrap()],
            rows: if *calls > 1 { rows } else { vec![] },
        })
    }
}

/// Spec (SPARQL 1.1 §17.4.5.1, §18.5): `RAND()` is evaluated for each solution, a copy too. So an
/// `EXISTS` holds if one of two copies passes a drawing filter: three times in four, not two.
#[test]
fn the_copies_a_path_gives_stay_where_each_draws() {
    let ones: String = (0..2000).map(|i| format!("{i} ")).collect();
    let of = |ones: &str, drawn: &str| {
        format!(
            "SELECT ?i WHERE {{ VALUES ?i {{ {ones} }} {REWRITTEN}
            FILTER EXISTS {{ :b :p _:m . _:m (:q*|:t*) _:m . {drawn} }} }}"
        )
    };
    let mut wrong = Vec::new();
    for drawn in [
        "FILTER(RAND() < 0.5)",
        "BIND(RAND() AS ?u) FILTER(?u < 0.5)",
        "OPTIONAL { :b :t ?c FILTER(RAND() < 0.5) } FILTER(BOUND(?c))",
    ] {
        for (route, got) in world().routes(&of(&ones, drawn), true) {
            let rows = got.unwrap().rows.len();
            if !(1350..1650).contains(&rows) {
                wrong.push(format!("{route}: {rows} of 2000: {drawn}"));
            }
        }
    }
    let call = "LATERAL { SERVICE <http://r/> { :b :check ?z } BIND(RAND() AS ?u) }";
    let got = asked(&of("1", call), Arc::new(SecondCall(Mutex::new(0)))).unwrap();
    if got.rows.len() != 1 {
        wrong.push(format!("{got:?}: {call}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
