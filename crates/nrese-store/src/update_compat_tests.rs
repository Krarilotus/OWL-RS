//! Spec: an update's `WHERE` is read as a query's (`nrese_sparql::compat`, module docs): a
//! `HAVING` on a `SELECT` alias reads the alias as the expression it names, Blazegraph's
//! query hints are dropped, and what the rewrite builds is charged as a query's is. The same
//! text inserts, through an update, the rows it answers as a query.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use crate::{MutationError, MutationPipeline, StoreConfig, StoreError, StoreService};

/// A writer to a store of `total_query_memory_bytes` (zero: unlimited) whose subjects each
/// have edges of several verbs to subjects of the store.
fn writer(total_query_memory_bytes: usize) -> MutationPipeline {
    let store = StoreService::new(StoreConfig {
        total_query_memory_bytes,
        query_cache_bytes: 0,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
    let writer = MutationPipeline::new(Arc::new(store), Arc::new(reasoner));
    let edges: String = (0..5)
        .flat_map(|s| {
            (0..7).map(move |p| {
                format!(
                    "<http://e/s{s}> <http://e/p{p}> <http://e/s{}> . ",
                    (s + p) % 5
                )
            })
        })
        .collect();
    writer
        .execute_update_str(&format!("INSERT DATA {{ {edges}}}"))
        .expect("setup: the data");
    writer
}

/// The subjects `query`'s answer names, sorted.
fn subjects(writer: &MutationPipeline, query: &str) -> Result<Vec<String>, StoreError> {
    let answer = writer.store().execute_query_str(query)?;
    let text = String::from_utf8(answer.payload).unwrap();
    let mut subjects: Vec<String> = text
        .match_indices("http://e/s")
        .map(|(at, _)| {
            let iri = |c: &char| c.is_ascii_alphanumeric() || ":/.".contains(*c);
            text[at..].chars().take_while(iri).collect()
        })
        .collect();
    subjects.sort();
    subjects.dedup();
    Ok(subjects)
}

/// What `INSERT { <marker> <http://e/r> ?s } WHERE { { pattern } }` inserted: the subjects
/// the marker names after it.
fn inserted(
    writer: &MutationPipeline,
    marker: &str,
    pattern: &str,
) -> Result<Vec<String>, MutationError> {
    let update = format!("INSERT {{ <{marker}> <http://e/r> ?s }} WHERE {{ {{ {pattern} }} }}");
    writer.execute_update_str(&update)?;
    Ok(subjects(
        writer,
        &format!("SELECT ?s WHERE {{ <{marker}> <http://e/r> ?s }}"),
    )
    .unwrap())
}

/// Each subject has edges of more than one object, so every group passes each `HAVING` below,
/// read as the module reads it; a hint is dropped. Each pattern answers every subject as a
/// query, and inserts them all through an update.
#[test]
fn an_update_s_where_reads_what_a_query_reads() {
    let writer = writer(0);
    let hint = "<http://www.bigdata.com/queryHints#Query> <http://www.bigdata.com/queryHints#optimizer> \"None\"";
    let cases = [
        (
            "no HAVING",
            "SELECT ?s WHERE { ?s <http://e/p0> ?o }".to_owned(),
        ),
        (
            "a HAVING on its aggregate",
            "SELECT ?s WHERE { ?s ?p ?o } GROUP BY ?s HAVING (COUNT(?o) > 1)".to_owned(),
        ),
        (
            "a HAVING on a plain alias",
            "SELECT ?s (COUNT(?o) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?s HAVING (?n > 1)".to_owned(),
        ),
        (
            "a HAVING on a drawing alias",
            "SELECT ?s (BNODE() AS ?b) WHERE { ?s ?p ?o } GROUP BY ?s HAVING (isBlank(?b))"
                .to_owned(),
        ),
        (
            "a Blazegraph hint",
            format!("SELECT ?s WHERE {{ ?s <http://e/p0> ?o . {hint} }}"),
        ),
    ];
    let all: Vec<String> = (0..5).map(|s| format!("http://e/s{s}")).collect();
    for (i, (name, pattern)) in cases.iter().enumerate() {
        let query = subjects(&writer, &format!("SELECT ?s WHERE {{ {{ {pattern} }} }}"));
        assert_eq!(query.unwrap(), all, "{name}: the query");
        let update = inserted(&writer, &format!("http://e/m{i}"), pattern);
        assert_eq!(update.unwrap(), all, "{name}: the update");
    }
}

/// Grouped queries `n` deep, each the next one's alias inside `EXISTS`, with a `HAVING` on
/// that alias and a trailing `VALUES` of the subject: each alias written out copies what is
/// in it.
fn nested_exists(n: usize) -> String {
    let one = "BIND(<http://e/s0> AS ?s)";
    let mut query = format!("SELECT ?s WHERE {{ {one} BIND(1 AS ?sum) }}");
    for i in 0..n {
        query = format!(
            "SELECT ?s (EXISTS {{ {query} }} AS ?e{i}) WHERE {{ {one} }} GROUP BY ?s HAVING (?e{i}) VALUES ?s {{ <http://e/s0> }}"
        );
    }
    query
}

/// Where the queries share a budget, the nested shape that a query is refused for memory is
/// refused for memory through an update's `WHERE` too, and inserts nothing: it is read the
/// same, and charged the same, never answered at once by reading it otherwise.
#[test]
fn an_update_s_where_is_refused_for_memory_where_a_query_is() {
    let writer = writer(64 << 20);
    let pattern = nested_exists(16);
    let query = subjects(&writer, &format!("SELECT ?s WHERE {{ {{ {pattern} }} }}"));
    let refused = query.expect_err("the query: answered");
    assert!(refused.is_memory_limit(), "the query: {refused}");
    let update = inserted(&writer, "http://e/m", &pattern);
    let Err(MutationError::Store { source, .. }) = update else {
        panic!("the update: {update:?}")
    };
    assert!(source.is_memory_limit(), "the update: {source}");
    let marker = "SELECT ?s WHERE { <http://e/m> <http://e/r> ?s }";
    assert_eq!(subjects(&writer, marker).unwrap(), Vec::<String>::new());
}

/// An update whose template names many objects of one subject and verb, each a long IRI,
/// and whose `WHERE` matches nothing: its parse copies, and is charged, the subject and verb
/// for each object, many times its text.
fn a_long_template() -> String {
    let long = format!("<http://e/{}>", "a".repeat(4_096));
    let objects = vec!["1"; 2_000].join(", ");
    format!("INSERT {{ {long} {long} {objects} }} WHERE {{ FILTER(false) }}")
}

/// What an update's parse builds is charged for as long as the update lives: applying it
/// holds no more beyond its charge than its parse alone does (measured, so each run alone).
#[test]
fn an_update_s_parse_is_charged_while_the_update_lives() {
    use crate::query_executor::ParseCharge;
    use nrese_exec::measure::{alone, measure_within};
    if !alone() {
        return;
    }
    const SLACK: usize = 256 << 10;
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let text = a_long_template();
    let alone_memory = store.envelope(None);
    let ((), parse) = measure_within(&alone_memory, || {
        let charge: Arc<dyn nrese_rdf::charge::Charge> = ParseCharge::on(&alone_memory);
        let update = nrese_sparql::compat::parse_update_charged(
            &text,
            std::iter::empty(),
            Arc::clone(&charge),
        );
        drop(update.expect("the parse"));
    });
    let memory = store.envelope(None);
    let cancel = nrese_sparql::CancellationToken::new();
    let context = store.update_context(memory.clone(), &cancel);
    let mut tx = store.engine().transaction();
    let request = crate::SparqlUpdateRequest::new(text);
    let (applied, applying) = measure_within(&memory, || {
        let all = crate::Requester::all();
        crate::mutation::command::apply_sparql_update(&mut tx, &request, &all, &context)
    });
    applied.expect("the update");
    eprintln!("measured: beyond the charge: parse {parse}, applying {applying}");
    assert!(
        applying <= parse + SLACK,
        "{applying} bytes beyond the charge applying it, {parse} parsing it"
    );
}

/// A transaction's staged update is prepared for a read on it as its replay applies it,
/// within its own memory limit: one whose parse is past that limit, and past the budget the
/// requests share, is refused for its own limit, never as the server's memory being taken.
#[test]
fn a_staged_update_is_prepared_within_its_own_limit() {
    let store = StoreService::new(StoreConfig {
        total_query_memory_bytes: 1 << 20,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let objects = vec!["1"; 100_000].join(", ");
    let text = format!("INSERT DATA {{ <http://e/s> <http://e/p> {objects} }}");
    let mut staged = crate::SparqlUpdateRequest::new(text);
    staged.memory_limit = Some(256 << 10);
    let pending = crate::StatementsRequest::new(vec![crate::StatementOp::Update(staged)]);
    let ask = crate::SparqlQueryRequest::all("ASK {}");
    let prepared = store.prepare_query(&ask).unwrap();
    let cancel = nrese_sparql::CancellationToken::new();
    let read = store.run_query_pending(&pending, &prepared, &cancel, Vec::new());
    let refused = read.expect_err("the read: answered");
    let own = refused.is_memory_limit() && !refused.is_server_memory_limit();
    assert!(own, "{refused}");
}

/// A staged update's `WHERE`, read through its requester's own view, reads the pending state
/// as its requester's view shows it, and what that adds to the pending snapshot (the facts
/// the transaction asserts where the requester reads that its view showed as inferred) is
/// kept on the request's envelope with the snapshot, not on the update's own limit, which
/// holds its `WHERE` alone. A reader of the open graph sees many facts asserted only
/// in a secret graph, and derived there, as inferred; an earlier operation asserts them in
/// the open graph; then an update within a small limit of its own, whose `WHERE` matches
/// one statement, is done, its requester's view of the committed base made before.
#[test]
fn a_staged_update_s_view_of_the_pending_state_is_kept_on_the_request_s_envelope() {
    use nrese_reasoner::rulesets::Ruleset;
    const EX: &str = "http://example.com/";
    let store = StoreService::new(StoreConfig {
        process_memory_bytes: crate::ProcessMemory::Bytes(0),
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
    let writer = MutationPipeline::new(Arc::new(store), Arc::new(reasoner));
    let facts: String = (0..5_000)
        .map(|i| format!("ex:b{i} a ex:C0 , ex:C . "))
        .collect();
    writer
        .execute_update_str(&format!(
            "PREFIX ex: <{EX}> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA {{ ex:C0 rdfs:subClassOf ex:C . GRAPH ex:secret {{ {facts} }} }}"
        ))
        .expect("setup: the data");
    let store = writer.store();
    store.rematerialise(Ruleset::Owl2Rl).unwrap();
    store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
    let scope = crate::ReadScope::Graphs(Arc::new(nrese_sparql::GraphAccess {
        graphs: vec![format!("{EX}open")],
        default_graph: true,
        inferred: true,
        ..nrese_sparql::GraphAccess::default()
    }));
    let ask =
        crate::SparqlQueryRequest::new(format!("PREFIX ex: <{EX}> ASK {{ ex:b0 a ex:C }}"), scope);
    let prepared = store.prepare_query(&ask).unwrap();
    let cancel = nrese_sparql::CancellationToken::new();
    let mut seen = Vec::new();
    store
        .run_query(&prepared, &cancel, &mut seen)
        .expect("setup: the reader's view of the base");
    let seen = String::from_utf8(seen).unwrap();
    assert!(
        seen.contains("true"),
        "setup: b0 a C, inferred to the reader: {seen}"
    );
    let asserted: String = (0..5_000).map(|i| format!("ex:b{i} a ex:C . ")).collect();
    let transfer = crate::SparqlUpdateRequest::new(format!(
        "PREFIX ex: <{EX}> INSERT DATA {{ GRAPH ex:open {{ {asserted} }} }}"
    ));
    let mut limited = crate::SparqlUpdateRequest::new(format!(
        "PREFIX ex: <{EX}> INSERT {{ GRAPH ex:open {{ ex:m ex:r ?c }} }} WHERE {{ ex:b0 a ?c }}"
    ));
    limited.memory_limit = Some(64 << 10);
    let pending = crate::StatementsRequest::new(vec![
        crate::StatementOp::Update(transfer),
        crate::StatementOp::Update(limited),
    ]);
    let read = store.run_query_pending(&pending, &prepared, &cancel, Vec::new());
    read.unwrap_or_else(|error| panic!("the read: {error}"));
}

/// The pending state a `WHERE` reads after an earlier operation of its update is built and
/// kept on the request's envelope, as before the update's own limit held its `WHERE`: an
/// `ADD` of many statements, then an `INSERT … WHERE` that matches and stages nothing,
/// within a small limit of its own is done; and once it is, while its transaction lives,
/// the request's envelope holds the snapshot (it holds something, with nothing staged), and
/// the budget the requests share holds beyond that envelope no more than after the same
/// update without a limit (the budget too small for credits, so each charge is exact).
#[test]
fn a_where_after_a_transfer_reads_the_pending_state_on_the_request_s_envelope() {
    // What the shared budget holds beyond the request's envelope after the update, within
    // `limit`, and what the request's envelope holds.
    let outside = |limit: Option<usize>| {
        let writer = writer(64 << 20);
        let data: String = (0..20_000)
            .map(|i| format!("<http://e/n{i}> <http://e/p> <http://e/o> . "))
            .collect();
        writer
            .execute_update_str(&format!("INSERT DATA {{ {data}}}"))
            .expect("setup: the data");
        let store = writer.store();
        let shared = || store.query_memory().map_or(0, |(used, _, _)| used);
        let memory = store.envelope(None);
        let cancel = nrese_sparql::CancellationToken::new();
        let context = store.update_context(memory.clone(), &cancel);
        let mut tx = store.engine().transaction();
        let mut request = crate::SparqlUpdateRequest::new(
            "ADD DEFAULT TO <http://e/g> ; INSERT { <http://e/m> <http://e/r> ?o } WHERE { <http://e/none> <http://e/p> ?o }",
        );
        request.memory_limit = limit;
        let before = shared();
        let all = crate::Requester::all();
        let applied =
            crate::mutation::command::apply_sparql_update(&mut tx, &request, &all, &context);
        applied.unwrap_or_else(|error| panic!("within {limit:?}: {error}"));
        let kept = memory.used();
        let outside = shared().saturating_sub(before + kept);
        drop(tx);
        (outside, kept)
    };
    let (unlimited, kept) = outside(None);
    assert!(
        kept > 0,
        "without a limit, the request's envelope holds nothing"
    );
    let (limited, kept) = outside(Some(64 << 10));
    assert!(
        kept > 0,
        "within the limit, the request's envelope holds nothing"
    );
    assert!(
        limited <= unlimited,
        "{limited} bytes held beyond the request's envelope within the limit, {unlimited} without"
    );
}

/// An update's own memory limit is charged to the budget the requests share exactly, with no
/// credit taken there ahead of its charges: where the requests share a budget large enough
/// for credits, an envelope with a credit takes `AHEAD` at its first charge there
/// (`Envelope::new`). An update within a limit of its own whose parse and staging charge far
/// less, its request's envelope exact too, raises the most the shared budget held at once
/// above what it held before, and by less than that.
#[test]
fn an_update_s_own_limit_is_charged_to_the_shared_budget_exactly() {
    const AHEAD: usize = 32 << 10;
    let store = StoreService::new(StoreConfig {
        total_query_memory_bytes: 4 << 30,
        query_cache_bytes: 0,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let cancel = nrese_sparql::CancellationToken::new();
    let shared = (store
        .update_context(nrese_exec::Envelope::unlimited(), &cancel)
        .shared)
        .expect("the requests' budget");
    let memory = nrese_exec::Envelope::exact(None, Some(Arc::clone(&shared)));
    let context = store.update_context(memory, &cancel);
    let objects = (0..100)
        .map(|i| format!("e:o{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut request = crate::SparqlUpdateRequest::new(format!(
        "PREFIX e: <http://e/> INSERT DATA {{ e:s e:p {objects} }}"
    ));
    request.memory_limit = Some(1 << 20);
    let mut tx = store.engine().transaction();
    let (used, peak) = (shared.used(), shared.peak());
    let all = crate::Requester::all();
    crate::mutation::command::apply_sparql_update(&mut tx, &request, &all, &context)
        .expect("the update");
    let reached = shared.peak();
    assert!(
        reached > peak,
        "the update raised nothing: the most held was {peak} before, {reached} after"
    );
    assert!(
        reached - used < AHEAD,
        "{} bytes held at once above the {used} before",
        reached - used
    );
}

/// What the refusal of a `HAVING` whose aliases, written out, nest deeper than a parse allows
/// says (`nrese_sparql_syntax::SparqlSyntaxError::aliases_nested`).
const ALIASES_NESTED: &str = "SELECT aliases this HAVING names";

/// An update whose `HAVING` reads a chain of aliases past the parser's nesting, each the one
/// before plus one.
fn aliases_past_the_limit() -> String {
    let aliases: String = (1..200)
        .map(|i| format!(" (?a{} + 1 AS ?a{i})", i - 1))
        .collect();
    format!(
        "INSERT {{ <http://e/m> <http://e/r> ?g }} WHERE {{ {{ SELECT ?g (?g + 0 AS ?a0){aliases} WHERE {{ ?x <http://e/p0> ?g }} GROUP BY ?g HAVING (?a199 > 0) }} }}"
    )
}

/// A saved update is checked as its run reads it: one its run refuses for its `HAVING`'s
/// aliases is not saved, and the refusal says why.
#[test]
fn a_saved_update_is_refused_as_its_run_is() {
    let writer = writer(0);
    let update = aliases_past_the_limit();
    let run = writer
        .execute_update_str(&update)
        .expect_err("the run: applied");
    assert!(run.to_string().contains(ALIASES_NESTED), "the run: {run}");
    let control = crate::access::AccessControl::open((**writer.store()).clone(), "urn:nrese:");
    let alice = crate::access::Principal {
        user: Some("alice".to_owned()),
        ..Default::default()
    };
    let draft = crate::access::QueryDraft {
        query: update,
        ..Default::default()
    };
    let namespaces = crate::NamespaceMap::new();
    let saved = control
        .unwrap()
        .save_query(&alice, "~alice", "deep", draft, &namespaces);
    let Err(crate::access::AccessError::Invalid(refused)) = saved else {
        panic!("saved: {saved:?}")
    };
    assert!(refused.contains(ALIASES_NESTED), "saved: {refused}");
}
