//! Under `owl2-dl`, a read whose dataset (`FROM`) leaves out the store's default graph, where
//! the inferred statements are kept: what each reader is told, with the bounds' view of the
//! revision not built (the request's time was up first) and built, and inside a transaction.

use std::sync::Arc;
use std::time::Instant;

use nrese_sparql::GraphAccess;
use nrese_store::{
    CancellationToken, MutationPipeline, ReadScope, SparqlQueryRequest, StatementOp,
    StatementsRequest, StoreService,
};

use super::{PREFIXES, insert, pipeline};

const EX: &str = "http://example.com/";

/// The reason a read whose dataset leaves out the store's default graph is told.
const OMITTED: &str = "this read's dataset leaves out the store's default graph from its \
                       default graph, where inferred statements are stored; default-graph \
                       patterns see only the selected graphs' asserted statements";

/// The beginning of the reason a read is told when its time was up before the bounds' view.
const TIME_UP: &str = "the request's time was up";

/// What a read without the bounds' view answers over, where it reads the closure.
const OVER_THE_CLOSURE: &str = "answers over the RL closure";

/// The pending reason's end for a read of the committed closure, and for one leaving it out.
const PENDING_CLOSURE: &str =
    "aren't reasoned over before the commit (the committed closure, no DL bounds)";
const PENDING_NO_BOUNDS: &str = "aren't reasoned over before the commit (no DL bounds)";

/// `:tom a :Animal` follows from `:g1`'s axiom and `:g2`'s fact, into the default graph.
fn store() -> MutationPipeline {
    let dl = pipeline();
    insert(
        &dl,
        "GRAPH :g1 { :Cat rdfs:subClassOf :Animal } GRAPH :g2 { :tom a :Cat }",
    )
    .expect("data");
    dl
}

/// The `NRESE-Completeness` header `scope` is told for `query` (over [`PREFIXES`]), its
/// request's time up from the start where `time_up`; a refusal as `refused: …`.
fn told(store: &StoreService, scope: &ReadScope, query: &str, time_up: bool) -> String {
    let mut request = SparqlQueryRequest::new(format!("{PREFIXES}{query}"), scope.clone());
    if time_up {
        request.deadline = Some(Instant::now());
    }
    match store.execute_query(&request) {
        Ok(result) => result
            .completeness
            .map_or_else(|| "none".to_owned(), |status| status.header()),
        Err(error) => format!("refused: {error}"),
    }
}

const EVERY: &str = "SELECT ?x WHERE { ?x a :Animal }";
const FROM_G2: &str = "SELECT ?x FROM :g2 WHERE { ?x a :Animal }";

/// Spec: under `owl2-dl`, a reader of every graph whose `FROM` leaves out the store's default
/// graph is told `sound-only` with the reason that names the omitted default graph, with the
/// bounds' view of the revision built and without it; without it, beside the reason it has
/// none (the request's time was up), which isn't replaced, and which says nothing of an RL
/// closure the read doesn't reach. A reader of some graphs never
/// reads the bounds and is told `not-certified` both times: under `owl2-dl` its status is
/// withheld, as every graph's axioms decide it. Every read here has its time up from the
/// start; a read with time to wait builds the view between the two rounds, and a read of
/// every graph without a dataset proves which round had it.
#[test]
fn a_read_leaving_out_the_default_graph_is_told_so_with_the_bounds_and_without() {
    let dl = store();
    let store = dl.store();
    let reader = ReadScope::Graphs(Arc::new(GraphAccess {
        graphs: vec![format!("{EX}g1"), format!("{EX}g2")],
        default_graph: true,
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }));
    let mut seen = Vec::new();
    for built in [false, true] {
        if built {
            told(store, &ReadScope::All, EVERY, false);
        }
        let probe = told(store, &ReadScope::All, EVERY, true);
        let all = told(store, &ReadScope::All, FROM_G2, true);
        let some = told(store, &reader, FROM_G2, true);
        println!("DATASET built={built} probe: {probe}");
        println!("DATASET built={built} every graph, FROM :g2: {all}");
        println!("DATASET built={built} some graphs, FROM :g2: {some}");
        seen.push((built, probe, all, some));
    }
    let (_, probe_unbuilt, _, _) = &seen[0];
    let (_, probe_built, _, _) = &seen[1];
    assert!(
        probe_unbuilt.contains(TIME_UP) && probe_built == "complete; regime=owl2-dl",
        "setup: the view was there in the first round, or not in the second: {seen:#?}"
    );
    for (built, _, all, some) in &seen {
        assert!(
            all.starts_with("sound-only; regime=owl2-dl;")
                && all.contains(OMITTED)
                && all.contains(TIME_UP) != *built
                && !all.contains(OVER_THE_CLOSURE),
            "every graph, built={built}: {all}"
        );
        assert_eq!(some, "not-certified", "some graphs, built={built}");
    }
}

