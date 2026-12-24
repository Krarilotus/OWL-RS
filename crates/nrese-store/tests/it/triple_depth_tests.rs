//! Triple-term nesting is bounded ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`], `B` here): no write
//! stores a triple term deeper than `B`, whichever way it is built (one update's chained
//! binds, updates wrapping a stored term, a template, a restore, a bulk load), and no query
//! builds one: a query or update that would build a term past `B`, by `TRIPLE()` or a
//! template's instance, is refused whole with the error naming its depth and the limit, the
//! same on every run. A refusal applies nothing; a term `B` deep is stored, read and
//! exported, and its export loads back.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nrese_rdf::MAX_TRIPLE_TERM_DEPTH as B;
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    BulkLoadRequest, DatasetBackupFormat, DatasetRestoreRequest, GraphReadRequest,
    GraphResultFormat, GraphTarget, MutationCommand, MutationError, ReadContext, ReadScope,
    Requester, SparqlQueryRequest, SparqlUpdateRequest, StoreConfig, StoreError, StoreService,
    WriteScope,
};

use crate::support::Writes;

const PREFIXES: &str = "PREFIX : <http://example.com/> ";

/// What a depth refusal says, whichever layer refuses.
const TOO_DEEP: &str = "deeper than the limit";

/// A generous ceiling for a refusal that comes before any work.
const PROMPTLY: Duration = Duration::from_secs(5);

fn store() -> StoreService {
    StoreService::new(StoreConfig::in_memory()).expect("store")
}

/// `:r :p :o` and `:x :p :y`, the second untouched by every request here.
fn started() -> StoreService {
    let store = store();
    store
        .execute_update_str(&format!("{PREFIXES}INSERT DATA {{ :r :p :o . :x :p :y }}"))
        .expect("the start");
    store
}

/// A store whose writes may nest triple terms `limit` deep, holding what [`started`] holds.
fn limited(limit: usize) -> StoreService {
    let store = StoreService::new(StoreConfig {
        max_triple_term_depth: limit,
        ..StoreConfig::in_memory()
    })
    .expect("store");
    store
        .execute_update_str(&format!("{PREFIXES}INSERT DATA {{ :r :p :o . :x :p :y }}"))
        .expect("the start");
    store
}

