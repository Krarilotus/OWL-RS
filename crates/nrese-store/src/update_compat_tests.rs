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

const EX: &str = "http://example.com/";

/// What the requests of [`view_store`] share: too little for credits, so every charge is
/// exact.
const SHARED: usize = 64 << 20;

/// A store reasoned under the OWL RL rules that holds, for a reader of the open graph
/// ([`open_reader`]): subjects of a few edges each in the open graph; and `n` facts
/// `ex:bI a ex:C` asserted only in a secret graph and derived there (from `ex:bI a ex:Sub`
/// and the schema's `ex:Sub rdfs:subClassOf ex:C`), which that reader's view shows as
/// inferred. No process limit; the requests share [`SHARED`].
fn view_store(n: usize) -> Arc<StoreService> {
    use nrese_reasoner::rulesets::Ruleset;
    let store = StoreService::new(StoreConfig {
        process_memory_bytes: crate::ProcessMemory::Bytes(0),
        total_query_memory_bytes: SHARED,
        query_cache_bytes: 0,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
    let writer = MutationPipeline::new(Arc::new(store), Arc::new(reasoner));
    let secret: String = (0..n)
        .map(|i| format!("ex:b{i} a ex:Sub , ex:C . "))
        .collect();
    let open: String = (0..20)
        .flat_map(|s| (0..5).map(move |p| format!("ex:s{s} ex:p{p} ex:s{} . ", (s + p) % 20)))
        .collect();
    writer
        .execute_update_str(&format!(
            "PREFIX ex: <{EX}> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA {{ ex:Sub rdfs:subClassOf ex:C .
                            GRAPH ex:secret {{ {secret} }} GRAPH ex:open {{ {open} }} }}"
        ))
        .expect("setup: the data");
    let store = Arc::clone(writer.store());
    store.rematerialise(Ruleset::Owl2Rl).unwrap();
    store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
    store
}

/// A reader of the open graph and the default graph who sees every inference: the secret
/// graph out of its reach, it reads through a view of its own.
fn open_reader() -> crate::ReadScope {
    crate::ReadScope::Graphs(Arc::new(nrese_sparql::GraphAccess {
        patterns: nrese_sparql::GraphPatterns {
            graphs: vec![format!("{EX}open")],
            default_graph: true,
            ..nrese_sparql::GraphPatterns::default()
        },
        inferred: true,
        ..nrese_sparql::GraphAccess::default()
    }))
}

/// `INSERT DATA` of `ex:bI a ex:{class}` for each of the first `n` subjects of
/// [`view_store`], in `graph` (`None`: the default graph), every IRI written out (so its
/// parse charges nothing for them).
fn asserted(n: usize, class: &str, graph: Option<&str>) -> String {
    let facts: String = (0..n)
        .map(|i| {
            format!("<{EX}b{i}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <{EX}{class}> . ")
        })
        .collect();
    match graph {
        Some(graph) => format!("INSERT DATA {{ GRAPH <{graph}> {{ {facts} }} }}"),
        None => format!("INSERT DATA {{ {facts} }}"),
    }
}

/// The query route: `query` read as `scope` within `limit`, after `pending`'s operations
/// where given (`run_query_pending`'s read).
fn by_query(
    store: &StoreService,
    scope: &crate::ReadScope,
    query: &str,
    pending: Option<&str>,
    limit: usize,
) -> Result<(), StoreError> {
    let mut request = crate::SparqlQueryRequest::new(query, scope.clone());
    request.memory_limit = Some(limit);
    let prepared = store.prepare_query(&request)?;
    let cancel = nrese_sparql::CancellationToken::new();
    match pending {
        Some(pending) => {
            let ops = vec![crate::StatementOp::Update(crate::SparqlUpdateRequest::new(
                pending,
            ))];
            let pending = crate::StatementsRequest::new(ops);
            store.run_query_pending(&pending, &prepared, &cancel, std::io::sink())
        }
        None => store.run_query(&prepared, &cancel, std::io::sink()),
    }
}

