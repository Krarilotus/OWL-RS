/// Whether a read of `body` (a `SELECT ?x WHERE` body, over the closure) reads the store's
/// default graph, where the closure is, surely or maybe ([`super::reach`]): its dataset the
/// store's where `from_store`, else `FROM` a named graph alone; without canonical equality.
fn reach_of(body: &str, from_store: bool) -> super::Reach {
    let dataset = if from_store {
        ""
    } else {
        "FROM <http://example.com/g> "
    };
    let mut request = crate::SparqlQueryRequest::all(format!(
        "PREFIX : <http://example.com/> SELECT ?x {dataset}WHERE {{ {body} }}"
    ));
    request.read_model = Some(nrese_engine::ReadModel::Materialised);
    #[expect(clippy::disallowed_methods)] // the test's own text
    let prepared = crate::PreparedQuery::parse(&request).unwrap();
    let named = prepared.named_graphs();
    let dataset = super::Dataset {
        from_store: prepared.dataset_omission_reason().is_none(),
        named: named.as_deref(),
        canonical: false,
    };
    super::reach(prepared.query(), &dataset)
}

/// Spec (the SPARQL evaluation of a graph pattern: each pattern reads the graph active where
/// it stands, `GRAPH ?g` ranges over the dataset's named graphs, which never hold the store's
/// default graph, and `SERVICE` is another endpoint's; the closure is in the default graph
/// alone): each row turns on one construct, the answer worked by hand. A walk that read every
/// pattern as the top's, or skipped an expression's `EXISTS`, a path or the `GRAPH` around a
/// node, answers one of them otherwise.
#[test]
fn a_read_of_the_default_graph_is_found_where_that_graph_is_active() {
    const ALIAS: &str = "<urn:x-arq:DefaultGraph>";
    let rows: [(&str, String, bool, bool); 15] = [
        (
            "a named graph alone",
            "GRAPH :g { ?x a :C }".into(),
            true,
            false,
        ),
        ("the top", "?x a :C".into(), true, true),
        (
            "the top of a dataset without it",
            "?x a :C".into(),
            false,
            false,
        ),
        (
            "the alias",
            format!("GRAPH {ALIAS} {{ ?x a :C }}"),
            false,
            true,
        ),
        (
            "a graph in the alias",
            format!("GRAPH {ALIAS} {{ GRAPH :g {{ ?x a :C }} }}"),
            true,
            false,
        ),
        // A run enters a named graph only where the store holds it.
        (
            "the alias in a named graph",
            format!("GRAPH :g {{ GRAPH {ALIAS} {{ ?x a :C }} }}"),
            true,
            false,
        ),
        (
            "the alias in a variable graph",
            format!("GRAPH ?g {{ GRAPH {ALIAS} {{ ?x a :C }} }}"),
            true,
            false,
        ),
        (
            "the alias in SERVICE",
            format!(
                "GRAPH :g {{ ?x a :C }} SERVICE <http://example.com/s> {{ GRAPH {ALIAS} {{ ?x a :D }} }}"
            ),
            true,
            false,
        ),
        (
            "a variable graph",
            "GRAPH ?g { ?x a :C }".into(),
            true,
            false,
        ),
        (
            "a subquery in a named graph",
            "GRAPH :g { { SELECT ?x WHERE { ?x a :C } } }".into(),
            true,
            false,
        ),
        (
            "EXISTS at the top",
            "GRAPH :g { ?x a :C } FILTER EXISTS { ?x a :D }".into(),
            true,
            true,
        ),
        (
            "NOT EXISTS at the top",
            "GRAPH :g { ?x a :C } FILTER NOT EXISTS { ?x a :D }".into(),
            true,
            true,
        ),
        (
            "MINUS at the top",
            "GRAPH :g { ?x a :C } MINUS { ?x a :D }".into(),
            true,
            true,
        ),
        (
            "a path at the top",
            "GRAPH :g { ?x a :C } ?x :p+ ?y".into(),
            true,
            true,
        ),
        (
            "a path in a named graph",
            "GRAPH :g { ?x :p+ ?y }".into(),
            true,
            false,
        ),
    ];
    let mut wrong = Vec::new();
    for (what, body, from_store, reads) in &rows {
        let reach = reach_of(body, *from_store);
        // Each row's both answers, for a run that compares them across a change.
        println!(
            "REACH | {what} | from the store {from_store} | surely {} | maybe {}",
            reach.surely, reach.maybe
        );
        if reach.surely != *reads {
            wrong.push(format!(
                "{what} ({body}, from the store {from_store}): expected {reads}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