/// Spec: a read whose `FROM` leaves out the store's default graph but that reads it by
/// `GRAPH` under another store's name for it reads the closure: without the bounds' view it
/// is told why (the request's time was up) and that it answers over the RL closure, and
/// nothing of an omitted default graph.
#[test]
fn a_read_of_the_default_graph_by_graph_keeps_the_fallbacks_reason() {
    let dl = store();
    let query = "SELECT ?x FROM :g2 WHERE { GRAPH <urn:x-arq:DefaultGraph> { ?x a :Animal } }";
    let header = told(dl.store(), &ReadScope::All, query, true);
    println!("DATASET alias, no view: {header}");
    assert!(
        header.starts_with("sound-only; regime=owl2-dl;")
            && header.contains(TIME_UP)
            && header.contains(OVER_THE_CLOSURE)
            && !header.contains(OMITTED),
        "{header}"
    );
}

/// A read by a variable graph that its dataset (`FROM NAMED :g2`) binds only to `:g2`: it
/// never reaches the store's default graph.
const BY_VARIABLE: &str = "SELECT ?x FROM :g2 FROM NAMED :g2 WHERE { GRAPH ?g { ?x a :Animal } }";

/// The end of the fallback's cause for a read that may leave the RL closure out.
const NOT_CHECKED: &str = ": not checked against the bounds";

/// Spec: a read that may reach the store's default graph only by a variable graph
/// (`GRAPH ?g`) isn't told it answers over the RL closure, which it may not read: without the
/// bounds' view it is told why (the request's time was up) and that its answers aren't
/// checked against the bounds.
#[test]
fn a_read_by_a_variable_graph_names_no_rl_closure() {
    let dl = store();
    let header = told(dl.store(), &ReadScope::All, BY_VARIABLE, true);
    println!("DATASET variable graph, no view: {header}");
    assert!(
        header.starts_with("sound-only; regime=owl2-dl;")
            && header.contains(TIME_UP)
            && header.contains(NOT_CHECKED)
            && !header.contains(OVER_THE_CLOSURE),
        "{header}"
    );
}

/// A read of one named graph alone, its dataset the store's own: every pattern is under
/// `GRAPH :g2`, so it never reads the store's default graph, where the inferred statements
/// are.
const NAMED_GRAPH_ONLY: &str = "SELECT ?x WHERE { GRAPH :g2 { ?x a :Animal } }";

/// Spec: a read whose patterns all read a named graph other than the store's default graph
/// doesn't read the RL closure, so it isn't told it answers over it: without the bounds' view
/// it is told why (the request's time was up) and that its answers aren't checked against
/// the bounds.
#[test]
fn a_read_of_a_named_graph_alone_names_no_rl_closure() {
    let dl = store();
    let header = told(dl.store(), &ReadScope::All, NAMED_GRAPH_ONLY, true);
    println!("DATASET named graph alone, no view: {header}");
    assert!(
        header.starts_with("sound-only; regime=owl2-dl;") && header.contains(TIME_UP),
        "setup: the read had no bounds' view: {header}"
    );
    assert!(
        header.contains(NOT_CHECKED) && !header.contains(OVER_THE_CLOSURE),
        "{header}"
    );
}