/// The update route: `update` within its own limit `limit` as `scope`, staged after
/// `pending`'s operation where given, in a read whose request's envelope is `request`
/// (`None`: the budget the requests share alone); what the read answers is written to `out`.
fn by_update(
    store: &StoreService,
    scope: &crate::ReadScope,
    update: &str,
    pending: Option<&str>,
    (limit, request): (usize, Option<usize>),
    read: &str,
    out: &mut Vec<u8>,
) -> Result<(), StoreError> {
    let mut limited = crate::SparqlUpdateRequest::new(update);
    limited.memory_limit = Some(limit);
    let before = pending.map(|p| crate::StatementOp::Update(crate::SparqlUpdateRequest::new(p)));
    let ops = before
        .into_iter()
        .chain([crate::StatementOp::Update(limited)]);
    let pending = crate::StatementsRequest::new(ops.collect::<Vec<_>>());
    let mut ask = crate::SparqlQueryRequest::new(read, scope.clone());
    ask.memory_limit = request;
    let prepared = store.prepare_query(&ask)?;
    let cancel = nrese_sparql::CancellationToken::new();
    store.run_query_pending(&pending, &prepared, &cancel, out)
}

/// What a refusal is, as its requester is told: the request's own memory limit, the memory
/// the requests share, a request error, or another.
fn status(error: &StoreError) -> String {
    match (
        error.is_memory_limit(),
        error.is_server_memory_limit(),
        error.is_request_error(),
    ) {
        (true, true, _) => "the server's memory".into(),
        (true, false, _) => "its own limit".into(),
        (false, _, true) => "a request error".into(),
        _ => format!("another: {error}"),
    }
}

/// The least limit within which `route` is done, searched below `most` (refused below it,
/// done from it: each charge is exact), and how it is refused just below; `None` where it
/// isn't done within `most`, with that refusal. Only a refusal for memory is a refusal: any
/// other failure fails the test. Read twice at the edge: a search that sees the edge move is
/// a fault of its own.
fn least(route: impl Fn(usize) -> Result<(), StoreError>, most: usize) -> (Option<usize>, String) {
    // A probe's refusal for memory, or `None` where it is done; any other failure fails the
    // test there.
    let refused = |limit| match route(limit) {
        Ok(()) => None,
        Err(error) if error.is_memory_limit() => Some(error),
        Err(error) => panic!("within {limit}, failed for another reason than memory: {error}"),
    };
    if let Some(refusal) = refused(most) {
        return (None, status(&refusal));
    }
    if refused(0).is_none() {
        return (Some(0), "done within nothing".into());
    }
    let (mut below, mut done) = (0, most);
    while done - below > 1 {
        let mid = below + (done - below) / 2;
        match refused(mid) {
            None => done = mid,
            Some(_) => below = mid,
        }
    }
    let refusal = refused(below).expect("refused just below the least limit, read again");
    assert!(
        refused(done).is_none(),
        "done at the least limit, read again"
    );
    (Some(done), status(&refusal))
}