/// Wraps `:r :p`'s object in one more level, as an update.
fn wrap(store: &StoreService) -> Result<(), String> {
    store
        .execute_update_str(&format!(
            "{PREFIXES}DELETE {{ :r :p ?t }} INSERT {{ :r :p ?n }} \
             WHERE {{ :r :p ?t BIND(TRIPLE(:s, :p, ?t) AS ?n) }}"
        ))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// A store whose `:r :p` holds a term `depth` levels deep, made by updates.
fn nested(depth: usize) -> StoreService {
    let store = started();
    for level in 1..=depth {
        wrap(&store).unwrap_or_else(|error| panic!("level {level}: {error}"));
    }
    store
}

/// How deep `:r :p`'s object is, read back (each level a triple term in the JSON result).
fn depth_of_r(store: &StoreService) -> usize {
    let result = store
        .execute_query_str(&format!("{PREFIXES}SELECT ?t WHERE {{ :r :p ?t }}"))
        .expect("read");
    let text = String::from_utf8(result.payload).expect("text");
    text.matches("\"type\":\"triple\"").count()
}

/// Whether `ASK { pattern }` holds.
fn holds(store: &StoreService, pattern: &str) -> bool {
    let result = store
        .execute_query_str(&format!("{PREFIXES}ASK {{ {pattern} }}"))
        .expect("ask");
    String::from_utf8(result.payload)
        .expect("text")
        .contains("true")
}

/// The statements of the default graph.
fn statements(store: &StoreService) -> usize {
    let result = store
        .execute_query_str("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")
        .expect("count");
    let text = String::from_utf8(result.payload).expect("text");
    let digits: String = text
        .split("\"value\":\"")
        .nth(1)
        .expect("a count")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().expect("a number")
}

/// `n` binds feeding `TRIPLE()` its own output, from `?b0`.
fn chain(n: usize) -> String {
    (1..=n)
        .map(|i| format!(" BIND(TRIPLE(:s, :p, ?b{}) AS ?b{i})", i - 1))
        .collect()
}

/// A triple term `depth` levels deep as N-Triples text, around `<http://example.com/leaf>`.
fn deep_text(depth: usize) -> String {
    deep_text_around(depth, "leaf")
}

/// [`deep_text`] around `<http://example.com/{leaf}>`.
fn deep_text_around(depth: usize, leaf: &str) -> String {
    let mut text = "<<( <http://example.com/s> <http://example.com/p> ".repeat(depth);
    text += &format!("<http://example.com/{leaf}>");
    text += &" )>>".repeat(depth);
    text
}

fn refused_too_deep(outcome: Result<(), String>, what: &str) {
    match outcome {
        Ok(()) => panic!("{what}: applied"),
        Err(error) => assert!(error.contains(TOO_DEEP), "{what}: {error}"),
    }
}

/// Whether `outcome` is the refusal of a term built one level past `B`, naming its depth and
/// the limit, never an answer.
fn refused_one_past(outcome: Result<(), String>, what: &str) {
    let refusal = format!(
        "nested {} levels deep is deeper than the limit of {B}",
        B + 1
    );
    match outcome {
        Ok(()) => panic!("{what}: answered or applied"),
        Err(error) => assert!(error.contains(&refusal), "{what}: {error}"),
    }
}

/// One update whose binds feed `TRIPLE()` its own output thousands of times would build a
/// term past `B`: it is refused whole, naming the term one level past `B`, and nothing of it
/// applies, its `DELETE` neither.
#[test]
fn one_update_nesting_past_the_bound_is_refused_whole() {
    let store = started();
    let outcome = store
        .execute_update_str(&format!(
            "{PREFIXES}DELETE {{ :r :p ?b0 }} INSERT {{ :r :p ?b5000 }} \
             WHERE {{ :r :p ?b0 {} }}",
            chain(5_000)
        ))
        .map(|_| ())
        .map_err(|error| error.to_string());
    refused_one_past(outcome, "the update");
    assert!(holds(&store, ":r :p :o"));
    assert_eq!(statements(&store), 2);
}

/// Updates that each wrap the stored term one level deeper store it up to `B` levels; the
/// next would build a term past `B` and is refused whole, the term `B` deep still stored.
#[test]
fn updates_nest_a_term_to_the_bound_and_the_next_is_refused() {
    let store = nested(B);
    assert_eq!(depth_of_r(&store), B);
    refused_one_past(wrap(&store), "the wrap past the bound");
    assert_eq!(depth_of_r(&store), B);
    assert_eq!(statements(&store), 2);
}

/// A store holding a term `B` deep exports it, and the export loads back into a fresh store
/// with the term as deep.
#[test]
fn an_export_at_the_bound_loads_back() {
    let source = nested(B);
    let export = source
        .export_dataset(&ReadScope::All, DatasetBackupFormat::NQuads)
        .expect("export");
    let target = store();
    target
        .restore_dataset(&DatasetRestoreRequest {
            format: DatasetBackupFormat::NQuads,
            payload: export.payload,
        })
        .expect("the export loads back");
    assert_eq!(depth_of_r(&target), B);
    assert_eq!(statements(&target), 2);
}

/// A restore stores a term `B` deep; one whose payload holds a term past `B` is refused as too
/// deep, and the store keeps what it held.
#[test]
fn a_restore_stores_the_bound_and_refuses_past_it() {
    let store = started();
    let restore = |depth: usize| {
        let payload = format!(
            "<http://example.com/r> <http://example.com/p> {} .\n",
            deep_text(depth)
        );
        store
            .restore_dataset(&DatasetRestoreRequest {
                format: DatasetBackupFormat::NQuads,
                payload: payload.into_bytes(),
            })
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    restore(B).expect("a term B deep is restored");
    assert_eq!(depth_of_r(&store), B);
    let held = statements(&store);
    refused_too_deep(restore(B + 1), "a restore of a term B + 1 deep");
    assert_eq!(depth_of_r(&store), B);
    assert_eq!(statements(&store), held);
}

/// A bulk load of N-Quads stores a term `B` deep, and refuses one past it with nothing loaded.
#[test]
fn a_bulk_load_stores_the_bound_and_refuses_past_it() {
    let dir = tempfile::tempdir().expect("dir");
    let load = |name: &str, depth: usize| {
        let path = dir.path().join(name);
        std::fs::write(
            &path,
            format!(
                "<http://example.com/r> <http://example.com/q> {} .\n",
                deep_text(depth)
            ),
        )
        .expect("file");
        let store = started();
        let outcome = store.bulk_load(&BulkLoadRequest {
            files: vec![path],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(nrese_store::InvalidStatements::Strict),
        });
        (store, outcome)
    };
    let (at, outcome) = load("at.nq", B);
    outcome.expect("a term B deep loads");
    assert_eq!(statements(&at), 3);
    let (past, outcome) = load("past.nq", B + 1);
    let outcome = outcome.map(|_| ()).map_err(|error| error.to_string());
    refused_too_deep(outcome, "a bulk load of a term B + 1 deep");
    assert_eq!(statements(&past), 2);
}

/// A bulk load of `contents`, a file named `name`, into `store`, strict.
fn bulk(
    store: &StoreService,
    dir: &std::path::Path,
    name: &str,
    contents: impl AsRef<[u8]>,
) -> Result<(), StoreError> {
    let path = dir.join(name);
    std::fs::write(&path, contents).expect("file");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![path],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(nrese_store::InvalidStatements::Strict),
        })
        .map(|_| ())
}