/// A read whose dataset leaves out the store's default graph (its `FROM` names one named
/// graph), with a default-graph pattern beside a variable graph its dataset binds only to
/// that same named graph: `GRAPH ?g` ranges over named graphs, never the store's default graph.
const MIXED: &str = "SELECT ?x FROM :g2 FROM NAMED :g2 \
                     WHERE { ?x a :Cat . GRAPH ?g { ?x a :Animal } }";

/// Spec: a read whose dataset leaves out the store's default graph is told so, though it
/// also reads by a variable graph: no named graph a request may name is the store's default
/// graph, so `GRAPH ?g` never brings it back.
#[test]
fn a_mixed_read_by_a_variable_graph_keeps_the_omission_reason() {
    let dl = store();
    let header = told(dl.store(), &ReadScope::All, MIXED, true);
    println!("DATASET mixed, no view: {header}");
    assert!(
        header.starts_with("sound-only; regime=owl2-dl;") && header.contains(TIME_UP),
        "setup: the read had no bounds' view: {header}"
    );
    assert!(header.contains(OMITTED), "{header}");
}

/// A pun the rules read otherwise than the DL semantics does: the store's ontology is marked.
const PUN: &str = ":Dog a owl:Class , :Species ; owl:sameAs :Canis . :rex a :Dog , :Animal .";

/// The mark's reason for [`PUN`]'s name.
const PUNNED: &str = "is a class or property name and an individual equal to another";

/// [`store`] with [`PUN`].
fn marked() -> MutationPipeline {
    let dl = store();
    insert(&dl, PUN).expect("a pun the rules read otherwise");
    dl
}

/// The whole header of a read without the bounds' view (the request's time was up) that
/// may not read the RL closure, with no other reason.
const NO_VIEW_NOT_CHECKED: &str = "sound-only; regime=owl2-dl; reasons=\"dl: the request's \
                                   time was up before the bounds' view of this revision was \
                                   built: not checked against the bounds\"";

/// Spec (the store's mark: what the RL rules found may not be entailed under the DL semantics,
/// and the answers are read from their closure): the rules' inferred statements are in the
/// store's default graph alone, so a read of a named graph alone reads none of them and isn't
/// told the mark, where a read of the default graph on such a store is. Each read is the first
/// on a store of its own with its time up, so it is told the fallback's status, never the
/// bounds' view's.
#[test]
fn a_read_of_a_named_graph_alone_is_not_marked_for_the_rules_reading() {
    let default = told(marked().store(), &ReadScope::All, EVERY, true);
    println!("DATASET marked store, the default graph, no view: {default}");
    assert!(
        default.starts_with("unsound; regime=owl2-dl;") && default.contains(TIME_UP),
        "setup: the store's ontology is marked without the view: {default}"
    );
    let named = told(marked().store(), &ReadScope::All, NAMED_GRAPH_ONLY, true);
    println!("DATASET marked store, a named graph alone, no view: {named}");
    assert_eq!(named, NO_VIEW_NOT_CHECKED);
}