/// A staged update's `WHERE`, read through its requester's own view, reads the pending state
/// as its requester's view shows it, and what that adds to the pending snapshot (the facts
/// the transaction asserts where the requester reads that its view showed as inferred) is
/// kept on the request's envelope with the snapshot, not on the update's own limit, which
/// holds its `WHERE` alone. A reader of the open graph sees `N` facts asserted only in a
/// secret graph, and derived there, as inferred.
/// - Within `OWN` of its own, after an earlier operation asserts them in the open graph, an
///   update whose `WHERE` matches one of them there is done, and the read after it sees what
///   it inserted (its requester's view of the committed base made before); without that
///   operation its `WHERE` matches nothing, and the read sees nothing inserted.
/// - Over the same staged state on a private transaction, as a staged update's `WHERE` reads
///   it (`ReadSource::private_state`): the pending state has each of them asserted in the
///   open graph and none read as inferred; a reading on an envelope of its own holds less
///   than their entries there while it reads; and the budget the read is made against funds
///   them, the read needing at least their entries beyond the pending snapshot built
///   directly from the same facts, gathered beforehand.
#[test]
fn a_staged_update_s_view_of_the_pending_state_is_kept_on_the_request_s_envelope() {
    const N: usize = 5_000;
    const OWN: usize = 64 << 10;
    const MOST: usize = 32 << 20;
    let store = view_store(N);
    let scope = open_reader();
    let ask = format!("PREFIX ex: <{EX}> ASK {{ ex:b0 a ex:C }}");
    let prepared = store.prepare_query(&crate::SparqlQueryRequest::new(ask, scope.clone()));
    let cancel = nrese_sparql::CancellationToken::new();
    let mut seen = Vec::new();
    let read = store.run_query(&prepared.unwrap(), &cancel, &mut seen);
    read.expect("setup: the reader's view of the base");
    let seen = String::from_utf8(seen).unwrap();
    assert!(
        seen.contains("true"),
        "setup: b0 a C, inferred to the reader: {seen}"
    );
    let open = format!("{EX}open");
    let update = format!(
        "PREFIX ex: <{EX}> INSERT {{ GRAPH ex:open {{ ex:m ex:r ?c }} }} WHERE {{ GRAPH ex:open {{ ex:b0 a ?c }} }}"
    );
    let marker = format!("PREFIX ex: <{EX}> ASK {{ GRAPH ex:open {{ ex:m ex:r ex:C }} }}");
    let inferred = asserted(N, "C", Some(&open));
    let marked = |pending: Option<&str>| {
        let mut out = Vec::new();
        let read = by_update(
            &store,
            &scope,
            &update,
            pending,
            (OWN, None),
            &marker,
            &mut out,
        );
        read.unwrap_or_else(|error| panic!("the read: {error}"));
        String::from_utf8(out).unwrap()
    };
    let seen = marked(None);
    assert!(
        seen.contains("false"),
        "the marker inserted without the staged facts: {seen}"
    );
    let seen = marked(Some(&inferred));
    assert!(
        seen.contains("true"),
        "the read doesn't see the inserted marker: {seen}"
    );
    // The same staged state on a private transaction, as a staged update's `WHERE` reads it,
    // and what the view adds to it, gathered beforehand as the pending read gathers it.
    let reading = |memory: &nrese_exec::Envelope| {
        let means = || crate::scopes::Means {
            supports: store.supports(),
            compilation: store.support_compilation(),
            memory,
            cancellation: None,
        };
        let resolved = crate::scopes::resolve(means, &scope, None);
        resolved.layer.expect("a reader through a view")
    };
    let made = reading(&store.envelope(None));
    let unlimited = || Arc::new(nrese_exec::Budget::unlimited());
    let base = store.engine().snapshot();
    let mut tx = store
        .engine()
        .speculative_over(&base, unlimited())
        .expect("a private transaction");
    let (subjects, kind, class, graph) = {
        let id = |iri: String| {
            tx.lookup(nrese_rdf::NamedNode::new_unchecked(iri).as_ref().into())
                .expect("a term of the store")
        };
        let subjects: Vec<_> = (0..N).map(|i| id(format!("{EX}b{i}"))).collect();
        let kind = id("http://www.w3.org/1999/02/22-rdf-syntax-ns#type".to_owned());
        (subjects, kind, id(format!("{EX}C")), id(open.clone()))
    };
    for &subject in &subjects {
        let fact = nrese_engine::EncodedQuad::new(subject, kind, class, graph);
        tx.try_insert_encoded(fact).expect("the staged facts");
    }
    let view = made
        .committed(tx.base())
        .expect("the reader's view of the base");
    let mut hidden: Vec<nrese_engine::EncodedQuad> = subjects
        .iter()
        .map(|&subject| {
            let default = nrese_engine::TermId::DEFAULT_GRAPH;
            nrese_engine::EncodedQuad::new(subject, kind, class, default)
        })
        .filter(|fact| {
            view.contains_in(nrese_engine::ReadModel::Inferred, fact)
                && !tx
                    .base()
                    .contains_in(nrese_engine::ReadModel::Inferred, fact)
        })
        .collect();
    hidden.sort_unstable();
    assert_eq!(
        hidden.len(),
        N,
        "setup: the facts the view shows as inferred"
    );
    let read = |reading: &crate::scopes::Layer, budget: &Arc<nrese_exec::Budget>| {
        nrese_sparql::ReadSource::private_state(reading, &tx, budget).map_err(StoreError::from)
    };
    // The pending state as the reader reads it: each of them asserted in the open graph, and
    // none read as inferred.
    let pending = read(&made, &unlimited()).expect("the pending read");
    let shown = |model, in_graph| {
        let shown = |subject| {
            let fact = nrese_engine::EncodedQuad::new(subject, kind, class, in_graph);
            pending.contains_in(model, &fact)
        };
        subjects.iter().filter(|&&subject| shown(subject)).count()
    };
    let asserted_there = shown(nrese_engine::ReadModel::Asserted, graph);
    let default = nrese_engine::TermId::DEFAULT_GRAPH;
    let still_inferred = shown(nrese_engine::ReadModel::Inferred, default);
    assert_eq!(
        (asserted_there, still_inferred),
        (N, 0),
        "of the staged facts: asserted in the open graph, and still read as inferred"
    );
    // What the view adds isn't the reading's: a reading on an envelope of its own reuses the
    // view made before, and holds less than their entries there while it reads.
    let entries = N * std::mem::size_of::<nrese_engine::EncodedQuad>();
    let envelope = nrese_exec::Envelope::unlimited();
    let fresh = reading(&envelope);
    let _made_before = fresh
        .committed(tx.base())
        .expect("the reader's view, made before");
    let before = envelope.peak();
    read(&fresh, &unlimited()).expect("the pending read on an envelope of its own");
    let held = envelope.peak() - before;
    assert!(
        held < entries,
        "the reading's envelope held {held} more while it read: the {entries} bytes of what \
         the view adds are on it"
    );
    // The budget the read is made against funds them.
    let budget = |limit| Arc::new(nrese_exec::Budget::new(limit));
    let direct = |limit| {
        let built = tx.pending_over_within(&view, &hidden, &budget(limit));
        built.map(drop).map_err(StoreError::from)
    };
    let through = |limit| read(&made, &budget(limit)).map(drop);
    let (direct, refused) = least(direct, MOST);
    let direct = direct.expect(&refused);
    let (through, refused) = least(through, MOST);
    let through = through.expect(&refused);
    eprintln!(
        "measured: the least budget: {through} for the pending read, {direct} built directly; \
         the reading's envelope {held} more while it read"
    );
    assert!(
        through >= direct + entries,
        "the pending read is made within {through}, the snapshot built directly within {direct}: \
         the {entries} bytes of what the view adds aren't on its budget"
    );
}