/// `outcome` is the store's refusal of a term `depth` deep against `limit`.
fn refused_at(outcome: Result<(), StoreError>, depth: usize, limit: usize, what: &str) {
    match outcome {
        Err(StoreError::TermTooDeep(refused)) => {
            assert_eq!(refused, nrese_rdf::TermTooDeep { depth, limit }, "{what}");
        }
        other => panic!("{what}: not the store's refusal: {other:?}"),
    }
}

/// A bulk load checks every triple term among plain statements: a file whose statements
/// around one term past the limit are flat is refused, nothing of it loaded.
#[test]
fn a_bulk_load_refuses_a_term_past_the_limit_among_flat_statements() {
    let dir = tempfile::tempdir().expect("dir");
    let store = limited(4);
    let flat = |from: usize| -> String {
        (from..from + 20)
            .map(|i| {
                format!(
                    "<http://example.com/s{i}> <http://example.com/q> <http://example.com/o{i}> .\n"
                )
            })
            .collect()
    };
    let text = format!(
        "{}<http://example.com/x> <http://example.com/q> {} .\n{}",
        flat(0),
        deep_text_around(5, "new"),
        flat(20)
    );
    refused_at(
        bulk(&store, dir.path(), "mixed.nt", &text),
        5,
        4,
        "a term 5 deep among flat statements",
    );
    assert_eq!(statements(&store), 2);
}

/// A bulk load checks a triple term where its statement lands, whichever batch that is: a
/// Turtle statement with more objects than a batch holds (32,768), its last a term past the
/// limit, is refused, nothing of it loaded. Turtle builds the term before it hands out the
/// statement's first quad, so the term is read while the batch before it fills. Its first
/// object is a term within the limit, so the batch before also has a term to check, and the
/// next batch's check starts over.
#[test]
fn a_bulk_load_refuses_a_term_past_the_limit_in_a_later_batch_of_its_statement() {
    let dir = tempfile::tempdir().expect("dir");
    let store = limited(4);
    let objects: Vec<String> = (0..40_000)
        .map(|i| format!("<http://example.com/o{i}>"))
        .collect();
    let text = format!(
        "<http://example.com/s> <http://example.com/q> {}, {}, {} .\n",
        deep_text_around(4, "early"),
        objects.join(", "),
        deep_text_around(5, "new")
    );
    refused_at(
        bulk(&store, dir.path(), "long.ttl", &text),
        5,
        4,
        "a term 5 deep after 40,000 objects of its statement",
    );
    assert_eq!(statements(&store), 2);
}