/// Spec (the store's evaluation of `GRAPH ?g`: it ranges over the dataset's named graphs, and
/// no named graph a request may name is the store's default graph, even by another store's
/// name for it): a variable graph bound to that name by the dataset, by `VALUES` before or
/// after the pattern, or by `BIND`, reads nothing of the store's default graph, and the read
/// isn't told it answers over the RL closure; a dataset that leaves the default graph out
/// keeps its reason. It guards the premise the walk in `dl::query::analysis` rests on, a
/// variable graph never being a read of the default graph, and holds before the walk too.
#[test]
fn a_variable_graph_bound_to_the_default_graphs_alias_reads_none_of_it() {
    let alias = "<urn:x-arq:DefaultGraph>";
    let reads = "GRAPH ?g { ?x a :Animal }";
    let cases = [
        (
            "the dataset's named graphs",
            format!("SELECT ?x FROM NAMED {alias} WHERE {{ {reads} }}"),
            true,
        ),
        (
            "VALUES before",
            format!("SELECT ?x WHERE {{ VALUES ?g {{ {alias} }} {reads} }}"),
            false,
        ),
        (
            "VALUES after",
            format!("SELECT ?x WHERE {{ {reads} }} VALUES ?g {{ {alias} }}"),
            false,
        ),
        (
            "BIND",
            format!("SELECT ?x WHERE {{ BIND({alias} AS ?g) {reads} }}"),
            false,
        ),
    ];
    let mut wrong = Vec::new();
    for (what, query, omits) in &cases {
        // Each on a store of its own, told before any read builds the bounds' view: a read
        // with its time up is then told the fallback's status, never the view's.
        let dl = store();
        insert(&dl, ":rex a :Animal .").expect("a fact in the default graph alone");
        let header = told(dl.store(), &ReadScope::All, query, true);
        println!("DATASET alias by {what}, no view: {header}");
        let request = SparqlQueryRequest::all(format!("{PREFIXES}{query}"));
        let result = dl.store().execute_query(&request).expect("query");
        let rows = String::from_utf8(result.payload).expect("utf8");
        println!("DATASET alias by {what}: {rows}");
        assert!(
            !rows.contains(&format!("{EX}tom")) && !rows.contains(&format!("{EX}rex")),
            "premise: {what} read the store's default graph: {rows}"
        );
        let agrees = header.starts_with("sound-only; regime=owl2-dl;")
            && header.contains(TIME_UP)
            && header.contains(NOT_CHECKED)
            && !header.contains(OVER_THE_CLOSURE)
            && (!omits || header.contains(OMITTED));
        if !agrees {
            wrong.push(format!("{what}: {header}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The `NRESE-Completeness` header of `query` (over [`PREFIXES`]) read inside a transaction
/// with one operation pending, an unrelated addition.
fn pending(store: &StoreService, query: &str) -> String {
    let prepared = store
        .prepare_query(&SparqlQueryRequest::all(format!("{PREFIXES}{query}")))
        .expect("prepared");
    let ops = vec![StatementOp::Add {
        data: nrese_store::RdfPayload {
            payload: b"<http://example.com/kit> <http://example.com/note> \"k\" ."
                .to_vec()
                .into(),
            format: nrese_store::GraphResultFormat::NTriples,
            base_iri: None,
        },
        contexts: Vec::new(),
    }];
    let (mut out, mut status) = (Vec::new(), None);
    store
        .run_query_pending_reporting(
            &StatementsRequest::new(ops),
            &prepared,
            &CancellationToken::new(),
            &mut out,
            |s, _| {
                status = s;
                None
            },
        )
        .expect("answered");
    status.map_or_else(|| "none".to_owned(), |s| s.header())
}

/// Spec: inside a transaction, a read whose `FROM` leaves out the store's default graph is
/// told that its pending operations aren't reasoned over and that it has no DL bounds, and
/// that it leaves out the default graph; nothing of a committed closure it doesn't read.
#[test]
fn a_pending_read_leaving_out_the_default_graph_names_no_committed_closure() {
    let dl = store();
    let header = pending(dl.store(), FROM_G2);
    println!("DATASET pending: {header}");
    assert!(
        header.contains(PENDING_NO_BOUNDS)
            && header.contains(OMITTED)
            && !header.contains("committed closure"),
        "{header}"
    );
}

/// Spec: inside a transaction, a read whose `FROM` leaves out the store's default graph but
/// that reads it by `GRAPH` under another store's name for it is told that its pending
/// operations aren't reasoned over, over the committed closure, with no DL bounds.
#[test]
fn a_pending_read_of_the_default_graph_by_graph_keeps_the_pending_cause() {
    let dl = store();
    let query = "SELECT ?x FROM :g2 WHERE { GRAPH <urn:x-arq:DefaultGraph> { ?x a :Animal } }";
    let header = pending(dl.store(), query);
    println!("DATASET pending alias: {header}");
    assert!(header.contains(PENDING_CLOSURE), "{header}");
}

/// Spec: inside a transaction, a read that may reach the store's default graph only by a
/// variable graph (`GRAPH ?g`) is told that its pending operations aren't reasoned over and
/// that it has no DL bounds; nothing of a committed closure it may not read.
#[test]
fn a_pending_read_by_a_variable_graph_names_no_committed_closure() {
    let dl = store();
    let header = pending(dl.store(), BY_VARIABLE);
    println!("DATASET pending variable graph: {header}");
    assert!(
        header.contains(PENDING_NO_BOUNDS) && !header.contains("committed closure"),
        "{header}"
    );
}

/// Another store's name for the store's default graph (`nrese_sparql::compat`).
const ALIAS: &str = "<urn:x-arq:DefaultGraph>";

/// The header and the rows of `query` (over [`PREFIXES`]) for a reader of every graph, its
/// request's time up from the start where `time_up`: the rows the status was told for.
fn told_with_rows(store: &StoreService, query: &str, time_up: bool) -> (String, String) {
    let mut request = SparqlQueryRequest::all(format!("{PREFIXES}{query}"));
    if time_up {
        request.deadline = Some(Instant::now());
    }
    let result = store.execute_query(&request).expect("query");
    let header = result
        .completeness
        .map_or_else(|| "none".to_owned(), |status| status.header());
    (header, String::from_utf8(result.payload).expect("utf8"))
}

/// Reads by a variable graph whose value an outer solution puts in, naming the store's default
/// graph by [`ALIAS`], each with what its rows hold where it reads that graph: on `LATERAL`'s
/// right, which mentions `?g`; and in an `EXISTS` whose pattern also reads an outer value it
/// doesn't bind (`?o`), which the store evaluates by putting each row's values in, not as a
/// join with the pattern's rows.
fn outer_values(dataset: &str) -> [(&'static str, String, String); 2] {
    [
        (
            "LATERAL",
            format!(
                "SELECT ?x {dataset}WHERE {{ VALUES ?g {{ {ALIAS} }} \
                 LATERAL {{ GRAPH ?g {{ ?x a :Animal }} }} }}"
            ),
            format!("{EX}rex"),
        ),
        (
            "EXISTS",
            format!(
                "SELECT ?g {dataset}WHERE {{ VALUES (?g ?o) {{ ({ALIAS} :o) }} \
                 FILTER EXISTS {{ GRAPH ?g {{ :rex a :Animal }} BIND(?o AS ?h) }} }}"
            ),
            "urn:x-arq:DefaultGraph".to_owned(),
        ),
    ]
}

/// Spec (SPARQL's `LATERAL` and `EXISTS`: the outer solution's values are put
/// in place of its variables, `GRAPH ?g` among them, and the store reads a graph named by
/// another store's name for its default graph as that graph): such a read may read the store's
/// default graph, where the closure is, though its dataset leaves that graph out. So it isn't
/// told its dataset leaves the closure out; without the bounds' view it is told why (the
/// request's time was up) and that its answers aren't checked against the bounds. Each read is
/// the first on a store of its own, its time up; its rows show it read the default graph.
#[test]
fn a_variable_graph_an_outer_value_names_the_default_graph_by_may_read_it() {
    let mut wrong = Vec::new();
    for (what, query, read) in outer_values("FROM :g2 ") {
        let dl = store();
        insert(&dl, ":rex a :Animal .").expect("a fact in the default graph alone");
        let (header, rows) = told_with_rows(dl.store(), &query, true);
        println!("DATASET outer value by {what}, no view: {header}");
        println!("DATASET outer value by {what}: {rows}");
        assert!(
            rows.contains(&read),
            "premise: {what} reads the store's default graph: {rows}"
        );
        // `LATERAL` and `EXISTS` over answers that may be missing are unsound by themselves.
        let agrees =
            header.contains(TIME_UP) && header.contains(NOT_CHECKED) && !header.contains(OMITTED);
        if !agrees {
            wrong.push(format!("{what}: {header}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (the store's mark, as for a read of the default graph): a read that may read the
/// store's default graph by a variable graph an outer value names it by reads the rules'
/// conclusions there, so on a store whose ontology the rules read otherwise it is told the
/// mark. Each read is the first on a store of its own, its time up; its rows show it read the
/// default graph.
#[test]
fn a_variable_graph_an_outer_value_names_the_default_graph_by_keeps_the_mark() {
    let mut wrong = Vec::new();
    for (what, query, read) in outer_values("") {
        let (header, rows) = told_with_rows(marked().store(), &query, true);
        println!("DATASET marked store, outer value by {what}, no view: {header}");
        println!("DATASET marked store, outer value by {what}: {rows}");
        assert!(
            rows.contains(&read),
            "premise: {what} reads the store's default graph: {rows}"
        );
        // `LATERAL` and `EXISTS` are unsound without the mark: its reason tells.
        if !header.contains(PUNNED) {
            wrong.push(format!("{what}: {header}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// [`marked`] answering over canonical equality, the default graph's other name the
/// representative of `:g`'s class: it is named first, so it has the smaller id.
fn marked_canonical() -> MutationPipeline {
    let dl = super::pipeline_of(nrese_store::StoreConfig {
        equality_compact: true,
        equality_canonical_answers: true,
        ..crate::support::in_memory_store_config()
    });
    insert(&dl, &format!("{ALIAS} rdfs:label \"the default graph\" ."))
        .expect("the default graph's other name, first");
    insert(&dl, &format!(":g owl:sameAs {ALIAS} . {PUN}")).expect("its class and the pun");
    dl
}

/// Spec (canonical equality answers: a term the query names stands for its class and is read
/// by its representative, a graph's name too; the store reads a graph named by another store's
/// name for its default graph as that graph): under canonical equality, a named graph whose
/// class's representative is that name reads the store's default graph, where the rules'
/// conclusions are, so on a store whose ontology the rules read otherwise it is told the mark.
/// The read is the first on its store, its time up; its rows show it read the default graph.
#[test]
fn a_named_graph_canonical_equality_reads_as_the_default_graph_keeps_the_mark() {
    let dl = marked_canonical();
    let (header, rows) = told_with_rows(dl.store(), BY_G, true);
    println!("DATASET canonical, a named graph, no view: {header}");
    println!("DATASET canonical, a named graph: {rows}");
    assert!(
        rows.contains(&format!("{EX}rex")),
        "premise: the graph reads the store's default graph: {rows}"
    );
    assert!(header.starts_with("unsound; regime=owl2-dl;"), "{header}");
}

/// A read of the named graph `:g` alone.
const BY_G: &str = "SELECT ?x WHERE { GRAPH :g { ?x a :Animal } }";

/// The header and the rows `store` tells for `prepared` through its entry point for a prepared
/// query, whichever store prepared it.
fn run_prepared(store: &StoreService, prepared: &nrese_store::PreparedQuery) -> (String, String) {
    let mut rows = Vec::new();
    let mut header = "none".to_owned();
    store
        .run_query_reporting(
            prepared,
            &CancellationToken::new(),
            &mut rows,
            |claim, _| {
                if let Some(claim) = claim {
                    header = claim.header();
                }
                None
            },
        )
        .expect("run");
    (header, String::from_utf8(rows).expect("utf8"))
}

/// Spec (as for [`a_named_graph_canonical_equality_reads_as_the_default_graph_keeps_the_mark`];
/// what a read is told is the store's it runs on): one prepared read, run first on a store
/// without canonical equality and then on the marked store with it, where its named graph
/// reads the default graph, is told the mark there. Its time is up from the start, so each
/// run is told the fallback's status; its rows on the second store show it read the default
/// graph.
#[test]
fn a_prepared_read_run_again_on_a_canonical_store_keeps_the_mark() {
    let plain = store();
    let mut request = SparqlQueryRequest::all(format!("{PREFIXES}{BY_G}"));
    request.deadline = Some(Instant::now());
    let prepared = plain.store().prepare_query(&request).expect("prepared");
    let (first, _) = run_prepared(plain.store(), &prepared);
    println!("DATASET a prepared read, a store without canonical equality: {first}");
    assert!(
        first.starts_with("sound-only; regime=owl2-dl;") && first.contains(TIME_UP),
        "setup: the first store tells the fallback's status: {first}"
    );
    let canonical = marked_canonical();
    let (header, rows) = run_prepared(canonical.store(), &prepared);
    println!("DATASET the same prepared read, the canonical marked store: {header}");
    println!("DATASET the same prepared read, its rows there: {rows}");
    assert!(
        rows.contains(&format!("{EX}rex")),
        "premise: the graph reads the store's default graph: {rows}"
    );
    assert!(header.starts_with("unsound; regime=owl2-dl;"), "{header}");
}

/// A store answering over canonical equality whose named graph `:g` (`:cat a :Animal`), named
/// first, represents the class it shares with the default graph's other name; `:rex a :Animal`
/// in the default graph.
fn canonical_named_first() -> MutationPipeline {
    let dl = super::pipeline_of(nrese_store::StoreConfig {
        equality_compact: true,
        equality_canonical_answers: true,
        ..crate::support::in_memory_store_config()
    });
    insert(&dl, "GRAPH :g { :cat a :Animal }").expect("the named graph, first");
    insert(&dl, &format!(":g owl:sameAs {ALIAS} . :rex a :Animal ."))
        .expect("its class and a fact in the default graph");
    dl
}

/// Spec (canonical equality answers: a graph's name stands for its class and is read by its
/// representative, another store's name for the default graph too): where a named graph
/// represents that name's class, a `GRAPH` by that name reads the named graph, none of the
/// store's default graph, so the read isn't told it answers over the RL closure; without the
/// bounds' view it is told why and that its answers aren't checked against the bounds. The
/// read is the first on its store, its time up; its rows show which graph it read.
#[test]
fn the_default_graphs_other_name_canonical_equality_reads_as_a_named_graph_names_no_closure() {
    let query = format!("SELECT ?x WHERE {{ GRAPH {ALIAS} {{ ?x a :Animal }} }}");
    let (header, rows) = told_with_rows(canonical_named_first().store(), &query, true);
    println!("DATASET canonical, the alias as a named graph, no view: {header}");
    println!("DATASET canonical, the alias as a named graph: {rows}");
    assert!(
        rows.contains(&format!("{EX}cat")) && !rows.contains(&format!("{EX}rex")),
        "premise: the read reads the named graph, not the default graph: {rows}"
    );
    assert!(
        header.starts_with("sound-only; regime=owl2-dl;")
            && header.contains(TIME_UP)
            && header.contains(NOT_CHECKED)
            && !header.contains(OVER_THE_CLOSURE),
        "{header}"
    );
}

/// Spec (SPARQL's datasets: a `FROM` without `FROM NAMED` gives the dataset no named graph,
/// and `GRAPH ?g` ranges over the dataset's named graphs): a variable graph over none enters
/// nothing, so a `GRAPH` naming the store's default graph inside it reads none of it; the
/// read isn't told it answers over the RL closure, and its dataset that leaves the default
/// graph out keeps its reason. The read is the first on its store, its time up; its rows show
/// it read none of the default graph.
#[test]
fn a_variable_graph_over_no_named_graph_reads_nothing_inside_it() {
    let dl = store();
    insert(&dl, ":rex a :Animal .").expect("a fact in the default graph alone");
    let query =
        format!("SELECT ?x FROM :g2 WHERE {{ GRAPH ?g {{ GRAPH {ALIAS} {{ ?x a :Animal }} }} }}");
    let (header, rows) = told_with_rows(dl.store(), &query, true);
    println!("DATASET a variable graph over none around the default graph, no view: {header}");
    println!("DATASET a variable graph over none around the default graph: {rows}");
    assert!(
        !rows.contains(&format!("{EX}rex")) && !rows.contains(&format!("{EX}tom")),
        "premise: the read reads none of the store's default graph: {rows}"
    );
    assert!(
        header.starts_with("sound-only; regime=owl2-dl;")
            && header.contains(TIME_UP)
            && header.contains(NOT_CHECKED)
            && header.contains(OMITTED)
            && !header.contains(OVER_THE_CLOSURE),
        "{header}"
    );
}

/// Spec (SPARQL's datasets: `GRAPH <g>` reads a named graph of the dataset; the store reads
/// nothing under one its dataset doesn't list, whatever is inside): a `GRAPH` naming the
/// store's default graph inside a named graph the dataset (`FROM NAMED :g2`) leaves out reads
/// none of it, so the read isn't told it answers over the RL closure, and a dataset that
/// leaves the default graph out keeps its reason. The read is the first on its store, its time
/// up; its rows show it read none of the default graph.
#[test]
fn a_graph_the_dataset_leaves_out_reads_nothing_inside_it() {
    let dl = store();
    insert(&dl, ":rex a :Animal .").expect("a fact in the default graph alone");
    let query = format!(
        "SELECT ?x FROM :g2 FROM NAMED :g2 WHERE {{ GRAPH :g1 {{ GRAPH {ALIAS} {{ ?x a :Animal }} }} }}"
    );
    let (header, rows) = told_with_rows(dl.store(), &query, true);
    println!("DATASET a left-out graph around the default graph, no view: {header}");
    println!("DATASET a left-out graph around the default graph: {rows}");
    assert!(
        !rows.contains(&format!("{EX}rex")) && !rows.contains(&format!("{EX}tom")),
        "premise: the read reads none of the store's default graph: {rows}"
    );
    assert!(
        header.starts_with("sound-only; regime=owl2-dl;")
            && header.contains(TIME_UP)
            && header.contains(NOT_CHECKED)
            && header.contains(OMITTED)
            && !header.contains(OVER_THE_CLOSURE),
        "{header}"
    );
}

/// Spec (SPARQL's `DESCRIBE`: the description of a resource is read from the dataset; the
/// store describes a resource by its statements in the dataset's default graph): a `DESCRIBE`
/// with no pattern reads the store's default graph, where the closure is, so without the
/// bounds' view it is told why (the request's time was up) and that it answers over the RL
/// closure. The read is the first on its store, its time up; its description shows it read
/// the closure.
#[test]
fn a_describe_without_a_pattern_reads_the_closure() {
    let dl = store();
    let (header, described) = told_with_rows(dl.store(), "DESCRIBE :tom", true);
    println!("DATASET describe, no view: {header}");
    println!("DATASET describe: {described}");
    assert!(
        described.contains(&format!("{EX}Animal")),
        "premise: the description holds the inferred type: {described}"
    );
    assert!(
        header.starts_with("sound-only; regime=owl2-dl;")
            && header.contains(TIME_UP)
            && header.contains(OVER_THE_CLOSURE)
            && !header.contains(NOT_CHECKED),
        "{header}"
    );
}

/// The reason a read of the inferred statements alone is told where it reads the closure, and
/// where it may not.
const CLOSURE_ALONE: &str = "a read of the rules' closure alone, without the DL bounds; \
                             certain answers under OWL 2 DL may be missing";
const NO_BOUNDS: &str = "a read without the DL bounds; certain answers under OWL 2 DL may be \
                         missing";

/// Spec (a read of the inferred statements alone, `FROM <http://www.ontotext.com/implicit>`,
/// never has the DL bounds, and its status names the rules' closure as what it reads): the
/// closure is in the store's default graph alone, so such a read of a named graph alone isn't
/// told it reads the closure alone; it is told `sound-only` and that it has no DL bounds, as a
/// read of the default graph is told it reads the closure.
#[test]
fn an_inferred_only_read_of_a_named_graph_alone_names_no_closure() {
    let dl = store();
    let implicit = |body: &str| {
        format!("SELECT ?x FROM <http://www.ontotext.com/implicit> WHERE {{ {body} }}")
    };
    let every = told(
        dl.store(),
        &ReadScope::All,
        &implicit("?x a :Animal"),
        false,
    );
    println!("DATASET inferred alone, the default graph: {every}");
    assert!(
        every.starts_with("sound-only; regime=owl2-dl;") && every.contains(CLOSURE_ALONE),
        "guard: a read of the default graph reads the closure: {every}"
    );
    let named = told(
        dl.store(),
        &ReadScope::All,
        &implicit("GRAPH :g2 { ?x a :Animal }"),
        false,
    );
    println!("DATASET inferred alone, a named graph alone: {named}");
    assert!(
        named.starts_with("sound-only; regime=owl2-dl;")
            && named.contains(NO_BOUNDS)
            && !named.contains("closure alone"),
        "{named}"
    );
}