/// Whether `error` is, as its requester is told, the refusal of aliases that, written out,
/// nest deeper than a parse allows (`nrese_sparql_syntax::SparqlSyntaxError`).
fn aliases_nested(error: &StoreError) -> bool {
    matches!(error, StoreError::SparqlSyntax(error) if error.is_aliases_nested())
}

/// Spec: an update's `WHERE` is refused for memory where the same pattern as a query is, with
/// the same status, and nothing an update's read of its transaction's state builds is
/// charged to its own limit. The rows, each read as a reader of every graph and as a reader
/// through a view of its own ([`open_reader`]), and each pattern a subquery grouping the same
/// `VALUES` data, which reads no index (what staging adds to an index a graph read merges,
/// on the read's own limit as a query's is): no `HAVING`; a `HAVING` on a chain of aliases;
/// and one on a chain that, written out, nests past the parser's limit. Held equal: the
/// pattern's text, its prefixes and the requester;
/// the update's template is one constant statement of IRIs written out, which its parse
/// charges nothing for, and what it stages draws on the request's envelope, here without a
/// limit. Per row but the last, the least limit within which each is done, a finite one with
/// each refused just below for its own limit:
/// - the query alone (`SELECT *` of the pattern) and the update alone: the same;
/// - the update staged after an operation that asserts facts its view shows as inferred
///   (in the default graph, where the pattern doesn't read): the same as the update alone,
///   as the pending state it reads is the request's;
/// - the query staged after the same operation: refused alike.
///
/// The last row is refused on every route, within a roomy limit, as aliases nested too deep.
#[test]
fn an_update_s_where_is_refused_where_the_same_query_is() {
    const N: usize = 2_000;
    const MOST: usize = 32 << 20;
    // What each route of a valid row is searched within.
    let searched = MOST;
    let store = view_store(N);
    let readers = [
        ("every graph", crate::ReadScope::All),
        ("its own view", open_reader()),
    ];
    // Aliases each built on the one before, of a value the group has (the parser in use
    // rejects one built on another beside an aggregate).
    // The open graph's edges, as data the pattern groups.
    let rows: String = (0..20)
        .flat_map(|s| (0..5).map(move |p| format!(" (ex:s{s} ex:s{})", (s + p) % 20)))
        .collect();
    let edges = format!("WHERE {{ VALUES (?s ?o) {{{rows} }} }} GROUP BY ?s");
    let chain = |n: usize| -> String {
        let aliases: String = (1..=n)
            .map(|i| format!(" (CONCAT(?a{}, \"x\") AS ?a{i})", i - 1))
            .collect();
        format!("{{ SELECT ?s (STR(?s) AS ?a0){aliases} {edges} HAVING (STRLEN(?a{n}) > 0) }}")
    };
    let patterns = [
        (
            "no HAVING",
            format!("{{ SELECT ?s (COUNT(?o) AS ?n) {edges} }}"),
        ),
        ("a HAVING on aliases", chain(40)),
    ];
    let too_deep = chain(2 * nrese_sparql_syntax::DEFAULT_MAX_NESTING);
    let staged = asserted(N, "C", None);
    let mut wrong = Vec::new();
    for (reader, scope) in &readers {
        // The reader's view of the base, made before, as every route below reads it.
        let warm = format!("PREFIX ex: <{EX}> ASK {{ ex:b0 a ex:C }}");
        by_query(&store, scope, &warm, None, MOST).expect("setup: the reader's view");
        for (row, pattern) in &patterns {
            let query = format!("PREFIX ex: <{EX}> SELECT * WHERE {pattern}");
            let update =
                format!("PREFIX ex: <{EX}> INSERT {{ <urn:m> <urn:r> <urn:x> }} WHERE {pattern}");
            let update_route = |pending: Option<&str>| {
                least(
                    |limit| {
                        let read = (limit, None);
                        by_update(
                            &store,
                            scope,
                            &update,
                            pending,
                            read,
                            "ASK {}",
                            &mut Vec::new(),
                        )
                    },
                    searched,
                )
            };
            let query_alone = least(|l| by_query(&store, scope, &query, None, l), searched);
            let update_alone = update_route(None);
            let update_staged = update_route(Some(&staged));
            let routes = [
                ("the query alone", &query_alone),
                ("the update alone", &update_alone),
                ("the update staged", &update_staged),
            ];
            for (route, (edge, below)) in routes {
                if !matches!(edge, Some(edge) if *edge > 0) || below != "its own limit" {
                    wrong.push(format!(
                        "{row}, {reader}, {route}: no edge with its own limit below: \
                         {edge:?}, {below}"
                    ));
                }
            }
            let (_, query_staged) = least(
                |l| by_query(&store, scope, &query, Some(&staged), l),
                searched,
            );
            eprintln!(
                "measured: {row}, {reader}: query {query_alone:?}, update {update_alone:?}, \
                 update staged {update_staged:?}, query staged refused by {query_staged}"
            );
            if update_alone != query_alone {
                wrong.push(format!(
                    "{row}, {reader}: the update {update_alone:?}, the query {query_alone:?}"
                ));
            }
            if update_staged != update_alone {
                wrong.push(format!(
                    "{row}, {reader}: the update staged {update_staged:?}, alone {update_alone:?}"
                ));
            }
            if query_staged != query_alone.1 {
                wrong.push(format!(
                    "{row}, {reader}: the query staged refused by {query_staged}, alone by {}",
                    query_alone.1
                ));
            }
        }
        // Refused at a roomy limit on every route, its aliases nesting too deep.
        let query = format!("PREFIX ex: <{EX}> SELECT * WHERE {too_deep}");
        let update =
            format!("PREFIX ex: <{EX}> INSERT {{ <urn:m> <urn:r> <urn:x> }} WHERE {too_deep}");
        let update_at_most = |pending: Option<&str>| {
            let read = (MOST, None);
            by_update(
                &store,
                scope,
                &update,
                pending,
                read,
                "ASK {}",
                &mut Vec::new(),
            )
        };
        let refusals = [
            (
                "the query alone",
                by_query(&store, scope, &query, None, MOST),
            ),
            ("the update alone", update_at_most(None)),
            ("the update staged", update_at_most(Some(&staged))),
            (
                "the query staged",
                by_query(&store, scope, &query, Some(&staged), MOST),
            ),
        ];
        for (route, refused) in refusals {
            match refused {
                Err(error) if aliases_nested(&error) => {}
                other => wrong.push(format!("too deep, {reader}, {route}: {other:?}")),
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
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
    // The access state lives in a system store of its own, as a server keeps it.
    let system = crate::SystemStore::new(crate::StoreConfig::in_memory()).unwrap();
    let control = crate::access::AccessControl::open(system, "urn:nrese:");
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