/// A bulk load checks a batch's triple terms as the batch is handed over, not only at the
/// input's end: a Turtle statement whose term past the limit lands in a full batch (32,768
/// quads) that isn't its last is refused, nothing of it loaded. A fresh term within the limit
/// before it in the same batch isn't interned either: the dictionary holds as many terms as
/// before the load.
#[test]
fn a_bulk_load_refuses_a_term_past_the_limit_in_a_full_batch_before_the_last() {
    let dir = tempfile::tempdir().expect("dir");
    let store = limited(4);
    let objects = |from: usize, to: usize| -> String {
        (from..to)
            .map(|i| format!("<http://example.com/o{i}>"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let text = format!(
        "<http://example.com/s> <http://example.com/q> {}, {}, {}, {} .\n",
        objects(0, 1_000),
        deep_text_around(4, "fresh"),
        deep_text_around(5, "new"),
        objects(1_000, 40_000)
    );
    let terms = store.engine_stats().dictionary.terms;
    refused_at(
        bulk(&store, dir.path(), "full.ttl", &text),
        5,
        4,
        "a term 5 deep in the first of two batches",
    );
    assert_eq!(
        store.engine_stats().dictionary.terms,
        terms,
        "terms of the refused batch were interned"
    );
    assert_eq!(statements(&store), 2);
}

/// A bulk load of Binary RDF, read on one thread with its batches interned on the pool, checks
/// a batch's triple terms as the batch is handed over too: a term past the limit in the first
/// of two batches is refused, nothing of the file loaded.
#[test]
fn a_binary_rdf_bulk_load_refuses_a_term_past_the_limit_in_a_full_batch_before_the_last() {
    let mut records = Vec::new();
    for i in 0..40_000 {
        binary_statement(&mut records, |out| match i {
            1_000 => binary_deep(5, "new", out),
            _ => binary_iri(&format!("o{i}"), out),
        });
    }
    records.push(127);
    let dir = tempfile::tempdir().expect("dir");
    let store = limited(4);
    refused_at(
        bulk(&store, dir.path(), "full.brf", binary(&records)),
        5,
        4,
        "a Binary RDF term 5 deep in the first of two batches",
    );
    assert_eq!(statements(&store), 2);
}

/// A bulk load refuses a term past the limit that comes before a record it can't read: the
/// refusal is the store's, of that term, not the reader's error after it.
#[test]
fn a_bulk_load_refuses_a_term_past_the_limit_before_a_record_it_cannot_read() {
    let mut records = Vec::new();
    binary_statement(&mut records, |out| binary_iri("o", out));
    binary_statement(&mut records, |out| binary_deep(5, "new", out));
    // No record type.
    records.push(99);
    let dir = tempfile::tempdir().expect("dir");
    let store = limited(4);
    refused_at(
        bulk(&store, dir.path(), "broken.brf", binary(&records)),
        5,
        4,
        "a Binary RDF term 5 deep before an unknown record",
    );
    assert_eq!(statements(&store), 2);
}

/// `<s> <p> T ~ <r> .`, the annotation's triple term a level deeper than `T`, written
/// `depth` deep.
fn annotated(depth: usize) -> String {
    format!(
        "<http://example.com/s> <http://example.com/p> {} ~ <http://example.com/r> .\n",
        deep_text(depth)
    )
}

/// A term an annotation builds past the ceiling is the store's refusal, at the quad that
/// holds it: around a term `B` deep, with the store's limit at the ceiling, the reification's
/// term `B + 1` deep against `B`; with a limit of 4, the statement's own quad before it, `B`
/// deep against 4. Nothing is loaded or written: by bulk load, and by a graph write.
#[test]
fn a_term_an_annotation_builds_past_the_ceiling_is_the_stores_refusal_at_its_quad() {
    let dir = tempfile::tempdir().expect("dir");
    for (store, depth, limit) in [(started(), B + 1, B), (limited(4), B, 4)] {
        let what = format!("the store's limit {limit}");
        let outcome = bulk(&store, dir.path(), "annotated.ttl", annotated(B));
        refused_at(outcome, depth, limit, &format!("bulk load, {what}"));
        assert_eq!(statements(&store), 2, "{what}");
        let outcome = store
            .execute_graph_write(&nrese_store::GraphWriteRequest {
                target: GraphTarget::DefaultGraph,
                format: GraphResultFormat::Turtle,
                base_iri: None,
                payload: annotated(B).into_bytes().into(),
                replace: false,
            })
            .map(|_| ())
            .map_err(|error| match error {
                MutationError::Store { source, .. } => source,
                other => panic!("graph write, {what}: {other}"),
            });
        refused_at(outcome, depth, limit, &format!("graph write, {what}"));
        assert_eq!(statements(&store), 2, "{what}");
    }
}

/// The file conversion holds no store: it writes what the Turtle reader reads, and the reader
/// passes on the term an annotation builds a level past the ceiling, around an object at the
/// ceiling, as the standard allows (`RdfParser`'s docs). So the conversion writes that term as
/// it is; the store's routes refuse it at its quad (above).
#[test]
fn the_file_conversion_passes_on_a_term_an_annotation_builds_past_the_ceiling() {
    let dir = tempfile::tempdir().expect("dir");
    let (input, output) = (
        dir.path().join("annotated.ttl"),
        dir.path().join("annotated.nq"),
    );
    std::fs::write(&input, annotated(B)).expect("the input");
    let statements = nrese_store::convert_file(&input, &output).expect("converted");
    assert_eq!(statements, 2, "the statement and its reification");
    let written = std::fs::read_to_string(&output).expect("the output");
    let deepest = written
        .lines()
        .map(|line| line.matches("<<(").count())
        .max();
    assert_eq!(deepest, Some(B + 1), "{written}");
}

/// An `INSERT … WHERE` whose template wraps a bound term stores it at `B` and refuses it past.
#[test]
fn an_insert_template_stores_the_bound_and_refuses_past_it() {
    let insert = |store: &StoreService| {
        store
            .execute_update_str(&format!(
                "{PREFIXES}INSERT {{ :r :q <<( :s :p ?t )>> }} WHERE {{ :r :p ?t }}"
            ))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    let below = nested(B - 1);
    insert(&below).expect("a template making a term B deep");
    assert!(holds(&below, ":r :q ?t"));
    let at = nested(B);
    refused_too_deep(insert(&at), "a template making a term B + 1 deep");
    assert!(!holds(&at, ":r :q ?t"));
    assert_eq!(statements(&at), 2);
}

/// `SELECT ?b{binds}` over `binds` chained binds from `:o`: its JSON text, or the refusal.
fn chained_select(
    store: &StoreService,
    binds: usize,
    limit: Option<usize>,
) -> Result<String, String> {
    let mut request = SparqlQueryRequest::all(format!(
        "{PREFIXES}SELECT ?b{binds} WHERE {{ BIND(:o AS ?b0){} }}",
        chain(binds)
    ));
    request.memory_limit = limit;
    let result = store
        .execute_query(&request)
        .map_err(|error| error.to_string())?;
    Ok(String::from_utf8(result.payload).expect("text"))
}

/// The `CONSTRUCT` that wraps `:r :p`'s object one level deeper: its text, or the refusal.
fn construct_one_more(store: &StoreService) -> Result<String, String> {
    let result = store
        .execute_query_str(&format!(
            "{PREFIXES}CONSTRUCT {{ :r :q <<( :s :p ?t )>> }} WHERE {{ :r :p ?t }}"
        ))
        .map_err(|error| error.to_string())?;
    Ok(String::from_utf8(result.payload).expect("text"))
}

/// A query alone, no write, whose chained binds would build a term past `B` is refused
/// promptly, with or without a request memory limit, naming the term one level past `B`; a
/// term `B` deep is built.
#[test]
fn a_query_building_past_the_bound_is_refused_promptly() {
    let store = store();
    for (binds, limit) in [(B + 1, None), (10_000, None), (10_000, Some(1usize << 30))] {
        let started = Instant::now();
        let outcome = chained_select(&store, binds, limit).map(|_| ());
        eprintln!("{binds} binds, limit {limit:?}: {:?}", started.elapsed());
        refused_one_past(outcome, &format!("{binds} binds, limit {limit:?}"));
        assert!(
            started.elapsed() < PROMPTLY,
            "{binds} binds, limit {limit:?}: refused after {:?}",
            started.elapsed()
        );
    }
    let text = chained_select(&store, B, None).expect("a term B deep");
    assert_eq!(text.matches("\"type\":\"triple\"").count(), B);
}

/// A query that would build a term past `B` is refused on its first run and on its second,
/// which the result cache may answer: by chained binds, and by a `CONSTRUCT` template.
#[test]
fn a_query_past_the_bound_is_refused_on_every_run() {
    let store = nested(B);
    for run in ["first", "second"] {
        let binds = chained_select(&store, 10_000, None).map(|_| ());
        refused_one_past(binds, &format!("the binds' {run} run"));
        let construct = construct_one_more(&store).map(|_| ());
        refused_one_past(construct, &format!("the CONSTRUCT's {run} run"));
    }
}

/// A `CONSTRUCT` template instance that would wrap a bound term past `B` refuses the query,
/// naming the term one level past `B`; at `B` it gives the triple.
#[test]
fn a_construct_template_past_the_bound_is_refused() {
    let at = construct_one_more(&nested(B - 1)).expect("a template instance B deep");
    assert!(at.contains("http://example.com/q"), "{at}");
    let past = construct_one_more(&nested(B)).map(|_| ());
    refused_one_past(past, "a template instance B + 1 deep");
}

/// A store in `dir` holding `:a :has` a term 4 deep and `:r :q` one 5 deep, reopened with
/// its limit lowered to 4.
fn lowered_holding(dir: &std::path::Path) -> StoreService {
    let open = |limit: usize| {
        StoreService::new(StoreConfig {
            max_triple_term_depth: limit,
            ..StoreConfig::on_disk(dir.join("store"))
        })
        .expect("store")
    };
    open(B)
        .execute_update_str(&format!(
            "{PREFIXES}INSERT DATA {{ :a :has {} . :r :q {} }}",
            deep_text(4),
            deep_text(5)
        ))
        .expect("terms 4 and 5 deep under the ceiling");
    open(4)
}

/// An update's template over a held term between a lowered limit and the ceiling fills it:
/// a `DELETE` removes the held term, an `INSERT` stores it again. A new term as deep is the
/// store's to refuse, the update whole, nothing of it applied.
#[test]
fn an_update_template_takes_a_held_term_and_refuses_a_new_one_as_deep() {
    let insert =
        |p: &str| format!("INSERT {{ :z :q <<( :s {p} ?t )>> . :z :m :m }} WHERE {{ :a :has ?t }}");
    let delete = "DELETE WHERE { :r :q <<( :s :p ?t )>> }".to_owned();
    let cases = [
        (delete, false, 1),
        (insert(":p"), false, 4),
        (insert(":new"), true, 2),
    ];
    for (update, refused, held) in cases {
        let dir = tempfile::tempdir().expect("dir");
        let store = lowered_holding(dir.path());
        let outcome = store
            .execute_update_str(&format!("{PREFIXES}{update}"))
            .map(|_| ())
            .map_err(|error| error.to_string());
        match refused {
            true => refused_too_deep(outcome, &update),
            false => outcome.expect(&update),
        }
        assert_eq!(statements(&store), held, "{update}");
    }
}

/// `INSERT DATA` into a graph the requester may not write is refused as forbidden whether or
/// not its term, past a lowered limit, is held: the refusal tells nothing of what is held.
#[test]
fn insert_data_into_a_forbidden_graph_is_forbidden_whether_or_not_its_term_is_held() {
    let dir = tempfile::tempdir().expect("dir");
    let store = lowered_holding(dir.path());
    let writer = Requester::new(
        ReadScope::All,
        WriteScope::Graphs(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                prefixes: vec!["http://example.com/open".to_owned()],
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        })),
    );
    for leaf in ["leaf", "new"] {
        let update = format!(
            "{PREFIXES}INSERT DATA {{ GRAPH :closed {{ :x :q {} }} }}",
            deep_text_around(5, leaf)
        );
        let update = MutationCommand::Update(SparqlUpdateRequest::new(update));
        let outcome = store.apply(&update, &writer);
        let forbidden = matches!(
            outcome,
            Err(MutationError::Store {
                source: StoreError::Forbidden(_),
                ..
            })
        );
        let error = outcome.err().map(|error| error.to_string());
        assert!(forbidden, "{leaf}: {error:?}");
    }
}

/// A pattern over a held term matches it: a term between a lowered limit and the ceiling,
/// stored before the limit was lowered, and a term `B` deep, which a pattern one level deeper
/// matches nothing of, without an error.
#[test]
fn a_pattern_over_a_held_term_matches_it() {
    let dir = tempfile::tempdir().expect("dir");
    let lowered = lowered_holding(dir.path());
    assert!(holds(&lowered, ":a :has ?t . ?r :q <<( :s :p ?t )>>"));
    assert!(holds(&lowered, &format!("?r :q {}", deep_text(5))));
    let at = nested(B);
    let result = at
        .execute_query_str(&format!(
            "{PREFIXES}SELECT ?x WHERE {{ :r :p ?t . ?x :q <<( :s :p ?t )>> }}"
        ))
        .expect("the read answers");
    let text = String::from_utf8(result.payload).expect("text");
    assert!(!text.contains("\"x\":"), "{text}");
}

/// `INSERT DATA` stores a term at a lowered limit and refuses one past it, nothing applied.
#[test]
fn insert_data_stores_a_lowered_limit_and_refuses_past_it() {
    let store = limited(4);
    let insert = |depth: usize| {
        store
            .execute_update_str(&format!(
                "{PREFIXES}INSERT DATA {{ :r :q {} }}",
                deep_text(depth)
            ))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    insert(4).expect("a term 4 deep is stored");
    let held = statements(&store);
    refused_too_deep(insert(5), "INSERT DATA of a term 5 deep");
    assert_eq!(statements(&store), held);
}

/// The store's limit may only lower the ceiling: a store set above it doesn't open.
#[test]
fn the_limit_may_only_lower_the_ceiling() {
    let config = |limit: usize| StoreConfig {
        max_triple_term_depth: limit,
        ..StoreConfig::in_memory()
    };
    assert!(StoreService::new(config(B)).is_ok());
    let Err(error) = StoreService::new(config(B + 1)) else {
        panic!("a store set above the ceiling opened");
    };
    assert!(
        error.to_string().contains("may only lower the ceiling"),
        "{error}"
    );
}

/// A bulk load that quarantines what it can't read still refuses a term nested past the
/// limit, whether its reader (N-Quads, Turtle or TriG) or the store's lowered limit refuses it:
/// the load stops, and nothing of the file is loaded.
#[test]
fn a_quarantining_bulk_load_refuses_past_the_limit() {
    let dir = tempfile::tempdir().expect("dir");
    let cases = [
        ("reader.nq", B, B + 1),
        ("reader.ttl", B, B + 1),
        ("reader.trig", B, B + 1),
        ("lowered.nq", 4, 5),
    ];
    for (name, limit, depth) in cases {
        let path = dir.path().join(name);
        std::fs::write(
            &path,
            format!(
                "<http://example.com/r> <http://example.com/q> <http://example.com/v> .\n\
                 <http://example.com/r> <http://example.com/q> {} .\n",
                deep_text(depth)
            ),
        )
        .expect("file");
        let store = limited(limit);
        let outcome = store
            .bulk_load(&BulkLoadRequest {
                files: vec![path],
                replace: false,
                graph: GraphTarget::DefaultGraph,
                invalid: Some(nrese_store::InvalidStatements::Quarantine),
            })
            .map(|_| ())
            .map_err(|error| error.to_string());
        refused_too_deep(outcome, name);
        assert_eq!(statements(&store), 2, "{name}");
    }
}

/// A store's own Binary RDF of a graph holding a term `B` deep loads back by bulk load, with
/// the term as deep.
#[test]
fn a_binary_rdf_export_at_the_bound_loads_back() {
    let export = nested(B)
        .execute_graph_read(
            &ReadContext::all(),
            &GraphReadRequest {
                target: GraphTarget::DefaultGraph,
                format: GraphResultFormat::BinaryRdf,
            },
        )
        .expect("export")
        .payload;
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("export.brf");
    std::fs::write(&path, export).expect("file");
    let target = store();
    target
        .bulk_load(&BulkLoadRequest {
            files: vec![path],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(nrese_store::InvalidStatements::Strict),
        })
        .expect("the export loads back");
    assert_eq!(depth_of_r(&target), B);
    assert_eq!(statements(&target), 2);
}

/// A Binary RDF document (version 2, UTF-8) of `records`.
fn binary(records: &[u8]) -> Vec<u8> {
    let mut bytes = b"BRDF".to_vec();
    bytes.extend_from_slice(&2i32.to_be_bytes());
    bytes.push(5);
    bytes.extend_from_slice(b"UTF-8");
    bytes.extend_from_slice(records);
    bytes
}

fn varint(mut value: u32, out: &mut Vec<u8>) {
    while value > 0x7f {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A Binary RDF IRI value, `http://example.com/{local}`.
fn binary_iri(local: &str, out: &mut Vec<u8>) {
    let text = format!("http://example.com/{local}");
    out.push(1);
    varint(text.len() as u32, out);
    out.extend_from_slice(text.as_bytes());
}

/// A Binary RDF triple term `depth` levels deep, each level `:s :p` around the one below, the
/// innermost around `http://example.com/{leaf}`.
fn binary_deep(depth: usize, leaf: &str, out: &mut Vec<u8>) {
    for _ in 0..depth {
        out.push(7);
        binary_iri("s", out);
        binary_iri("p", out);
    }
    binary_iri(leaf, out);
}

/// A Binary RDF statement `:s :q` in the default graph, its object written by `object`.
fn binary_statement(out: &mut Vec<u8>, object: impl FnOnce(&mut Vec<u8>)) {
    out.push(1);
    binary_iri("s", out);
    binary_iri("q", out);
    object(out);
    out.push(0);
}

/// A bulk load that quarantines what it can't read refuses Binary RDF whose declarations nest a
/// triple term past the bound: the load stops, and nothing of the file is loaded.
#[test]
fn a_quarantining_bulk_load_refuses_declarations_nested_past_the_bound() {
    // `:r :q :v`, then `B + 1` declarations, each a triple term whose object is the one before,
    // then `:r :q` with the last of them as its object.
    let mut records = vec![1];
    for local in ["r", "q", "v"] {
        binary_iri(local, &mut records);
    }
    records.push(0);
    let count = B as u32 + 1;
    for id in 0..count {
        records.push(3);
        varint(id, &mut records);
        records.push(7);
        binary_iri("s", &mut records);
        binary_iri("p", &mut records);
        match id {
            0 => binary_iri("leaf", &mut records),
            _ => {
                records.push(6);
                varint(id - 1, &mut records);
            }
        }
    }
    records.push(1);
    binary_iri("r", &mut records);
    binary_iri("q", &mut records);
    records.push(6);
    varint(count - 1, &mut records);
    records.extend_from_slice(&[0, 127]);
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("declared.brf");
    std::fs::write(&path, binary(&records)).expect("file");
    let store = started();
    let outcome = store
        .bulk_load(&BulkLoadRequest {
            files: vec![path],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(nrese_store::InvalidStatements::Quarantine),
        })
        .map(|_| ());
    // Refused by the reader, with its depth refusal, before the load holds the term.
    match outcome {
        Err(StoreError::FileParse {
            source: nrese_rdf_io::RdfParseError::Syntax(error),
            ..
        }) => assert_eq!(
            error.term_too_deep(),
            Some(nrese_rdf::TermTooDeep {
                depth: B + 1,
                limit: B
            })
        ),
        other => panic!("not refused by the reader: {other:?}"),
    }
    assert_eq!(statements(&store), 2);
}

/// TEMPORARY, until a triple term can be built only through a constructor that checks its
/// depth: the listed places where a query or update builds a triple term around a bound
/// one. Past the bound, each refuses the request whole, naming the term one level past `B`:
/// `TRIPLE()` (on the stored term's id first, then in the general evaluator, in a filter too,
/// whatever the filter's other disjunct), a `CONSTRUCT` template's instance, and an `INSERT`
/// and a `DELETE` template, with nothing applied.
#[test]
fn temporary_each_listed_query_gate_refuses_a_build_past_the_bound() {
    let store = nested(B);
    let query = |text: &str| {
        store
            .execute_query_str(&format!("{PREFIXES}{text}"))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    let update = |text: &str| {
        store
            .execute_update_str(&format!("{PREFIXES}{text}"))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    for text in [
        "SELECT ?n WHERE { :r :p ?t BIND(TRIPLE(:s, :p, ?t) AS ?n) }",
        "SELECT ?t WHERE { :r :p ?t FILTER(!isTRIPLE(TRIPLE(:s, :p, ?t)) || BOUND(?t)) }",
        "SELECT ?t WHERE { :r :p ?t FILTER(!sameTerm(?t, TRIPLE(:s, :p, ?t))) }",
        "SELECT ?t WHERE { :r :p ?t FILTER(!isTRIPLE(TRIPLE(:s, :p, ?t))) }",
        "CONSTRUCT { :r :q <<( :s :p ?t )>> } WHERE { :r :p ?t }",
    ] {
        refused_one_past(query(text), text);
    }
    for text in [
        "INSERT { :r :q <<( :s :p ?t )>> } WHERE { :r :p ?t }",
        "DELETE { :r :p <<( :s :p ?t )>> } WHERE { :r :p ?t }",
    ] {
        refused_one_past(update(text), text);
    }
    assert_eq!(depth_of_r(&store), B);
    assert_eq!(statements(&store), 2);
}

/// Lowering the limit refuses only new deeper terms: a store reopened with a limit below a
/// term it holds takes that term in a new statement, and refuses a new term as deep, nothing
/// applied.
#[test]
fn a_lowered_limit_takes_a_held_term_and_refuses_a_new_one_as_deep() {
    let dir = tempfile::tempdir().expect("dir");
    let open = |limit: usize| {
        StoreService::new(StoreConfig {
            max_triple_term_depth: limit,
            ..StoreConfig::on_disk(dir.path().join("store"))
        })
        .expect("store")
    };
    let insert = |store: &StoreService, subject: &str, leaf: &str| {
        store
            .execute_update_str(&format!(
                "{PREFIXES}INSERT DATA {{ {subject} :q {} }}",
                deep_text_around(5, leaf)
            ))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    insert(&open(B), ":r", "held").expect("a term 5 deep under the ceiling");
    let store = open(4);
    assert_eq!(statements(&store), 1);
    insert(&store, ":x", "held").expect("the held term in a new statement");
    assert_eq!(statements(&store), 2);
    refused_too_deep(insert(&store, ":y", "new"), "a new term 5 deep");
    assert_eq!(statements(&store), 2);
}

/// A bulk load decides a lowered limit as an insert does: in a store reopened with a limit
/// below a term it holds, a file stating that term in a new statement loads, and a file with
/// a new term as deep is refused, nothing of it loaded.
#[test]
fn a_bulk_load_takes_a_held_term_past_a_lowered_limit_and_refuses_a_new_one() {
    let dir = tempfile::tempdir().expect("dir");
    let open = |limit: usize| {
        StoreService::new(StoreConfig {
            max_triple_term_depth: limit,
            ..StoreConfig::on_disk(dir.path().join("store"))
        })
        .expect("store")
    };
    open(B)
        .execute_update_str(&format!(
            "{PREFIXES}INSERT DATA {{ :r :q {} }}",
            deep_text_around(5, "held")
        ))
        .expect("a term 5 deep under the ceiling");
    let store = open(4);
    let load = |name: &str, leaf: &str| {
        let text = format!(
            "<http://example.com/x> <http://example.com/q> {} .\n",
            deep_text_around(5, leaf)
        );
        bulk(&store, dir.path(), name, &text)
    };
    load("held.nt", "held").expect("the held term in a new statement");
    assert_eq!(statements(&store), 2);
    refused_at(load("new.nt", "new"), 5, 4, "a file with a new term 5 deep");
    assert_eq!(statements(&store), 2);
}

/// The store's ontology file is read at its opening under the store's limit: a term nested
/// past a lowered limit fails the opening with the refusal; within the limit it is stored.
#[test]
fn an_ontology_file_past_a_lowered_limit_fails_the_opening() {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("ontology.nt");
    std::fs::write(
        &file,
        format!(
            "<http://example.com/r> <http://example.com/q> {} .\n",
            deep_text(5)
        ),
    )
    .expect("ontology file");
    let open = |limit: usize| {
        StoreService::new(StoreConfig {
            max_triple_term_depth: limit,
            ontology_path: Some(file.clone()),
            ..StoreConfig::in_memory()
        })
    };
    let Err(error) = open(4) else {
        panic!("a store opened with an ontology term past its limit");
    };
    assert!(error.is_term_too_deep(), "{error}");
    assert!(error.to_string().contains(TOO_DEEP), "{error}");
    assert_eq!(statements(&open(5).expect("the file within the limit")), 1);
}
